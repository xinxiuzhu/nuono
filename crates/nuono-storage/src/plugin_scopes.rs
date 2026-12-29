//! 插件站点级准入范围（群聊/私聊开放策略及规范化目标名单）的持久化读写。

use std::collections::{BTreeSet, HashMap};

use nuono_app::{
    plugin_role::PluginRole,
    plugin_scope::{PluginAccessScope, PluginScopeMode, PluginScopeRule},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter, QueryOrder, Set, Statement,
    sea_query::{Expr, ExprTrait},
};

use crate::{
    Database,
    entity::{groups, plugin_scope_targets, plugins, users},
    error::{NuonoError, Result},
};

/// 根据插件行与关联目标行组装结构化的准入范围。
pub(crate) fn assemble_scope(
    policy: &plugins::Model,
    targets: &[plugin_scope_targets::Model],
) -> PluginAccessScope {
    let mut scope = PluginAccessScope {
        group_scope: PluginScopeMode::parse(&policy.group_scope).unwrap_or_default(),
        direct_scope: PluginScopeMode::parse(&policy.direct_scope).unwrap_or_default(),
        allowed_group_ids: Vec::new(),
        denied_group_ids: Vec::new(),
        allowed_user_ids: Vec::new(),
        denied_user_ids: Vec::new(),
    };
    for target in targets {
        let Some(rule) = PluginScopeRule::parse(&target.rule) else {
            continue;
        };
        match (target.group_id, target.user_id, rule) {
            (Some(group_id), None, PluginScopeRule::Allow) => {
                scope.allowed_group_ids.push(group_id);
            }
            (Some(group_id), None, PluginScopeRule::Deny) => {
                scope.denied_group_ids.push(group_id);
            }
            (None, Some(user_id), PluginScopeRule::Allow) => {
                scope.allowed_user_ids.push(user_id);
            }
            (None, Some(user_id), PluginScopeRule::Deny) => {
                scope.denied_user_ids.push(user_id);
            }
            _ => {}
        }
    }
    scope.normalize();
    scope
}

pub(crate) async fn load_plugin_scope_on<C: ConnectionTrait>(
    conn: &C,
    policy: &plugins::Model,
) -> Result<PluginAccessScope> {
    let targets = plugin_scope_targets::Entity::find()
        .filter(plugin_scope_targets::Column::PluginId.eq(&policy.plugin_id))
        .order_by_asc(plugin_scope_targets::Column::Id)
        .all(conn)
        .await?;
    Ok(assemble_scope(policy, &targets))
}

impl Database {
    /// 读取单个插件的站点级准入范围。
    pub async fn plugin_access_scope(&self, plugin: &str) -> Result<PluginAccessScope> {
        let policy = plugins::Entity::find_by_id(plugin)
            .one(self.orm())
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        load_plugin_scope_on(self.orm(), &policy).await
    }

    /// 一次性读取全部插件的站点级准入范围（供事件与列表路径批量判定，避免 N+1 查询）。
    pub async fn plugin_access_scopes_all(&self) -> Result<HashMap<String, PluginAccessScope>> {
        let policies = plugins::Entity::find().all(self.orm()).await?;
        let targets = plugin_scope_targets::Entity::find()
            .order_by_asc(plugin_scope_targets::Column::Id)
            .all(self.orm())
            .await?;
        let mut by_plugin: HashMap<String, Vec<plugin_scope_targets::Model>> = HashMap::new();
        for target in targets {
            by_plugin
                .entry(target.plugin_id.clone())
                .or_default()
                .push(target);
        }
        let mut result = HashMap::with_capacity(policies.len());
        for policy in &policies {
            let rows = by_plugin
                .get(&policy.plugin_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            result.insert(policy.plugin_id.clone(), assemble_scope(policy, rows));
        }
        Ok(result)
    }

    /// 原子更新插件的站点级准入范围与目标名单（仅站点管理员可调用）。
    pub async fn save_plugin_access_scope(
        &self,
        plugin: &str,
        scope: &PluginAccessScope,
    ) -> Result<PluginAccessScope> {
        let mut normalized = scope.clone();
        normalized.normalize();

        let tx = self.begin_write().await?;
        let policy = plugins::Entity::find_by_id(plugin)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        if policy.plugin_role == PluginRole::Service.as_str()
            && (normalized.is_restricted()
                || !normalized.allowed_group_ids.is_empty()
                || !normalized.allowed_user_ids.is_empty())
        {
            return Err(NuonoError::PermissionDenied(
                "底层服务插件不支持按群或私聊限制生效范围".into(),
            ));
        }

        // 校验引用的规范群对象和站内账号均真实存在。
        let group_ids: Vec<i64> = normalized
            .allowed_group_ids
            .iter()
            .chain(&normalized.denied_group_ids)
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !group_ids.is_empty() {
            let existing: BTreeSet<i64> = groups::Entity::find()
                .filter(groups::Column::Id.is_in(group_ids.clone()))
                .all(&tx)
                .await?
                .into_iter()
                .map(|row| row.id)
                .collect();
            for group_id in &group_ids {
                if !existing.contains(group_id) {
                    return Err(NuonoError::NotFound(format!("群对象不存在: {group_id}")));
                }
            }
        }

        let user_ids: Vec<i64> = normalized
            .allowed_user_ids
            .iter()
            .chain(&normalized.denied_user_ids)
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !user_ids.is_empty() {
            let existing: BTreeSet<i64> = users::orm::Entity::find()
                .filter(users::orm::Column::Id.is_in(user_ids.clone()))
                .all(&tx)
                .await?
                .into_iter()
                .map(|row| row.id)
                .collect();
            for user_id in &user_ids {
                if !existing.contains(user_id) {
                    return Err(NuonoError::NotFound(format!("账号不存在: {user_id}")));
                }
            }
        }

        let now = crate::clock::db_now().timestamp_millis();
        plugins::Entity::update_many()
            .col_expr(
                plugins::Column::GroupScope,
                Expr::value(normalized.group_scope.as_str()),
            )
            .col_expr(
                plugins::Column::DirectScope,
                Expr::value(normalized.direct_scope.as_str()),
            )
            .col_expr(
                plugins::Column::Revision,
                Expr::col(plugins::Column::Revision).add(1),
            )
            .col_expr(plugins::Column::UpdatedAtMs, Expr::value(now))
            .filter(plugins::Column::PluginId.eq(plugin))
            .exec(&tx)
            .await?;

        plugin_scope_targets::Entity::delete_many()
            .filter(plugin_scope_targets::Column::PluginId.eq(plugin))
            .exec(&tx)
            .await?;

        let mut rows = Vec::new();
        for &group_id in &normalized.allowed_group_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(None),
                group_id: Set(Some(group_id)),
                rule: Set(PluginScopeRule::Allow.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        for &group_id in &normalized.denied_group_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(None),
                group_id: Set(Some(group_id)),
                rule: Set(PluginScopeRule::Deny.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        for &user_id in &normalized.allowed_user_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(Some(user_id)),
                group_id: Set(None),
                rule: Set(PluginScopeRule::Allow.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        for &user_id in &normalized.denied_user_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(Some(user_id)),
                group_id: Set(None),
                rule: Set(PluginScopeRule::Deny.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        if !rows.is_empty() {
            plugin_scope_targets::Entity::insert_many(rows)
                .exec(&tx)
                .await?;
        }

        tx.commit().await?;
        self.invalidate_plugin_control_plane();
        Ok(normalized)
    }

    /// 站点管理员从群插件设置页快捷开放或撤销单个群的准入权限。
    pub async fn set_group_plugin_scope_access(
        &self,
        plugin: &str,
        group_id: i64,
        allowed: bool,
    ) -> Result<PluginAccessScope> {
        let tx = self.begin_write().await?;
        if groups::Entity::find_by_id(group_id)
            .one(&tx)
            .await?
            .is_none()
        {
            return Err(NuonoError::NotFound("群对象不存在".into()));
        }
        let policy = plugins::Entity::find_by_id(plugin)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        if policy.plugin_role == PluginRole::Service.as_str() {
            return Err(NuonoError::PermissionDenied(
                "底层服务插件不支持按群调整准入范围".into(),
            ));
        }

        let mut scope = load_plugin_scope_on(&tx, &policy).await?;
        match scope.group_scope {
            PluginScopeMode::All => {
                if allowed {
                    scope.denied_group_ids.retain(|id| *id != group_id);
                } else {
                    scope.denied_group_ids.push(group_id);
                }
            }
            PluginScopeMode::Selected => {
                if allowed {
                    scope.allowed_group_ids.push(group_id);
                } else {
                    scope.allowed_group_ids.retain(|id| *id != group_id);
                }
            }
            PluginScopeMode::None => {
                if allowed {
                    scope.group_scope = PluginScopeMode::Selected;
                    scope.allowed_group_ids.push(group_id);
                }
            }
        }
        scope.normalize();

        let now = crate::clock::db_now().timestamp_millis();
        plugins::Entity::update_many()
            .col_expr(
                plugins::Column::GroupScope,
                Expr::value(scope.group_scope.as_str()),
            )
            .col_expr(
                plugins::Column::Revision,
                Expr::col(plugins::Column::Revision).add(1),
            )
            .col_expr(plugins::Column::UpdatedAtMs, Expr::value(now))
            .filter(plugins::Column::PluginId.eq(plugin))
            .exec(&tx)
            .await?;

        // 仅重建该插件的群组维度规则，保持私聊规则不变。
        plugin_scope_targets::Entity::delete_many()
            .filter(plugin_scope_targets::Column::PluginId.eq(plugin))
            .filter(plugin_scope_targets::Column::GroupId.is_not_null())
            .exec(&tx)
            .await?;

        let mut rows = Vec::new();
        for &gid in &scope.allowed_group_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(None),
                group_id: Set(Some(gid)),
                rule: Set(PluginScopeRule::Allow.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        for &gid in &scope.denied_group_ids {
            rows.push(plugin_scope_targets::ActiveModel {
                plugin_id: Set(plugin.to_owned()),
                user_id: Set(None),
                group_id: Set(Some(gid)),
                rule: Set(PluginScopeRule::Deny.as_str().to_owned()),
                created_at_ms: Set(now),
                ..Default::default()
            });
        }
        if !rows.is_empty() {
            plugin_scope_targets::Entity::insert_many(rows)
                .exec(&tx)
                .await?;
        }

        tx.commit().await?;
        self.invalidate_plugin_control_plane();
        Ok(scope)
    }

    /// 供账号合并事务迁移并去重 `nuono_plugin_scope_targets` 中的用户规则。
    pub(crate) async fn merge_plugin_scope_targets_on<C: ConnectionTrait>(
        tx: &C,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<(u64, u64)> {
        let source_rows = plugin_scope_targets::Entity::find()
            .filter(plugin_scope_targets::Column::UserId.eq(source_user_id))
            .all(tx)
            .await?;
        if source_rows.is_empty() {
            return Ok((0, 0));
        }
        let target_rows = plugin_scope_targets::Entity::find()
            .filter(plugin_scope_targets::Column::UserId.eq(target_user_id))
            .all(tx)
            .await?;
        let existing: BTreeSet<(String, String)> = target_rows
            .into_iter()
            .map(|row| (row.plugin_id, row.rule))
            .collect();
        let mut moved = 0u64;
        let mut deduped = 0u64;
        for row in source_rows {
            if existing.contains(&(row.plugin_id.clone(), row.rule.clone())) {
                plugin_scope_targets::Entity::delete_by_id(row.id)
                    .exec(tx)
                    .await?;
                deduped += 1;
            } else {
                let mut active: plugin_scope_targets::ActiveModel = row.into();
                active.user_id = Set(Some(target_user_id));
                sea_orm::ActiveModelTrait::update(active, tx).await?;
                moved += 1;
            }
        }
        Ok((moved, deduped))
    }

    /// 供 Agent 运行时校验 `plugin.<PluginName>.*` 工具在当前会话中是否允许暴露和执行。
    pub async fn is_plugin_allowed_for_agent_context(
        &self,
        plugin_id: &str,
        ctx: &nuono_app::agent::AgentContext,
    ) -> Result<bool> {
        let site = self.plugin_site_snapshot().await?;
        let Some(crate::plugin_control_plane::PluginSiteRecord::Ready(entry)) =
            site.plugins.get(plugin_id)
        else {
            return Ok(false);
        };
        if !entry.policy.enabled {
            return Ok(false);
        }
        if entry.policy.plugin_role == PluginRole::Service.as_str() {
            return Ok(true);
        }
        let scope = &entry.scope;
        let is_group = ctx.message_type == "group" || ctx.quota_group_id.is_some();
        if is_group {
            let group_id = match ctx.quota_group_id {
                Some(id) => Some(id),
                None => {
                    let native = ctx
                        .native
                        .as_ref()
                        .and_then(|n| n.conversation.as_ref())
                        .and_then(|conv| {
                            crate::groups::GroupIdentity::from_conversation(conv)
                                .ok()
                                .flatten()
                        })
                        .map(|identity| identity.native_group_id)
                        .or_else(|| ctx.group_id.map(|id| id.to_string()));
                    if let Some(native_id) = native {
                        groups::Entity::find()
                            .filter(groups::Column::Platform.eq(&ctx.platform))
                            .filter(groups::Column::NativeGroupId.eq(native_id))
                            .one(self.orm())
                            .await?
                            .map(|row| row.id)
                    } else {
                        None
                    }
                }
            };
            let allowed = match group_id {
                Some(gid) => scope.allows_group(gid),
                None => scope.group_scope == PluginScopeMode::All,
            };
            if !allowed {
                return Ok(false);
            }
            if entry.policy.allow_group_overrides
                && let Some(gid) = group_id
            {
                let overrides = self
                    .plugin_overrides_for_target(crate::plugin_overrides::OverrideTarget::Group(
                        gid,
                    ))
                    .await?;
                if matches!(
                    overrides.get(plugin_id),
                    Some(crate::plugin_control_plane::PluginOverrideRecord::Ready(row))
                        if row.enabled == Some(false)
                ) || matches!(
                    overrides.get(plugin_id),
                    Some(crate::plugin_control_plane::PluginOverrideRecord::Broken(_))
                ) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }

        let user_id = ctx.account_chat_owner().or(ctx.quota_account_id);
        if !scope.allows_direct(user_id) {
            return Ok(false);
        }
        if entry.policy.allow_user_overrides
            && let Some(uid) = user_id
        {
            let overrides = self
                .plugin_overrides_for_target(crate::plugin_overrides::OverrideTarget::User(uid))
                .await?;
            if matches!(
                overrides.get(plugin_id),
                Some(crate::plugin_control_plane::PluginOverrideRecord::Ready(row))
                    if row.enabled == Some(false)
            ) || matches!(
                overrides.get(plugin_id),
                Some(crate::plugin_control_plane::PluginOverrideRecord::Broken(_))
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 批量读取指定群 ID 对应的规范群对象（供插件准入范围视图展示群名、群号和平台）。
    pub async fn groups_by_ids(&self, ids: &[i64]) -> Result<HashMap<i64, groups::Model>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = groups::Entity::find()
            .filter(groups::Column::Id.is_in(ids.iter().copied()))
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(|row| (row.id, row)).collect())
    }

    /// 批量读取指定账号 ID 对应的基础信息（供插件准入范围视图展示用户名与显示名）。
    pub async fn users_by_ids(&self, ids: &[i64]) -> Result<HashMap<i64, users::orm::Model>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = users::orm::Entity::find()
            .filter(users::orm::Column::Id.is_in(ids.iter().copied()))
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(|row| (row.id, row)).collect())
    }
}

/// 在应用 `m0003_plugin_access_scopes` 迁移时，将旧 `service_config_json` 中的
/// `area` / `white_list` / `black_list` 一次性无损转换为新的结构化准入范围，并移除旧键。
pub(crate) async fn migrate_legacy_plugin_scopes<C: ConnectionTrait>(tx: &C) -> Result<()> {
    let backend = tx.get_database_backend();
    let rows = tx
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT plugin_id, plugin_role, service_config_json FROM nuono_plugins",
        ))
        .await?;
    if rows.is_empty() {
        return Ok(());
    }

    // 预加载已知规范群组和已验证平台身份映射，避免逐条重复查库。
    let group_rows = tx
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT id, native_group_id FROM nuono_groups",
        ))
        .await?;
    let mut groups_by_native: HashMap<String, Vec<i64>> = HashMap::new();
    for row in group_rows {
        let id: i64 = row.try_get("", "id")?;
        let native_id: String = row.try_get("", "native_group_id")?;
        groups_by_native.entry(native_id).or_default().push(id);
    }

    let user_rows = tx
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT user_id, native_user_id FROM nuono_platform_identities",
        ))
        .await?;
    let mut users_by_native: HashMap<String, Vec<i64>> = HashMap::new();
    for row in user_rows {
        let user_id: i64 = row.try_get("", "user_id")?;
        let native_id: String = row.try_get("", "native_user_id")?;
        users_by_native.entry(native_id).or_default().push(user_id);
    }

    let now = chrono::Utc::now().timestamp_millis();
    for row in rows {
        let plugin_id: String = row.try_get("", "plugin_id")?;
        let plugin_role: String = row.try_get("", "plugin_role")?;
        let raw_service: String = row.try_get("", "service_config_json")?;
        let Ok(mut service) =
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw_service)
        else {
            continue;
        };

        let legacy_area = service.remove("area");
        let legacy_white = service.remove("white_list");
        let legacy_black = service.remove("black_list");
        if legacy_area.is_none() && legacy_white.is_none() && legacy_black.is_none() {
            continue;
        }

        let is_service = plugin_role == PluginRole::Service.as_str();
        let (mut group_scope, mut direct_scope) = if is_service {
            (PluginScopeMode::All, PluginScopeMode::All)
        } else {
            match legacy_area
                .as_ref()
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_uppercase())
                .as_deref()
            {
                Some("GROUP") => (PluginScopeMode::All, PluginScopeMode::None),
                Some("DIRECT" | "PRIVATE") => (PluginScopeMode::None, PluginScopeMode::All),
                _ => (PluginScopeMode::All, PluginScopeMode::All),
            }
        };

        let extract_ids = |value: Option<serde_json::Value>| -> Vec<String> {
            value
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|item| item.as_str().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty())
                .collect()
        };

        let mut allowed_groups = BTreeSet::new();
        let mut denied_groups = BTreeSet::new();
        let mut allowed_users = BTreeSet::new();
        let mut denied_users = BTreeSet::new();

        if !is_service {
            let white_ids = extract_ids(legacy_white);
            if !white_ids.is_empty() {
                for raw_id in &white_ids {
                    if let Some(gids) = groups_by_native.get(raw_id) {
                        allowed_groups.extend(gids.iter().copied());
                    }
                    if let Some(uids) = users_by_native.get(raw_id) {
                        allowed_users.extend(uids.iter().copied());
                    }
                }
                if group_scope == PluginScopeMode::All {
                    group_scope = PluginScopeMode::Selected;
                }
                if direct_scope == PluginScopeMode::All {
                    direct_scope = PluginScopeMode::Selected;
                }
            }

            for raw_id in extract_ids(legacy_black) {
                if let Some(gids) = groups_by_native.get(&raw_id) {
                    denied_groups.extend(gids.iter().copied());
                }
                if let Some(uids) = users_by_native.get(&raw_id) {
                    denied_users.extend(uids.iter().copied());
                }
            }
        }

        let cleaned_service = serde_json::Value::Object(service).to_string();
        let update_sql = match backend {
            DbBackend::Sqlite => {
                "UPDATE nuono_plugins SET group_scope = ?1, direct_scope = ?2, service_config_json = ?3, updated_at_ms = ?4 WHERE plugin_id = ?5"
            }
            _ => {
                "UPDATE nuono_plugins SET group_scope = $1, direct_scope = $2, service_config_json = $3, updated_at_ms = $4 WHERE plugin_id = $5"
            }
        };
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            update_sql,
            [
                group_scope.as_str().into(),
                direct_scope.as_str().into(),
                cleaned_service.into(),
                now.into(),
                plugin_id.clone().into(),
            ],
        ))
        .await?;

        let insert_group_sql = match backend {
            DbBackend::Sqlite => {
                "INSERT OR IGNORE INTO nuono_plugin_scope_targets (plugin_id, group_id, rule, created_at_ms) VALUES (?1, ?2, ?3, ?4)"
            }
            _ => {
                "INSERT INTO nuono_plugin_scope_targets (plugin_id, group_id, rule, created_at_ms) VALUES ($1, $2, $3, $4) ON CONFLICT (plugin_id, group_id, rule) DO NOTHING"
            }
        };
        for (ids, rule) in [
            (&allowed_groups, PluginScopeRule::Allow),
            (&denied_groups, PluginScopeRule::Deny),
        ] {
            for &group_id in ids {
                tx.execute_raw(Statement::from_sql_and_values(
                    backend,
                    insert_group_sql,
                    [
                        plugin_id.clone().into(),
                        group_id.into(),
                        rule.as_str().into(),
                        now.into(),
                    ],
                ))
                .await?;
            }
        }

        let insert_user_sql = match backend {
            DbBackend::Sqlite => {
                "INSERT OR IGNORE INTO nuono_plugin_scope_targets (plugin_id, user_id, rule, created_at_ms) VALUES (?1, ?2, ?3, ?4)"
            }
            _ => {
                "INSERT INTO nuono_plugin_scope_targets (plugin_id, user_id, rule, created_at_ms) VALUES ($1, $2, $3, $4) ON CONFLICT (plugin_id, user_id, rule) DO NOTHING"
            }
        };
        for (ids, rule) in [
            (&allowed_users, PluginScopeRule::Allow),
            (&denied_users, PluginScopeRule::Deny),
        ] {
            for &user_id in ids {
                tx.execute_raw(Statement::from_sql_and_values(
                    backend,
                    insert_user_sql,
                    [
                        plugin_id.clone().into(),
                        user_id.into(),
                        rule.as_str().into(),
                        now.into(),
                    ],
                ))
                .await?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::GroupIdentity;

    #[tokio::test]
    async fn save_and_toggle_group_plugin_access_scope_and_delete_group_cleanly() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("WuWaNN", "1.0.0", &serde_json::json!({}))
            .await
            .unwrap();
        let group_a = db
            .ensure_group(&GroupIdentity::onebot("10001"), "鸣潮群")
            .await
            .unwrap();
        let group_b = db
            .ensure_group(&GroupIdentity::onebot("10002"), "工作群")
            .await
            .unwrap();

        // 默认全开放
        let initial = db.plugin_access_scope("WuWaNN").await.unwrap();
        assert_eq!(initial.group_scope, PluginScopeMode::All);
        assert_eq!(initial.direct_scope, PluginScopeMode::All);
        assert!(initial.allows_group(group_a.id));
        assert!(initial.allows_group(group_b.id));

        // 设为仅指定群 A 开放 + 禁止私聊
        let saved = db
            .save_plugin_access_scope(
                "WuWaNN",
                &PluginAccessScope {
                    group_scope: PluginScopeMode::Selected,
                    direct_scope: PluginScopeMode::None,
                    allowed_group_ids: vec![group_a.id],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(saved.allows_group(group_a.id));
        assert!(!saved.allows_group(group_b.id));
        assert!(!saved.allows_direct(None));

        // 管理员在群 B 页快捷点击「向本群开放」
        let updated = db
            .set_group_plugin_scope_access("WuWaNN", group_b.id, true)
            .await
            .unwrap();
        assert_eq!(updated.group_scope, PluginScopeMode::Selected);
        assert!(updated.allows_group(group_a.id));
        assert!(updated.allows_group(group_b.id));

        // 删除群 B 时同步清理 scope_targets，不触发外键冲突
        db.delete_group(group_b.id).await.unwrap();
        let after_delete = db.plugin_access_scope("WuWaNN").await.unwrap();
        assert_eq!(after_delete.allowed_group_ids, vec![group_a.id]);

        // 禁止全部群后，从单群快捷开放自动切回 selected 并放行该群
        db.save_plugin_access_scope(
            "WuWaNN",
            &PluginAccessScope {
                group_scope: PluginScopeMode::None,
                direct_scope: PluginScopeMode::None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let reopened = db
            .set_group_plugin_scope_access("WuWaNN", group_a.id, true)
            .await
            .unwrap();
        assert_eq!(reopened.group_scope, PluginScopeMode::Selected);
        assert!(reopened.allows_group(group_a.id));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migrate_legacy_plugin_scopes_converts_area_and_lists_and_strips_json_keys() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("LegacyPlugin", "1.0.0", &serde_json::json!({}))
            .await
            .unwrap();
        let group = db
            .ensure_group(&GroupIdentity::onebot("556677"), "旧白名单群")
            .await
            .unwrap();

        let tx = db.begin_write().await.unwrap();
        tx.execute_raw(Statement::from_sql_and_values(
            db.backend(),
            "UPDATE nuono_plugins SET service_config_json = $1 WHERE plugin_id = 'LegacyPlugin'",
            [serde_json::json!({
                "prefix": ["ww"],
                "area": "GROUP",
                "white_list": ["556677"],
                "black_list": []
            })
            .to_string()
            .into()],
        ))
        .await
        .unwrap();
        migrate_legacy_plugin_scopes(&tx).await.unwrap();
        tx.commit().await.unwrap();

        let scope = db.plugin_access_scope("LegacyPlugin").await.unwrap();
        assert_eq!(scope.group_scope, PluginScopeMode::Selected);
        assert_eq!(scope.direct_scope, PluginScopeMode::None);
        assert_eq!(scope.allowed_group_ids, vec![group.id]);

        let cfg = db.plugin_configuration("LegacyPlugin").await.unwrap();
        assert_eq!(cfg.service.get("prefix"), Some(&serde_json::json!(["ww"])));
        assert!(!cfg.service.contains_key("area"));
        assert!(!cfg.service.contains_key("white_list"));
        assert!(!cfg.service.contains_key("black_list"));

        db.shutdown().await.unwrap();
    }
}
