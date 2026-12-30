use dashmap::DashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tracing::trace;

/// 每累计写入多少次后尝试做一次惰性过期回收。
const CLEANUP_CHECK_STRIDE: usize = 256;
/// 两次自动过期回收的最小时间间隔。
const AUTO_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
/// 过期冷却记录的默认存活时长（5 分钟）。
const COOLDOWN_TTL: Duration = Duration::from_secs(300);
/// 单个冷却维度的最大条目软上限，超限时立刻触发强制清理以防止内存无限增长。
const MAX_COOLDOWN_ENTRIES: usize = 8_192;
/// 冷却表分片数量，兼顾并发性能与多核机器上的空载内存占用。
const COOLDOWN_SHARD_AMOUNT: usize = 16;

/// 冷却追踪器 — 防止同一用户短时间内反复触发
///
/// 对应 gsuid_core 的 cooldown_tracker。
/// 支持用户冷却、命令冷却、群冷却等多维度限频，并在写入路径中惰性回收过期条目。
#[derive(Debug)]
pub struct CooldownTracker {
    /// 用户 ID 到上次触发时间的映射
    user_cooldowns: DashMap<String, Instant>,
    /// (用户 ID, 命令名称) 到上次触发时间的映射
    command_cooldowns: DashMap<(String, String), Instant>,
    /// 群组 ID 到上次触发时间的映射
    group_cooldowns: DashMap<String, Instant>,
    /// 写入计数器，用于摊销自动清理的检查开销
    writes_since_check: AtomicUsize,
    /// 上一次执行过期回收的时间戳
    last_cleanup: Mutex<Instant>,
}

impl CooldownTracker {
    pub fn new() -> Self {
        Self {
            user_cooldowns: DashMap::with_shard_amount(COOLDOWN_SHARD_AMOUNT),
            command_cooldowns: DashMap::with_shard_amount(COOLDOWN_SHARD_AMOUNT),
            group_cooldowns: DashMap::with_shard_amount(COOLDOWN_SHARD_AMOUNT),
            writes_since_check: AtomicUsize::new(0),
            last_cleanup: Mutex::new(Instant::now()),
        }
    }

    /// 检查用户是否在冷却中
    /// 返回 true 表示该用户/事件应该被忽略
    pub fn is_user_on_cooldown(&self, user_id: &str, cooldown_secs: u64) -> bool {
        if cooldown_secs == 0 {
            return false;
        }

        if let Some(last) = self.user_cooldowns.get(user_id)
            && last.elapsed() < Duration::from_secs(cooldown_secs)
        {
            trace!("用户 {} 处于冷却中", user_id);
            return true;
        }

        self.user_cooldowns
            .insert(user_id.to_string(), Instant::now());
        self.maybe_cleanup();
        false
    }

    /// 检查命令冷却
    pub fn is_command_on_cooldown(&self, user_id: &str, command: &str, cooldown_secs: u64) -> bool {
        if cooldown_secs == 0 {
            return false;
        }

        let key = (user_id.to_string(), command.to_string());
        if let Some(last) = self.command_cooldowns.get(&key)
            && last.elapsed() < Duration::from_secs(cooldown_secs)
        {
            trace!("命令 {} 对用户 {} 处于冷却中", command, user_id);
            return true;
        }

        self.command_cooldowns.insert(key, Instant::now());
        self.maybe_cleanup();
        false
    }

    /// 检查群冷却
    pub fn is_group_on_cooldown(&self, group_id: &str, cooldown_secs: u64) -> bool {
        if cooldown_secs == 0 {
            return false;
        }

        if let Some(last) = self.group_cooldowns.get(group_id)
            && last.elapsed() < Duration::from_secs(cooldown_secs)
        {
            trace!("群 {} 处于冷却中", group_id);
            return true;
        }

        self.group_cooldowns
            .insert(group_id.to_string(), Instant::now());
        self.maybe_cleanup();
        false
    }

    /// 重置用户冷却
    pub fn reset_user(&self, user_id: &str) {
        self.user_cooldowns.remove(user_id);
    }

    /// 在写入路径按步长与时间间隔摊销触发过期清理，超限时强制淘汰。
    fn maybe_cleanup(&self) {
        let count = self.writes_since_check.fetch_add(1, Ordering::Relaxed) + 1;
        let over_limit = self.user_cooldowns.len() >= MAX_COOLDOWN_ENTRIES
            || self.command_cooldowns.len() >= MAX_COOLDOWN_ENTRIES
            || self.group_cooldowns.len() >= MAX_COOLDOWN_ENTRIES;
        if !over_limit && !count.is_multiple_of(CLEANUP_CHECK_STRIDE) {
            return;
        }
        let Ok(mut last) = self.last_cleanup.try_lock() else {
            return;
        };
        if !over_limit && last.elapsed() < AUTO_CLEANUP_INTERVAL {
            return;
        }
        *last = Instant::now();
        drop(last);
        self.cleanup();
        if over_limit {
            self.enforce_capacity_cap();
        }
    }

    /// 清理超过 5 分钟的过期冷却记录，并在洪峰回落后收缩底层哈希表容量。
    pub fn cleanup(&self) {
        let now = Instant::now();

        self.user_cooldowns
            .retain(|_, v| now.saturating_duration_since(*v) < COOLDOWN_TTL);
        self.command_cooldowns
            .retain(|_, v| now.saturating_duration_since(*v) < COOLDOWN_TTL);
        self.group_cooldowns
            .retain(|_, v| now.saturating_duration_since(*v) < COOLDOWN_TTL);
        shrink_dashmap_if_oversized(&self.user_cooldowns);
        shrink_dashmap_if_oversized(&self.command_cooldowns);
        shrink_dashmap_if_oversized(&self.group_cooldowns);
    }

    /// 当瞬时洪峰导致未过期条目也超过容量上限时，裁剪最老一半条目以兜底内存。
    fn enforce_capacity_cap(&self) {
        trim_oldest_half(&self.user_cooldowns, MAX_COOLDOWN_ENTRIES);
        trim_oldest_half(&self.command_cooldowns, MAX_COOLDOWN_ENTRIES);
        trim_oldest_half(&self.group_cooldowns, MAX_COOLDOWN_ENTRIES);
    }

    /// 获取当前冷却中的用户数量
    pub fn user_cooldown_count(&self) -> usize {
        self.user_cooldowns.len()
    }
}

fn shrink_dashmap_if_oversized<K, V>(map: &DashMap<K, V>)
where
    K: Eq + std::hash::Hash,
{
    let capacity = map.capacity();
    if capacity > 256 && map.len() * 4 < capacity {
        map.shrink_to_fit();
    }
}

fn trim_oldest_half<K>(map: &DashMap<K, Instant>, limit: usize)
where
    K: Eq + std::hash::Hash + Clone,
{
    if map.len() < limit {
        return;
    }
    let mut entries: Vec<(K, Instant)> = map
        .iter()
        .map(|item| (item.key().clone(), *item.value()))
        .collect();
    if entries.len() < limit {
        return;
    }
    entries.sort_by_key(|(_, ts)| *ts);
    let drop_count = entries.len() - (limit / 2);
    for (key, _) in entries.into_iter().take(drop_count) {
        map.remove(&key);
    }
}

impl Default for CooldownTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn test_user_cooldown() {
        let tracker = CooldownTracker::new();
        assert!(!tracker.is_user_on_cooldown("user1", 1));
        assert!(tracker.is_user_on_cooldown("user1", 1));
        sleep(Duration::from_millis(1100));
        assert!(!tracker.is_user_on_cooldown("user1", 1));
    }

    #[test]
    fn test_command_cooldown() {
        let tracker = CooldownTracker::new();
        assert!(!tracker.is_command_on_cooldown("user1", "cmd1", 1));
        assert!(tracker.is_command_on_cooldown("user1", "cmd1", 1));
        assert!(!tracker.is_command_on_cooldown("user1", "cmd2", 1));
    }

    #[test]
    fn test_zero_cooldown() {
        let tracker = CooldownTracker::new();
        assert!(!tracker.is_user_on_cooldown("user1", 0));
        assert!(!tracker.is_user_on_cooldown("user1", 0));
    }

    #[test]
    fn capacity_cap_bounds_cooldown_entries_under_flood() {
        let tracker = CooldownTracker::new();
        for idx in 0..(MAX_COOLDOWN_ENTRIES + 128) {
            let _ = tracker.is_user_on_cooldown(&format!("u-{idx}"), 60);
        }
        assert!(tracker.user_cooldown_count() < MAX_COOLDOWN_ENTRIES);
    }
}
