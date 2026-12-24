//! 个人级与群级插件配置读写共用的应用层服务。
use crate::{
    config::{ConfigValue, PluginConfigManager},
    db::Database,
    error::{NuonoError, Result},
};
use nuono_app::configuration::ConfigurationActor;
use nuono_app::plugin_scope::PluginAccessScope;
use nuono_storage::plugin_overrides::{OverridePatch, OverrideTarget};
use std::{collections::HashMap, sync::Arc};

/// 解析运行时配置时用于校验站点级准入范围的会话目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeTarget {
    /// 群聊会话（规范群对象 ID）。
    Group(i64),
    /// 私聊会话（已绑定站内账号 ID，未绑定则为 `None`）。
    Direct(Option<i64>),
    /// 系统内部/非会话路径（无群/私聊范围限制）。
    System,
}

impl ScopeTarget {
    #[must_use]
    pub const fn override_target(self) -> Option<OverrideTarget> {
        match self {
            Self::Group(id) => Some(OverrideTarget::Group(id)),
            Self::Direct(Some(id)) => Some(OverrideTarget::User(id)),
            Self::Direct(None) | Self::System => None,
        }
    }
}

pub async fn resolve(
    db: &Database,
    manager: &PluginConfigManager,
    plugin: &str,
    target: Option<OverrideTarget>,
) -> Result<nuono_plugin::config::RuntimePluginConfiguration> {
    let scope_target = match target {
        Some(OverrideTarget::Group(id)) => ScopeTarget::Group(id),
        Some(OverrideTarget::User(id)) => ScopeTarget::Direct(Some(id)),
        None => ScopeTarget::System,
    };
    resolve_with_scope_target(db, manager, plugin, scope_target).await
}

pub async fn resolve_with_scope_target(
    db: &Database,
    manager: &PluginConfigManager,
    plugin: &str,
    scope_target: ScopeTarget,
) -> Result<nuono_plugin::config::RuntimePluginConfiguration> {
    let (policy, field_policy, saved, scope, row) = db
        .plugin_configuration_snapshot(plugin, scope_target.override_target())
        .await?;
    resolve_snapshot(
        manager,
        plugin,
        scope_target,
        policy,
        field_policy,
        saved,
        &scope,
        row,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "配置快照聚合了策略、字段策略、准入范围与覆盖行"
)]
pub(crate) async fn resolve_snapshot(
    manager: &PluginConfigManager,
    plugin: &str,
    scope_target: ScopeTarget,
    policy: nuono_storage::entity::plugins::Model,
    field_policy: nuono_storage::plugins::PluginOverrideFieldPolicy,
    saved: nuono_storage::plugins::PluginConfiguration,
    scope: &PluginAccessScope,
    row: Option<nuono_storage::plugin_overrides::Override>,
) -> Result<nuono_plugin::config::RuntimePluginConfiguration> {
    let mut values = manager.runtime_from_configuration(plugin, &saved).await?;
    let target = scope_target.override_target();
    let is_service = policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str();
    let scope_allowed = if is_service {
        true
    } else {
        match scope_target {
            ScopeTarget::Group(group_id) => scope.allows_group(group_id),
            ScopeTarget::Direct(user_id) => scope.allows_direct(user_id),
            ScopeTarget::System => true,
        }
    };
    let permitted = if is_service {
        false
    } else {
        match target {
            Some(OverrideTarget::User(_)) => policy.allow_user_overrides,
            Some(OverrideTarget::Group(_)) => policy.allow_group_overrides,
            None => false,
        }
    };
    let row = if permitted { row } else { None };
    let enabled =
        policy.enabled && scope_allowed && row.as_ref().and_then(|row| row.enabled).unwrap_or(true);
    if let Some(row) = row {
        let schema = manager
            .get_schema(plugin)
            .await
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        let object = values
            .as_object_mut()
            .ok_or_else(|| NuonoError::ConfigValidation("全局配置不是对象".into()))?;
        for raw in [&row.config_patch_json, &row.service_patch_json] {
            let patch: serde_json::Map<String, serde_json::Value> = serde_json::from_str(raw)?;
            for (key, value) in patch {
                let Some(field) = schema.get(&key) else {
                    tracing::warn!(
                        plugin,
                        key = %key,
                        ?target,
                        "分支覆盖字段已不在当前插件声明中，已忽略并回落到站点默认"
                    );
                    continue;
                };
                let scope_permitted = match target {
                    Some(OverrideTarget::User(_)) => {
                        field.user_scoped() && field_policy.allows_user_field(&key)
                    }
                    Some(OverrideTarget::Group(_)) => {
                        field.group_scoped() && field_policy.allows_group_field(&key)
                    }
                    None => false,
                };
                if !scope_permitted {
                    tracing::warn!(
                        plugin,
                        key = %key,
                        ?target,
                        "分支覆盖字段已不允许当前对象覆盖，已忽略并回落到站点默认"
                    );
                    continue;
                }
                let typed: ConfigValue = match serde_json::from_value(value.clone()) {
                    Ok(typed) => typed,
                    Err(error) => {
                        tracing::warn!(
                            plugin,
                            key = %key,
                            ?target,
                            %error,
                            "分支覆盖字段类型已不兼容，已忽略并回落到站点默认"
                        );
                        continue;
                    }
                };
                if let Err(error) =
                    crate::config::plugin_config::validate_config_value(&key, &typed, field)
                {
                    tracing::warn!(
                        plugin,
                        key = %key,
                        ?target,
                        %error,
                        "分支覆盖字段值不符合最新校验规则，已忽略并回落到站点默认"
                    );
                    continue;
                }
                object.insert(key, value);
            }
        }
    }
    Ok(nuono_plugin::config::RuntimePluginConfiguration {
        values: Arc::new(values),
        enabled,
    })
}

pub async fn save(
    db: &Database,
    manager: &PluginConfigManager,
    actor: &ConfigurationActor,
    plugin: &str,
    target: OverrideTarget,
    patch: OverridePatch,
) -> Result<Option<nuono_storage::plugin_overrides::Override>> {
    let policy = db.plugin_policy(plugin).await?;
    if policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str() {
        return Err(NuonoError::PermissionDenied(
            "底层服务插件不支持个人或群级配置覆盖".into(),
        ));
    }
    let field_policy = db.plugin_override_field_policy(plugin).await?;
    let schema = manager
        .get_schema(plugin)
        .await
        .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
    for key in patch
        .set_config
        .keys()
        .chain(patch.set_service.keys())
        .chain(&patch.remove_config)
        .chain(&patch.remove_service)
    {
        let field = schema
            .get(key)
            .ok_or_else(|| NuonoError::ConfigValidation(format!("未声明的配置字段 {key}")))?;
        let is_write = patch.set_config.contains_key(key) || patch.set_service.contains_key(key);
        let permitted = match target {
            OverrideTarget::User(_) => {
                field.user_scoped() && (!is_write || field_policy.allows_user_field(key))
            }
            OverrideTarget::Group(_) => {
                field.group_scoped() && (!is_write || field_policy.allows_group_field(key))
            }
        };
        if !permitted {
            return Err(NuonoError::PermissionDenied(format!(
                "配置字段 {key} 当前未开放给此类对象覆盖"
            )));
        }
        let service = crate::config::plugin_config::is_service_field(key);
        if service != (patch.set_service.contains_key(key) || patch.remove_service.contains(key)) {
            return Err(NuonoError::ConfigValidation(format!(
                "字段 {key} 的业务/服务分类错误"
            )));
        }
    }
    for (key, value) in patch.set_config.iter().chain(&patch.set_service) {
        let typed: ConfigValue = serde_json::from_value(value.clone())?;
        crate::config::plugin_config::validate_config_value(key, &typed, &schema[key])
            .map_err(NuonoError::ConfigValidation)?;
    }
    db.save_plugin_override_with_secrets(
        actor,
        plugin,
        target,
        patch,
        &crate::config::plugin_config::secret_fields(&schema),
    )
    .await
}

pub async fn resolve_event_scope_target(
    db: &Database,
    event: Option<&nuono_domain::DomainEvent>,
) -> Result<ScopeTarget> {
    match event.and_then(|event| event.conversation.as_ref()) {
        Some(nuono_domain::ConversationRef::Direct { participant, .. }) => Ok(ScopeTarget::Direct(
            db.account_for_platform_identity(participant).await?,
        )),
        Some(conversation) => {
            let identity = nuono_storage::groups::GroupIdentity::from_conversation(conversation)?
                .ok_or_else(|| NuonoError::Validation("群对象身份缺失".into()))?;
            let group = db.ensure_group(&identity, "").await?;
            if !group.enabled {
                return Err(NuonoError::PermissionDenied("群对象已停用".into()));
            }
            Ok(ScopeTarget::Group(group.id))
        }
        None => Ok(ScopeTarget::System),
    }
}

/// 判断插件在指定会话目标下是否允许对用户展示在帮助目录中。
///
/// 与 `event_configurations` 共用同一套数据库准入范围与覆盖判定，覆盖未声明配置 schema 的插件，
/// 并自动过滤底层服务型插件（`PluginRole::Service`），避免把未开放给当前群聊/私聊的插件暴露出去。
pub async fn is_plugin_visible_for_help(
    db: &Database,
    plugin: &str,
    scope_target: ScopeTarget,
) -> bool {
    if nuono_plugin::config::runtime_configuration(plugin).is_some_and(|cfg| !cfg.enabled) {
        return false;
    }
    match db
        .plugin_configuration_snapshot(plugin, scope_target.override_target())
        .await
    {
        Ok((policy, _field_policy, _saved, scope, row)) => {
            if policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str() {
                return false;
            }
            if !policy.enabled {
                return false;
            }
            let scope_allowed = match scope_target {
                ScopeTarget::Group(group_id) => scope.allows_group(group_id),
                ScopeTarget::Direct(user_id) => scope.allows_direct(user_id),
                ScopeTarget::System => true,
            };
            if !scope_allowed {
                return false;
            }
            let permitted = match scope_target.override_target() {
                Some(OverrideTarget::User(_)) => policy.allow_user_overrides,
                Some(OverrideTarget::Group(_)) => policy.allow_group_overrides,
                None => false,
            };
            if permitted {
                row.and_then(|item| item.enabled).unwrap_or(true)
            } else {
                true
            }
        }
        Err(NuonoError::PluginNotFound(_)) => true,
        Err(error) => {
            tracing::warn!(plugin, %error, "核验插件帮助可见性失败，已按默认隐藏处理");
            false
        }
    }
}

pub async fn event_configurations(
    db: &Database,
    manager: &PluginConfigManager,
    event: Option<&nuono_domain::DomainEvent>,
) -> Result<HashMap<String, nuono_plugin::config::RuntimePluginConfiguration>> {
    let scope_target = resolve_event_scope_target(db, event).await?;
    let mut configurations = HashMap::new();
    for plugin in manager.list_configs().await {
        let configuration =
            match resolve_with_scope_target(db, manager, &plugin, scope_target).await {
                Ok(value) => value,
                Err(error) => {
                    manager
                        .set_runtime_error(&plugin, Some(error.to_string()))
                        .await;
                    nuono_plugin::config::RuntimePluginConfiguration {
                        values: Arc::new(serde_json::json!({})),
                        enabled: false,
                    }
                }
            };
        configurations.insert(plugin, configuration);
    }
    Ok(configurations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::plugin_config::plugin_fields_to_schema;
    use nuono_plugin::core::config_schema::PluginConfigField;

    #[tokio::test]
    async fn stale_or_disallowed_override_keys_fall_back_to_site_default() {
        let db = nuono_storage::test_support::test_db(2).await;
        let dir = std::env::temp_dir().join(format!("nuono-override-{}", uuid::Uuid::new_v4()));
        let manager = PluginConfigManager::with_database(dir.clone(), db.clone());
        let schema = plugin_fields_to_schema(&[
            PluginConfigField::text("greeting", "问候语", "", "site-greeting").group_scoped(),
            PluginConfigField::number("limit", "上限", "", 5).group_scoped(),
            PluginConfigField::text("admin_only", "站点字段", "", "site-only"),
        ])
        .unwrap();
        manager.register("probe", schema).await.unwrap();

        let policy = nuono_storage::entity::plugins::Model {
            plugin_id: "probe".into(),
            plugin_role: nuono_app::plugin_role::PluginRole::default()
                .as_str()
                .into(),
            enabled: true,
            group_scope: "all".into(),
            direct_scope: "all".into(),
            allow_user_overrides: true,
            allow_group_overrides: true,
            slow_threshold_ms: None,
            trigger_policy_json: None,
            service_config_json: "{}".into(),
            config_json: "{}".into(),
            config_version: 1,
            table_prefix: None,
            schema_version: None,
            code_version: None,
            installed: true,
            portable_manifest_json: None,
            registry_updated_at_ms: None,
            revision: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let mut values = serde_json::Map::new();
        values.insert("greeting".into(), serde_json::json!("site-main-path"));
        let saved = nuono_storage::plugins::PluginConfiguration {
            values,
            service: serde_json::Map::new(),
            revision: 1,
            config_version: 1,
        };
        let stale_row = nuono_storage::plugin_overrides::Override {
            id: 1,
            plugin_id: "probe".into(),
            user_id: None,
            group_id: Some(9),
            enabled: Some(true),
            config_patch_json: serde_json::json!({
                "greeting": "group-branch",
                "removed_field": "legacy",
                "admin_only": "disallowed-override",
                "limit": "wrong-type",
            })
            .to_string(),
            service_patch_json: "{}".into(),
            revision: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        let resolved = resolve_snapshot(
            &manager,
            "probe",
            ScopeTarget::Group(9),
            policy.clone(),
            Default::default(),
            saved.clone(),
            &PluginAccessScope::default(),
            Some(stale_row),
        )
        .await
        .unwrap();

        assert!(resolved.enabled);
        assert_eq!(resolved.values["greeting"], "group-branch");
        assert_eq!(resolved.values["admin_only"], "site-only");
        assert_eq!(resolved.values["limit"], 5);
        assert!(resolved.values.get("removed_field").is_none());

        // 站长按字段关闭 `greeting` 的群覆盖后，运行时必须忽略该字段的历史群覆盖并回落到站点默认。
        let locked_fields = nuono_storage::plugins::PluginOverrideFieldPolicy {
            disabled_user_fields: vec![],
            disabled_group_fields: vec!["greeting".into()],
        };
        let locked_resolved = resolve_snapshot(
            &manager,
            "probe",
            ScopeTarget::Group(9),
            policy,
            locked_fields,
            saved,
            &PluginAccessScope::default(),
            Some(nuono_storage::plugin_overrides::Override {
                id: 1,
                plugin_id: "probe".into(),
                user_id: None,
                group_id: Some(9),
                enabled: Some(true),
                config_patch_json: serde_json::json!({"greeting": "group-branch", "limit": 9})
                    .to_string(),
                service_patch_json: "{}".into(),
                revision: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
            }),
        )
        .await
        .unwrap();
        assert_eq!(locked_resolved.values["greeting"], "site-main-path");
        assert_eq!(locked_resolved.values["limit"], 9);

        db.shutdown().await.unwrap();
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn override_field_policy_blocks_writes_but_allows_clearing_locked_fields() {
        let db = nuono_storage::test_support::test_db(2).await;
        let dir = std::env::temp_dir().join(format!("nuono-field-policy-{}", uuid::Uuid::new_v4()));
        let manager = PluginConfigManager::with_database(dir.clone(), db.clone());
        let schema = plugin_fields_to_schema(&[
            PluginConfigField::text("greeting", "问候语", "", "site-greeting")
                .user_scoped()
                .group_scoped(),
            PluginConfigField::number("limit", "上限", "", 5)
                .user_scoped()
                .group_scoped(),
        ])
        .unwrap();
        manager.register("probe", schema).await.unwrap();

        let owner = db
            .create_user(crate::db::NewUser {
                username: "owner".into(),
                email: None,
                password: "a-valid-password-123".into(),
                role: "owner".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap()
            .id;
        let member = db
            .create_user(crate::db::NewUser {
                username: "member".into(),
                email: None,
                password: "a-valid-password-123".into(),
                role: "user".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap()
            .id;
        let group = db
            .ensure_group(
                &nuono_storage::groups::GroupIdentity {
                    platform: "qq".into(),
                    namespace: "".into(),
                    conversation_kind: "group:numeric".into(),
                    native_parent_id: "".into(),
                    native_group_id: "10086".into(),
                },
                "test-group",
            )
            .await
            .unwrap();
        db.sync_plugin("probe", "1.0.0", &serde_json::json!({}))
            .await
            .unwrap();
        let policy = db.plugin_policy("probe").await.unwrap();
        db.save_plugin_policy(
            owner,
            "probe",
            nuono_storage::plugin_global_settings::PluginPolicyPatch {
                expected_revision: policy.revision,
                allow_user_overrides: Some(true),
                allow_group_overrides: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 锁定前用户先写入 `greeting` 覆盖。
        let user_actor = ConfigurationActor {
            user_id: member,
            mode: nuono_app::configuration::ConfigurationMode::Account,
        };
        let saved = save(
            &db,
            &manager,
            &user_actor,
            "probe",
            OverrideTarget::User(member),
            OverridePatch {
                config_version: 1,
                set_config: serde_json::json!({ "greeting": "my-hi", "limit": 9 })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();

        // 站长分别锁定个人维度 `greeting` 与群维度 `limit`。
        let policy = db.plugin_policy("probe").await.unwrap();
        db.save_plugin_policy(
            owner,
            "probe",
            nuono_storage::plugin_global_settings::PluginPolicyPatch {
                expected_revision: policy.revision,
                override_field_policy: Some(nuono_storage::plugins::PluginOverrideFieldPolicy {
                    disabled_user_fields: vec!["greeting".into()],
                    disabled_group_fields: vec!["limit".into()],
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 个人写入被锁字段应被拒绝。
        let err = save(
            &db,
            &manager,
            &user_actor,
            "probe",
            OverrideTarget::User(member),
            OverridePatch {
                expected_id: Some(saved.id),
                expected_revision: saved.revision,
                config_version: 1,
                set_config: serde_json::json!({ "greeting": "blocked" })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, NuonoError::PermissionDenied(_)));

        // 群写入被锁字段 `limit` 应被拒绝，但写未锁字段 `greeting` 应成功。
        let admin_actor = ConfigurationActor {
            user_id: owner,
            mode: nuono_app::configuration::ConfigurationMode::Administrator,
        };
        let err = save(
            &db,
            &manager,
            &admin_actor,
            "probe",
            OverrideTarget::Group(group.id),
            OverridePatch {
                config_version: 1,
                set_config: serde_json::json!({ "limit": 3 })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, NuonoError::PermissionDenied(_)));

        save(
            &db,
            &manager,
            &admin_actor,
            "probe",
            OverrideTarget::Group(group.id),
            OverridePatch {
                config_version: 1,
                set_config: serde_json::json!({ "greeting": "group-hi" })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 即使 `greeting` 已被锁定，用户仍可清除历史残留覆盖（恢复默认）。
        save(
            &db,
            &manager,
            &user_actor,
            "probe",
            OverrideTarget::User(member),
            OverridePatch {
                expected_id: Some(saved.id),
                expected_revision: saved.revision,
                config_version: 1,
                remove_config: vec!["greeting".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        db.shutdown().await.unwrap();
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
