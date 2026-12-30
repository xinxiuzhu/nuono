//! 存储层具体持久化实现：封装 SeaORM 数据库查询、表结构定义、迁移与事务。
//! 上层应用接口约定（`nuono-app`）不直接暴露这些底层连接或事务类型。
pub mod activity;
pub mod ai_usage;
pub mod audit;
pub mod bot_instance_store;
pub mod clock;
mod configuration_resources;
pub mod connections;
pub mod conversation_store;
pub mod dashboard_stats;
pub mod db;
pub mod entitlements;
pub mod entity;
pub mod group_authorizations;
pub mod groups;
pub mod identity_resolver;
pub mod messages;
pub mod plugin_config_migration;
pub mod plugin_control_plane;
pub mod plugin_debug;
pub mod plugin_global_settings;
pub mod plugin_overrides;
pub mod plugin_scopes;
pub mod plugin_subscriptions;
pub mod plugins;
pub mod portable;
pub mod privacy_journal;
pub mod security;
mod service_policy;
pub mod statistics;
pub mod status_commands;
pub mod status_stats;
pub mod task_runs;
pub mod tasks;
pub mod test_support;
pub mod config {
    pub use nuono_app::settings::DatabaseConfig;
}
pub mod error {
    pub use nuono_error::*;
}
pub use db::Database;

#[async_trait::async_trait]
impl nuono_app::permission::PermissionStore for Database {
    async fn permission_settings(
        &self,
    ) -> std::result::Result<nuono_app::permission::PermissionSettings, String> {
        if let Some(banned_users) = self.permission_cache.get_banned_users() {
            return Ok(nuono_app::permission::PermissionSettings { banned_users });
        }
        let epoch_before = self.permission_cache.banned_epoch();
        let banned_users = self
            .get_global_config("banned_users")
            .await
            .map_err(|e| e.to_string())?;
        self.permission_cache
            .put_banned_users_if_current(epoch_before, banned_users.clone());
        Ok(nuono_app::permission::PermissionSettings { banned_users })
    }

    async fn bound_account_role(
        &self,
        platform: Option<&str>,
        namespace: Option<&str>,
        user_id: &str,
    ) -> std::result::Result<Option<nuono_app::auth::Role>, String> {
        use sea_orm::{ConnectionTrait, Statement};
        let Some(platform) = platform.map(str::trim).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let Some(namespace) = namespace else {
            return Ok(None);
        };
        let cache_key = crate::permission_cache::BoundRoleKey {
            platform: platform.to_owned(),
            namespace: namespace.to_owned(),
            user_id: user_id.to_owned(),
        };
        if let Some(cached) = self.permission_cache.get_bound_role(&cache_key) {
            return Ok(cached);
        }
        let epoch_before = self.permission_cache.role_epoch();
        let sql = if self.backend() == sea_orm::DbBackend::Sqlite {
            "SELECT u.role FROM nuono_platform_identities pi \
             JOIN nuono_users u ON u.id = pi.user_id \
             WHERE pi.platform = ?1 AND pi.namespace = ?2 AND pi.native_user_id = ?3 \
               AND pi.verified_at_ms IS NOT NULL AND u.status = 'active' AND u.account_kind = 'registered'"
        } else {
            "SELECT u.role FROM nuono_platform_identities pi \
             JOIN nuono_users u ON u.id = pi.user_id \
             WHERE pi.platform = $1 AND pi.namespace = $2 AND pi.native_user_id = $3 \
               AND pi.verified_at_ms IS NOT NULL AND u.status = 'active' AND u.account_kind = 'registered'"
        };
        let rows = self
            .orm()
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                sql,
                [
                    platform.to_owned().into(),
                    namespace.to_owned().into(),
                    user_id.to_owned().into(),
                ],
            ))
            .await
            .map_err(|e| e.to_string())?;
        let mut best: Option<nuono_app::auth::Role> = None;
        for row in rows {
            let role_text: String = row.try_get("", "role").map_err(|e| e.to_string())?;
            if let Some(role) = nuono_app::auth::Role::parse(&role_text) {
                best =
                    match (best, role) {
                        (Some(nuono_app::auth::Role::Owner), _)
                        | (_, nuono_app::auth::Role::Owner) => Some(nuono_app::auth::Role::Owner),
                        (Some(nuono_app::auth::Role::Admin), _)
                        | (_, nuono_app::auth::Role::Admin) => Some(nuono_app::auth::Role::Admin),
                        _ => Some(nuono_app::auth::Role::User),
                    };
            }
        }
        self.permission_cache
            .put_bound_role_if_current(epoch_before, cache_key, best);
        Ok(best)
    }

    async fn account_role(
        &self,
        account_id: i64,
    ) -> std::result::Result<Option<nuono_app::auth::Role>, String> {
        use sea_orm::{ConnectionTrait, Statement};
        if account_id <= 0 {
            return Ok(None);
        }
        if let Some(cached) = self.permission_cache.get_account_role(account_id) {
            return Ok(cached);
        }
        let epoch_before = self.permission_cache.role_epoch();
        let sql = if self.backend() == sea_orm::DbBackend::Sqlite {
            "SELECT role FROM nuono_users WHERE id = ?1 AND status = 'active' AND account_kind = 'registered'"
        } else {
            "SELECT role FROM nuono_users WHERE id = $1 AND status = 'active' AND account_kind = 'registered'"
        };
        let resolved = match self
            .orm()
            .query_one_raw(Statement::from_sql_and_values(
                self.backend(),
                sql,
                [account_id.into()],
            ))
            .await
            .map_err(|e| e.to_string())?
        {
            Some(row) => {
                let role_text: String = row.try_get("", "role").map_err(|e| e.to_string())?;
                nuono_app::auth::Role::parse(&role_text)
            }
            None => None,
        };
        self.permission_cache
            .put_account_role_if_current(epoch_before, account_id, resolved);
        Ok(resolved)
    }
}

mod agent_store;
mod memory_embeddings;
mod memory_store;
mod persona_store;

mod account_store;

mod localization;
mod permission_cache;
mod preferences;

mod plugin_data;
pub mod plugin_identity;
pub mod plugin_kv;

mod registration_store;

mod filter_store;

mod group_store;
mod group_sync;

#[cfg(test)]
mod portable_business_tests;

mod plugin_group_access;
