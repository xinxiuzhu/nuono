//! 界面与交互语言偏好属于宿主级配置：保存在 `nuono_global_configs` 表中（键前缀 `locale.pref.`），不修改账号表或插件业务数据。
//! 进程内使用有界 LRU 负缓存避免默认语言消息反复穿透数据库，写入或修改 `locale.pref.*` 后立即失效。

use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use crate::Database;
use nuono_app::localization::{Locale, LocalePreferenceStore, LocaleScope};
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

pub(crate) const LOCALE_PREFIX: &str = "locale.pref.";
const LOCALE_CACHE_CAPACITY: usize = 4_096;

#[derive(Debug, Default)]
struct LocaleLruInner {
    tick: u64,
    by_scope: HashMap<LocaleScope, (u64, Option<Locale>)>,
    by_tick: BTreeMap<u64, LocaleScope>,
}

/// 与所有 `Database` 克隆共享的有界语言偏好缓存（支持负缓存与版本号防竞态）。
#[derive(Debug)]
pub(crate) struct LocaleCache {
    capacity: usize,
    epoch: AtomicU64,
    inner: Mutex<LocaleLruInner>,
}

impl LocaleCache {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            capacity: LOCALE_CACHE_CAPACITY,
            epoch: AtomicU64::new(1),
            inner: Mutex::new(LocaleLruInner::default()),
        })
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn get(&self, scope: &LocaleScope) -> Option<Option<Locale>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (old_tick, value) = *guard.by_scope.get(scope)?;
        guard.tick = guard.tick.wrapping_add(1);
        let new_tick = guard.tick;
        guard.by_tick.remove(&old_tick);
        guard.by_tick.insert(new_tick, scope.clone());
        if let Some(entry) = guard.by_scope.get_mut(scope) {
            entry.0 = new_tick;
        }
        Some(value)
    }

    fn put_if_current(&self, epoch_before: u64, scope: LocaleScope, value: Option<Locale>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        if let Some((old_tick, _)) = guard.by_scope.remove(&scope) {
            guard.by_tick.remove(&old_tick);
        }
        while guard.by_scope.len() >= self.capacity {
            if let Some((_, oldest)) = guard.by_tick.pop_first() {
                guard.by_scope.remove(&oldest);
            } else {
                break;
            }
        }
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        guard.by_scope.insert(scope.clone(), (tick, value));
        guard.by_tick.insert(tick, scope);
    }

    pub(crate) fn invalidate_all(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.by_scope.clear();
        guard.by_tick.clear();
    }
}

#[derive(Serialize, Deserialize)]
struct StoredLocalePreference {
    scope_key: String,
    scope: LocaleScope,
    locale: String,
}

fn config_key(scope_key: &str) -> String {
    format!("{LOCALE_PREFIX}{scope_key}")
}

fn read_locale(value: serde_json::Value, expected: &LocaleScope) -> Result<Locale> {
    let record: StoredLocalePreference = serde_json::from_value(value)
        .map_err(|_| NuonoError::ConfigLoad("语言偏好记录格式无效".into()))?;
    if &record.scope != expected || record.scope.canonical_key()? != record.scope_key {
        return Err(NuonoError::ConfigLoad("语言偏好记录的身份不一致".into()));
    }
    Locale::parse_explicit(&record.locale)
}

#[async_trait::async_trait]
impl LocalePreferenceStore for Database {
    async fn get_locale_preference(&self, scope: &LocaleScope) -> Result<Option<Locale>> {
        scope.validate()?;
        if let Some(hit) = self.locale_cache.get(scope) {
            return Ok(hit);
        }
        let epoch_before = self.locale_cache.epoch();
        let key = config_key(&scope.canonical_key()?);
        let resolved = self
            .get_global_config(&key)
            .await?
            .map(|value| read_locale(value, scope))
            .transpose()?;
        // 仅在解析成功时写入缓存，损坏或非法的存储记录不缓存，确保每次都能显式报错。
        self.locale_cache
            .put_if_current(epoch_before, scope.clone(), resolved);
        Ok(resolved)
    }

    async fn set_locale_preference(
        &self,
        scope: &LocaleScope,
        locale: Option<Locale>,
    ) -> Result<()> {
        let scope_key = scope.canonical_key()?;
        let key = config_key(&scope_key);
        match locale {
            None => {
                self.delete_global_config(&key).await?;
            }
            Some(locale) => {
                let payload = serde_json::to_value(StoredLocalePreference {
                    scope_key,
                    scope: scope.clone(),
                    locale: locale.as_str().to_string(),
                })?;
                self.set_global_config(&key, payload).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/localization_tests.rs"]
mod tests;
