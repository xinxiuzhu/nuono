//! 同会话同发言人连发消息防抖合并器。
//!
//! 真人聊天常把一句话拆成两三条短消息连发，或先单独 `@机器人` 再补发正文/截图；
//! 在可配置的滑动等待窗口内将同一发言人的连续入站消息合并为单次 Agent 推理轮次，
//! 避免机器人抢答半句话或连续回复多次。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use dashmap::DashMap;
use nuono_app::agent::AgentContext;
use tokio::{
    sync::Notify,
    time::{Duration, Instant},
};

/// 单次连发合并窗口最多吸收的消息条数，防止刷屏时无限延长等待。
pub(crate) const MAX_BURST_MESSAGES: usize = 8;
/// 单次连发合并允许携带的图片数量上限（与模型多模态输入上限保持一致）。
pub(crate) const MAX_BURST_IMAGES: usize = 4;
/// 单次连发合并从首条消息起算的最长总等待时间（毫秒），避免连续打字导致饿死。
pub(crate) const MAX_BURST_TOTAL_WAIT_MS: u64 = 8_000;
/// 合并正文总字节上限，防止异常超长连发撑爆内存。
const MAX_BURST_CONTENT_BYTES: usize = 16_000;

/// 防抖合并槽位键：按会话与发言人隔离，群内不同群友互不干扰。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BurstKey {
    pub session_id: String,
    pub speaker_id: String,
}

impl BurstKey {
    pub(crate) fn from_context(ctx: &AgentContext) -> Self {
        Self {
            session_id: ctx.session_id(),
            speaker_id: ctx.user_identity(),
        }
    }
}

struct PendingBurst<P> {
    context: AgentContext,
    payload: P,
    message_count: usize,
    debounce: Duration,
    deadline: Instant,
    max_deadline: Instant,
    flush_now: bool,
    cancelled: bool,
}

struct BurstSlot<P> {
    generation: u64,
    state: Mutex<Option<PendingBurst<P>>>,
    notify: Notify,
}

/// 等待防抖窗口到期并取出合并后上下文的句柄；若在到期前被取消或丢弃，会自动清理槽位。
pub(crate) struct BurstWaiter<P> {
    slots: Arc<DashMap<BurstKey, Arc<BurstSlot<P>>>>,
    key: BurstKey,
    slot: Arc<BurstSlot<P>>,
    generation: u64,
}

impl<P> BurstWaiter<P> {
    /// 等待滑动防抖窗口静默期结束（或命中上限提前冲刷），返回合并后的上下文与载荷；
    /// 若期间收到取消指令则返回 `None`。
    pub(crate) async fn wait(self) -> Option<(AgentContext, P)> {
        loop {
            let (deadline, ready, cancelled) = {
                let mut guard = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
                let pending = guard.as_ref()?;
                let deadline = pending.deadline;
                if pending.cancelled {
                    *guard = None;
                    (deadline, true, true)
                } else if pending.flush_now || Instant::now() >= deadline {
                    (deadline, true, false)
                } else {
                    (deadline, false, false)
                }
            };
            if cancelled {
                self.remove_slot();
                return None;
            }
            if ready {
                let taken = {
                    let mut guard = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.take()
                };
                self.remove_slot();
                return taken
                    .filter(|pending| !pending.cancelled)
                    .map(|pending| (pending.context, pending.payload));
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = self.slot.notify.notified() => {}
            }
        }
    }

    fn remove_slot(&self) {
        self.slots.remove_if(&self.key, |_, existing| {
            existing.generation == self.generation
        });
    }
}

impl<P> Drop for BurstWaiter<P> {
    fn drop(&mut self) {
        self.remove_slot();
    }
}

/// 进程内轻量防抖合并器，由 `AgentRuntimeStage` 持有。
pub(crate) struct BurstDebouncer<P> {
    slots: Arc<DashMap<BurstKey, Arc<BurstSlot<P>>>>,
    next_generation: AtomicU64,
}

impl<P> Default for BurstDebouncer<P> {
    fn default() -> Self {
        Self {
            slots: Arc::new(DashMap::with_shard_amount(16)),
            next_generation: AtomicU64::new(1),
        }
    }
}

impl<P> BurstDebouncer<P> {
    /// 若同一会话同一发言人正处于待冲刷防抖窗口内，则将新消息合并进去并顺延截止时间。
    pub(crate) fn try_merge(
        &self,
        key: &BurstKey,
        incoming: &AgentContext,
        on_merge: impl FnOnce(&mut P),
    ) -> bool {
        let Some(slot) = self.slots.get(key).map(|entry| Arc::clone(entry.value())) else {
            return false;
        };
        Self::merge_into_slot(&slot, incoming, on_merge)
    }

    /// 开启新的防抖窗口；若并发期间同一发言人已抢先创建窗口，则自动退化为合入已有窗口并返回 `None`。
    pub(crate) fn start_or_merge(
        &self,
        key: BurstKey,
        context: AgentContext,
        payload: P,
        debounce_ms: u64,
        on_merge: impl FnOnce(&mut P, P),
    ) -> Option<BurstWaiter<P>> {
        let mut on_merge = Some(on_merge);
        let mut context = Some(context);
        let mut payload = Some(payload);
        for _ in 0..2 {
            let existing = self.slots.get(&key).map(|entry| Arc::clone(entry.value()));
            if let Some(slot) = existing {
                if let Some(ctx) = context.as_ref()
                    && Self::merge_into_slot(&slot, ctx, |p| {
                        if let (Some(cb), Some(inc_payload)) = (on_merge.take(), payload.take()) {
                            cb(p, inc_payload);
                        }
                    })
                {
                    return None;
                }
                self.slots
                    .remove_if(&key, |_, current| Arc::ptr_eq(current, &slot));
            }
            let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
            let now = Instant::now();
            let debounce = Duration::from_millis(debounce_ms);
            let max_wait = Duration::from_millis(MAX_BURST_TOTAL_WAIT_MS).max(debounce);
            let pending = PendingBurst {
                context: context.take()?,
                payload: payload.take()?,
                message_count: 1,
                debounce,
                deadline: now + debounce,
                max_deadline: now + max_wait,
                flush_now: false,
                cancelled: false,
            };
            let slot = Arc::new(BurstSlot {
                generation,
                state: Mutex::new(Some(pending)),
                notify: Notify::new(),
            });
            match self.slots.entry(key.clone()) {
                dashmap::mapref::entry::Entry::Vacant(vacant) => {
                    vacant.insert(Arc::clone(&slot));
                    return Some(BurstWaiter {
                        slots: Arc::clone(&self.slots),
                        key,
                        slot,
                        generation,
                    });
                }
                dashmap::mapref::entry::Entry::Occupied(occupied) => {
                    let raced_slot = Arc::clone(occupied.get());
                    drop(occupied);
                    let taken = slot
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()?;
                    context = Some(taken.context);
                    payload = Some(taken.payload);
                    if let Some(ctx) = context.as_ref()
                        && Self::merge_into_slot(&raced_slot, ctx, |p| {
                            if let (Some(cb), Some(inc_payload)) = (on_merge.take(), payload.take())
                            {
                                cb(p, inc_payload);
                            }
                        })
                    {
                        return None;
                    }
                }
            }
        }
        None
    }

    fn merge_into_slot(
        slot: &BurstSlot<P>,
        incoming: &AgentContext,
        on_merge: impl FnOnce(&mut P),
    ) -> bool {
        let mut guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = guard.as_mut() else {
            return false;
        };
        let cleaned = strip_incoming_trigger_prefix(&incoming.content, pending.context.bot_id);
        if is_cancel_keyword(cleaned) && incoming.images.is_empty() {
            pending.cancelled = true;
            pending.flush_now = true;
            drop(guard);
            slot.notify.notify_one();
            return true;
        }
        merge_agent_context(&mut pending.context, incoming);
        on_merge(&mut pending.payload);
        pending.message_count = pending.message_count.saturating_add(1);
        let now = Instant::now();
        pending.deadline = (now + pending.debounce).min(pending.max_deadline);
        if pending.message_count >= MAX_BURST_MESSAGES
            || now >= pending.max_deadline
            || pending.context.content.len() >= MAX_BURST_CONTENT_BYTES
        {
            pending.flush_now = true;
        }
        drop(guard);
        slot.notify.notify_one();
        true
    }
}

fn strip_incoming_trigger_prefix(text: &str, bot_id: i64) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("/ai ") {
        return rest.trim();
    }
    let at_prefix = format!("[CQ:at,qq={bot_id}]");
    if let Some(rest) = trimmed.strip_prefix(&at_prefix) {
        return rest.trim();
    }
    trimmed
}

fn is_cancel_keyword(clean: &str) -> bool {
    matches!(
        clean,
        "cancel" | "/cancel" | "/stop" | "取消任务" | "停止任务"
    )
}

fn append_bounded_line(target: &mut String, addition: &str) {
    let addition = addition.trim();
    if addition.is_empty() {
        return;
    }
    if target.trim().is_empty() {
        if addition.len() <= MAX_BURST_CONTENT_BYTES {
            *target = addition.to_owned();
        }
        return;
    }
    if target.len() + addition.len() < MAX_BURST_CONTENT_BYTES {
        target.push('\n');
        target.push_str(addition);
    }
}

/// 将同一发言人的后续连发消息合入首条上下文，保留首条触发标记并合并正文、图片与最新消息锚点。
pub(crate) fn merge_agent_context(base: &mut AgentContext, incoming: &AgentContext) {
    let at_pattern = format!("[CQ:at,qq={}]", base.bot_id);
    let incoming_clean = incoming
        .content
        .replace(&at_pattern, "")
        .trim_start_matches("/ai ")
        .trim()
        .to_owned();
    if !incoming_clean.is_empty() {
        append_bounded_line(&mut base.content, &incoming_clean);
        append_bounded_line(&mut base.raw_message, &incoming_clean);
    }
    for image in &incoming.images {
        if base.images.len() >= MAX_BURST_IMAGES {
            break;
        }
        if !base.images.iter().any(|existing| existing == image) {
            base.images.push(image.clone());
        }
    }
    if base.reply_to_message_id.is_none() && incoming.reply_to_message_id.is_some() {
        base.reply_to_message_id = incoming.reply_to_message_id.clone();
        base.reply_to_snapshot = incoming.reply_to_snapshot.clone();
    }
    if base.speaker_name.is_none() && incoming.speaker_name.is_some() {
        base.speaker_name = incoming.speaker_name.clone();
    }
    if base.speaker_role.is_none() && incoming.speaker_role.is_some() {
        base.speaker_role = incoming.speaker_role.clone();
    }
    if let (Some(base_native), Some(incoming_native)) = (&mut base.native, &incoming.native) {
        base_native.mentioned |= incoming_native.mentioned;
    }
    if incoming.message_id.is_some() {
        base.message_id = incoming.message_id.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn group_ctx(user_id: i64, msg_id: &str, text: &str, images: Vec<&str>) -> AgentContext {
        let mut ctx = AgentContext::from_runtime_event(
            1000,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 888,
                "user_id": user_id,
                "message_id": msg_id,
                "raw_message": text,
                "message": text,
            }),
        )
        .unwrap();
        ctx.images = images.into_iter().map(ToOwned::to_owned).collect();
        ctx
    }

    #[tokio::test(start_paused = true)]
    async fn burst_merges_bare_mention_followed_by_text_and_image_and_updates_payload() {
        let debouncer: BurstDebouncer<u64> = BurstDebouncer::default();
        let first = group_ctx(42, "m1", "[CQ:at,qq=1000]", vec![]);
        let key = BurstKey::from_context(&first);
        let waiter = debouncer
            .start_or_merge(key.clone(), first, 10, 1500, |_, _| {})
            .expect("首次应创建防抖窗口");

        let wait_task = tokio::spawn(waiter.wait());

        tokio::time::advance(Duration::from_millis(600)).await;
        tokio::task::yield_now().await;
        let second = group_ctx(42, "m2", "帮我看看这张图", vec![]);
        assert!(debouncer.try_merge(&key, &second, |seq| *seq = 11));

        tokio::time::advance(Duration::from_millis(700)).await;
        tokio::task::yield_now().await;
        let third = group_ctx(42, "m3", "", vec!["https://example.com/a.png"]);
        assert!(debouncer.try_merge(&key, &third, |seq| *seq = 12));

        // 距离第 3 条不到 1500ms，尚未冲刷。
        tokio::time::advance(Duration::from_millis(1000)).await;
        tokio::task::yield_now().await;
        assert!(!wait_task.is_finished());

        // 再过 500ms 达到静默窗口，自动合并冲刷。
        tokio::time::advance(Duration::from_millis(550)).await;
        let (merged, latest_seq) = wait_task.await.unwrap().expect("应产出合并后的上下文");
        assert_eq!(latest_seq, 12);
        assert_eq!(merged.message_id.as_deref(), Some("m3"));
        assert!(merged.content.contains("[CQ:at,qq=1000]"));
        assert!(merged.content.contains("帮我看看这张图"));
        assert_eq!(merged.images, vec!["https://example.com/a.png"]);
    }

    #[tokio::test(start_paused = true)]
    async fn burst_flushes_early_on_message_limit_and_isolates_different_speakers() {
        let debouncer: BurstDebouncer<()> = BurstDebouncer::default();
        let first = group_ctx(42, "m1", "[CQ:at,qq=1000] 第一句", vec![]);
        let key_a = BurstKey::from_context(&first);
        let waiter = debouncer
            .start_or_merge(key_a.clone(), first, (), 1500, |_, _| {})
            .unwrap();
        let wait_task = tokio::spawn(waiter.wait());

        // 不同群友的消息不会合入 42 号的窗口。
        let other = group_ctx(99, "o1", "插一句", vec![]);
        let key_b = BurstKey::from_context(&other);
        assert!(!debouncer.try_merge(&key_b, &other, |_| {}));

        // 连发至上限 MAX_BURST_MESSAGES 时立即冲刷，不再拖延。
        for i in 2..=MAX_BURST_MESSAGES {
            let next = group_ctx(42, &format!("m{i}"), &format!("第{i}句"), vec![]);
            assert!(debouncer.try_merge(&key_a, &next, |_| {}));
        }
        tokio::task::yield_now().await;
        let (merged, ()) = wait_task.await.unwrap().expect("达到条数上限应立即冲刷");
        assert!(merged.content.contains("第一句"));
        assert!(
            merged
                .content
                .contains(&format!("第{MAX_BURST_MESSAGES}句"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_keyword_aborts_pending_burst_silently() {
        let debouncer: BurstDebouncer<()> = BurstDebouncer::default();
        let first = group_ctx(42, "m1", "[CQ:at,qq=1000] 算了等下", vec![]);
        let key = BurstKey::from_context(&first);
        let waiter = debouncer
            .start_or_merge(key.clone(), first, (), 1500, |_, _| {})
            .unwrap();
        let wait_task = tokio::spawn(waiter.wait());

        let cancel = group_ctx(42, "m2", "/cancel", vec![]);
        assert!(debouncer.try_merge(&key, &cancel, |_| {}));
        assert!(wait_task.await.unwrap().is_none());
    }
}
