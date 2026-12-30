//! 进程内有界权限评估缓存（封禁名单快照 + 绑定账号角色 LRU，含负缓存与版本号防竞态）。
//!
//! 所有写路径（修改 `banned_users`、变更账号角色/状态/删除、绑定/解绑/合并平台身份以及后台表编辑）
//! 提交后都会递增对应版本号并清空受影响条目，确保热路径零 SQL 穿透的同时不出现权限撤销延迟。

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use nuono_app::auth::Role;
use serde_json::Value;

/// 绑定身份角色缓存容量上限。
const BOUND_ROLE_CACHE_CAPACITY: usize = 4_096;
/// 站点账号角色缓存容量上限。
const ACCOUNT_ROLE_CACHE_CAPACITY: usize = 2_048;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BoundRoleKey {
    pub platform: String,
    pub namespace: String,
    pub user_id: String,
}

#[derive(Debug)]
struct BoundedLru<K, V> {
    capacity: usize,
    tick: u64,
    by_key: HashMap<K, (u64, V)>,
    by_tick: BTreeMap<u64, K>,
}

impl<K: Clone + Eq + Hash + Ord, V: Copy> BoundedLru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            by_key: HashMap::new(),
            by_tick: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let (old_tick, value) = *self.by_key.get(key)?;
        self.tick = self.tick.wrapping_add(1);
        let new_tick = self.tick;
        self.by_tick.remove(&old_tick);
        self.by_tick.insert(new_tick, key.clone());
        if let Some(entry) = self.by_key.get_mut(key) {
            entry.0 = new_tick;
        }
        Some(value)
    }

    fn put(&mut self, key: K, value: V) {
        if let Some((old_tick, _)) = self.by_key.remove(&key) {
            self.by_tick.remove(&old_tick);
        }
        while self.by_key.len() >= self.capacity {
            if let Some((_, oldest)) = self.by_tick.pop_first() {
                self.by_key.remove(&oldest);
            } else {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.by_key.insert(key.clone(), (tick, value));
        self.by_tick.insert(tick, key);
    }

    fn clear(&mut self) {
        self.by_key.clear();
        self.by_tick.clear();
    }
}

impl PartialOrd for BoundRoleKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BoundRoleKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.platform
            .cmp(&other.platform)
            .then_with(|| self.namespace.cmp(&other.namespace))
            .then_with(|| self.user_id.cmp(&other.user_id))
    }
}

#[derive(Debug)]
struct RoleCacheInner {
    bound_roles: BoundedLru<BoundRoleKey, Option<Role>>,
    account_roles: BoundedLru<i64, Option<Role>>,
}

/// 与所有 `Database` 克隆共享的权限读取缓存。
#[derive(Debug)]
pub(crate) struct PermissionCache {
    banned_epoch: AtomicU64,
    banned_users: Mutex<Option<Option<Value>>>,
    role_epoch: AtomicU64,
    roles: Mutex<RoleCacheInner>,
}

impl PermissionCache {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            banned_epoch: AtomicU64::new(1),
            banned_users: Mutex::new(None),
            role_epoch: AtomicU64::new(1),
            roles: Mutex::new(RoleCacheInner {
                bound_roles: BoundedLru::new(BOUND_ROLE_CACHE_CAPACITY),
                account_roles: BoundedLru::new(ACCOUNT_ROLE_CACHE_CAPACITY),
            }),
        })
    }

    pub(crate) fn banned_epoch(&self) -> u64 {
        self.banned_epoch.load(Ordering::Acquire)
    }

    /// 返回 `Some(val)` 表示命中缓存（内层 `Option<Value>` 允许缓存“未配置封禁名单”的负结果）。
    pub(crate) fn get_banned_users(&self) -> Option<Option<Value>> {
        self.banned_users
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn put_banned_users_if_current(&self, epoch_before: u64, value: Option<Value>) {
        let mut guard = self.banned_users.lock().unwrap_or_else(|e| e.into_inner());
        if self.banned_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        *guard = Some(value);
    }

    pub(crate) fn invalidate_banned_users(&self) {
        self.banned_epoch.fetch_add(1, Ordering::AcqRel);
        *self.banned_users.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn role_epoch(&self) -> u64 {
        self.role_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn get_bound_role(&self, key: &BoundRoleKey) -> Option<Option<Role>> {
        self.roles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bound_roles
            .get(key)
    }

    pub(crate) fn put_bound_role_if_current(
        &self,
        epoch_before: u64,
        key: BoundRoleKey,
        role: Option<Role>,
    ) {
        let mut guard = self.roles.lock().unwrap_or_else(|e| e.into_inner());
        if self.role_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        guard.bound_roles.put(key, role);
    }

    pub(crate) fn get_account_role(&self, account_id: i64) -> Option<Option<Role>> {
        self.roles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .account_roles
            .get(&account_id)
    }

    pub(crate) fn put_account_role_if_current(
        &self,
        epoch_before: u64,
        account_id: i64,
        role: Option<Role>,
    ) {
        let mut guard = self.roles.lock().unwrap_or_else(|e| e.into_inner());
        if self.role_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        guard.account_roles.put(account_id, role);
    }

    pub(crate) fn invalidate_roles(&self) {
        self.role_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.roles.lock().unwrap_or_else(|e| e.into_inner());
        guard.bound_roles.clear();
        guard.account_roles.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_app::accounts::{AccountMutation, AccountStore};
    use nuono_app::permission::PermissionStore;
    use nuono_domain::{IdentityKind, IdentityRef, IdentityScheme, Platform};

    #[tokio::test]
    async fn permission_cache_hits_and_invalidates_immediately_on_mutations() {
        let db = crate::test_support::test_db(2).await;

        // 1. 封禁名单负缓存与写入/删除即时失效。
        assert!(
            db.permission_settings()
                .await
                .unwrap()
                .banned_users
                .is_none()
        );
        db.set_global_config("banned_users", serde_json::json!(["onebot:999"]))
            .await
            .unwrap();
        assert_eq!(
            db.permission_settings().await.unwrap().banned_users,
            Some(serde_json::json!(["onebot:999"]))
        );
        db.delete_global_config("banned_users").await.unwrap();
        assert!(
            db.permission_settings()
                .await
                .unwrap()
                .banned_users
                .is_none()
        );

        // 2. 绑定账号角色负缓存 → 绑定生效 → 角色变更生效 → 停用生效 → 恢复生效 → 解绑失效。
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            None
        );
        let owner = db
            .create_user(crate::db::NewUser {
                username: "cache_owner".into(),
                email: None,
                password: "cache-owner-password".into(),
                role: "owner".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap();
        let target = db
            .create_user(crate::db::NewUser {
                username: "cache_target".into(),
                email: None,
                password: "cache-target-password".into(),
                role: "user".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap();
        assert_eq!(db.account_role(target.id).await.unwrap(), Some(Role::User));

        let identity = IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Native,
            "424242",
            None::<String>,
        )
        .unwrap();
        let bound = db
            .admin_bind_platform_identity(owner.id, target.id, &identity)
            .await
            .unwrap();
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            Some(Role::User)
        );

        db.mutate_account(owner.id, target.id, AccountMutation::Role(Role::Admin))
            .await
            .unwrap();
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            Some(Role::Admin)
        );
        assert_eq!(db.account_role(target.id).await.unwrap(), Some(Role::Admin));

        db.mutate_account(
            owner.id,
            target.id,
            AccountMutation::Status("disabled".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            None
        );
        assert_eq!(db.account_role(target.id).await.unwrap(), None);

        db.mutate_account(
            owner.id,
            target.id,
            AccountMutation::Status("active".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            Some(Role::Admin)
        );

        db.admin_unbind_platform_identity(
            owner.id,
            target.id,
            bound.id.parse().unwrap(),
            bound.revision.parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            db.bound_account_role(Some("onebot"), Some(""), "424242")
                .await
                .unwrap(),
            None
        );

        db.shutdown().await.unwrap();
    }
}
