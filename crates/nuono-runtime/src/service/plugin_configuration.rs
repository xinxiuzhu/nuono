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

/// 将单条群/个人覆盖补丁叠加到站点默认 JSON 值上，返回最终值以及是否修改了服务配置字段。
fn apply_override_patch(
    plugin: &str,
    schema: &crate::config::schema::ConfigSchema,
    field_policy: &nuono_storage::plugins::PluginOverrideFieldPolicy,
    target: Option<OverrideTarget>,
    values: &mut serde_json::Value,
    row: &nuono_storage::plugin_overrides::Override,
) -> Result<bool> {
    let object = values
        .as_object_mut()
        .ok_or_else(|| NuonoError::ConfigValidation("全局配置不是对象".into()))?;
    let mut has_service_override = false;
    for (is_service_patch, raw) in [
        (false, &row.config_patch_json),
        (true, &row.service_patch_json),
    ] {
        if raw.trim().is_empty() || raw == "{}" {
            continue;
        }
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
            if is_service_patch {
                has_service_override = true;
            }
            object.insert(key, value);
        }
    }
    Ok(has_service_override)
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
        apply_override_patch(plugin, &schema, &field_policy, target, &mut values, &row)?;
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
/// 与 `event_configurations` 共用同一套控制面快照与稀疏覆盖缓存，覆盖未声明配置 schema 的插件，
/// 并自动过滤底层服务型插件（`PluginRole::Service`），避免把未开放给当前群聊/私聊的插件暴露出去。
pub async fn is_plugin_visible_for_help(
    db: &Database,
    plugin: &str,
    scope_target: ScopeTarget,
) -> bool {
    if nuono_plugin::config::runtime_configuration(plugin).is_some_and(|cfg| !cfg.enabled) {
        return false;
    }
    let site = match db.plugin_site_snapshot().await {
        Ok(site) => site,
        Err(error) => {
            tracing::warn!(plugin, %error, "核验插件帮助可见性失败，已按默认隐藏处理");
            return false;
        }
    };
    let entry = match site.plugins.get(plugin) {
        Some(nuono_storage::plugin_control_plane::PluginSiteRecord::Ready(entry)) => entry,
        Some(nuono_storage::plugin_control_plane::PluginSiteRecord::Broken(error)) => {
            tracing::warn!(plugin, %error, "插件配置快照损坏，帮助目录按默认隐藏处理");
            return false;
        }
        None => return true,
    };
    if entry.policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str() {
        return false;
    }
    if !entry.policy.enabled {
        return false;
    }
    let scope_allowed = match scope_target {
        ScopeTarget::Group(group_id) => entry.scope.allows_group(group_id),
        ScopeTarget::Direct(user_id) => entry.scope.allows_direct(user_id),
        ScopeTarget::System => true,
    };
    if !scope_allowed {
        return false;
    }
    let permitted = match scope_target.override_target() {
        Some(OverrideTarget::User(_)) => entry.policy.allow_user_overrides,
        Some(OverrideTarget::Group(_)) => entry.policy.allow_group_overrides,
        None => false,
    };
    if !permitted {
        return true;
    }
    let Some(target) = scope_target.override_target() else {
        return true;
    };
    match db.plugin_overrides_for_target(target).await {
        Ok(overrides) => match overrides.get(plugin) {
            Some(nuono_storage::plugin_control_plane::PluginOverrideRecord::Ready(row)) => {
                row.enabled.unwrap_or(true)
            }
            Some(nuono_storage::plugin_control_plane::PluginOverrideRecord::Broken(error)) => {
                tracing::warn!(plugin, %error, "插件覆盖记录损坏，帮助目录按默认隐藏处理");
                false
            }
            None => true,
        },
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
) -> Result<nuono_plugin::config::RuntimeConfigurationScope> {
    let scope_target = resolve_event_scope_target(db, event).await?;
    event_configurations_for_scope(db, manager, scope_target).await
}

/// 基于已解析的会话目标构建单次事件的插件运行时配置作用域。
///
/// 命中全站快照且无受限准入范围和目标覆盖时，直接 O(1) 复用共享 `Arc<HashMap>`，
/// 零 SQL 查询、零 JSON 解析、零堆分配，并保留宿主前缀路由快路径与 `LiveConfig::snapshot()` 指针命中。
pub async fn event_configurations_for_scope(
    db: &Database,
    manager: &PluginConfigManager,
    scope_target: ScopeTarget,
) -> Result<nuono_plugin::config::RuntimeConfigurationScope> {
    let site = db.plugin_site_snapshot().await?;
    let compiled = manager.site_runtime_configurations(&site).await;
    let override_target = scope_target.override_target();

    let need_overrides = match override_target {
        Some(OverrideTarget::Group(_)) => site.any_group_overrides_allowed,
        Some(OverrideTarget::User(_)) => site.any_user_overrides_allowed,
        None => false,
    };
    let overrides = if need_overrides && let Some(target) = override_target {
        Some(db.plugin_overrides_for_target(target).await?)
    } else {
        None
    };

    let has_target_overrides = overrides.as_ref().is_some_and(|map| !map.is_empty());
    let has_scope_restriction = match scope_target {
        ScopeTarget::Group(_) => site.any_restricted_group_scope,
        ScopeTarget::Direct(_) => site.any_restricted_direct_scope,
        ScopeTarget::System => false,
    };

    if !has_target_overrides && !has_scope_restriction {
        return Ok(
            nuono_plugin::config::RuntimeConfigurationScope::from_shared(
                Arc::clone(&compiled.unconstrained_map),
                false,
            ),
        );
    }

    let mut configurations = HashMap::with_capacity(compiled.entries.len());
    let mut has_service_overrides = false;
    let empty_json = Arc::new(serde_json::json!({}));

    for (plugin, base) in &compiled.entries {
        if !base.loaded_ok {
            configurations.insert(
                plugin.clone(),
                nuono_plugin::config::RuntimePluginConfiguration {
                    values: Arc::clone(&base.values),
                    enabled: false,
                },
            );
            continue;
        }
        let Some(nuono_storage::plugin_control_plane::PluginSiteRecord::Ready(site_entry)) =
            site.plugins.get(plugin)
        else {
            configurations.insert(
                plugin.clone(),
                nuono_plugin::config::RuntimePluginConfiguration {
                    values: Arc::clone(&empty_json),
                    enabled: false,
                },
            );
            continue;
        };

        let is_service =
            site_entry.policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str();
        let scope_allowed = if is_service {
            true
        } else {
            match scope_target {
                ScopeTarget::Group(group_id) => site_entry.scope.allows_group(group_id),
                ScopeTarget::Direct(user_id) => site_entry.scope.allows_direct(user_id),
                ScopeTarget::System => true,
            }
        };
        let permitted = if is_service {
            false
        } else {
            match override_target {
                Some(OverrideTarget::User(_)) => site_entry.policy.allow_user_overrides,
                Some(OverrideTarget::Group(_)) => site_entry.policy.allow_group_overrides,
                None => false,
            }
        };

        let override_record = if permitted {
            overrides.as_ref().and_then(|map| map.get(plugin))
        } else {
            None
        };

        match override_record {
            None => {
                configurations.insert(
                    plugin.clone(),
                    nuono_plugin::config::RuntimePluginConfiguration {
                        values: Arc::clone(&base.values),
                        enabled: base.site_enabled && scope_allowed,
                    },
                );
            }
            Some(nuono_storage::plugin_control_plane::PluginOverrideRecord::Broken(message)) => {
                manager
                    .set_runtime_error(plugin, Some(message.clone()))
                    .await;
                configurations.insert(
                    plugin.clone(),
                    nuono_plugin::config::RuntimePluginConfiguration {
                        values: Arc::clone(&empty_json),
                        enabled: false,
                    },
                );
            }
            Some(nuono_storage::plugin_control_plane::PluginOverrideRecord::Ready(row)) => {
                let enabled = base.site_enabled && scope_allowed && row.enabled.unwrap_or(true);
                let has_patch = (row.config_patch_json != "{}"
                    && !row.config_patch_json.trim().is_empty())
                    || (row.service_patch_json != "{}"
                        && !row.service_patch_json.trim().is_empty());
                if !has_patch {
                    configurations.insert(
                        plugin.clone(),
                        nuono_plugin::config::RuntimePluginConfiguration {
                            values: Arc::clone(&base.values),
                            enabled,
                        },
                    );
                    continue;
                }
                let Some(schema) = manager.get_schema(plugin).await else {
                    manager
                        .set_runtime_error(
                            plugin,
                            Some(NuonoError::PluginNotFound(plugin.clone()).to_string()),
                        )
                        .await;
                    configurations.insert(
                        plugin.clone(),
                        nuono_plugin::config::RuntimePluginConfiguration {
                            values: Arc::clone(&empty_json),
                            enabled: false,
                        },
                    );
                    continue;
                };
                let mut merged = base.values.as_ref().clone();
                match apply_override_patch(
                    plugin,
                    &schema,
                    &site_entry.field_policy,
                    override_target,
                    &mut merged,
                    row,
                ) {
                    Ok(service_modified) => {
                        has_service_overrides |= service_modified;
                        configurations.insert(
                            plugin.clone(),
                            nuono_plugin::config::RuntimePluginConfiguration {
                                values: Arc::new(merged),
                                enabled,
                            },
                        );
                    }
                    Err(error) => {
                        manager
                            .set_runtime_error(plugin, Some(error.to_string()))
                            .await;
                        configurations.insert(
                            plugin.clone(),
                            nuono_plugin::config::RuntimePluginConfiguration {
                                values: Arc::clone(&empty_json),
                                enabled: false,
                            },
                        );
                    }
                }
            }
        }
    }

    Ok(
        nuono_plugin::config::RuntimeConfigurationScope::from_shared(
            Arc::new(configurations),
            has_service_overrides,
        ),
    )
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

    #[tokio::test]
    async fn event_configurations_reuses_shared_snapshot_and_invalidates_on_writes() {
        let db = nuono_storage::test_support::test_db(2).await;
        let dir = std::env::temp_dir().join(format!("nuono-cp-scope-{}", uuid::Uuid::new_v4()));
        let manager = PluginConfigManager::with_database(dir.clone(), db.clone());
        let schema = plugin_fields_to_schema(&[PluginConfigField::text(
            "greeting",
            "问候语",
            "",
            "site-default",
        )
        .group_scoped()])
        .unwrap();
        manager
            .register_with_service_config(
                "alpha",
                schema.clone(),
                Some(
                    &crate::core::plugin_service::ServicePolicy::new("alpha")
                        .auto_listen_enabled(true),
                ),
            )
            .await
            .unwrap();
        manager.register("beta", schema).await.unwrap();

        let owner = db
            .create_user(crate::db::NewUser {
                username: "scope_owner".into(),
                email: None,
                password: "a-valid-password-123".into(),
                role: "owner".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap()
            .id;
        let group = db
            .ensure_group(
                &nuono_storage::groups::GroupIdentity::onebot("99001"),
                "群A",
            )
            .await
            .unwrap();
        let other_group = db
            .ensure_group(
                &nuono_storage::groups::GroupIdentity::onebot("99002"),
                "群B",
            )
            .await
            .unwrap();

        // 热路径连续两次解析：共享同一底层配置映射与 `Arc<Value>`，且无服务前缀覆盖。
        let first = event_configurations_for_scope(&db, &manager, ScopeTarget::Group(group.id))
            .await
            .unwrap();
        let second =
            event_configurations_for_scope(&db, &manager, ScopeTarget::Group(other_group.id))
                .await
                .unwrap();
        assert!(!first.has_service_overrides());
        assert!(!second.has_service_overrides());
        assert!(
            Arc::ptr_eq(first.entries(), second.entries()),
            "无覆盖且无受限准入范围时应直接复用全站共享映射"
        );
        assert!(Arc::ptr_eq(
            &first.get("alpha").unwrap().values,
            &second.get("alpha").unwrap().values
        ));

        // 开放群覆盖并在群 A 写入业务字段与服务字段覆盖，写后立即生效且仅影响群 A。
        let policy = db.plugin_policy("alpha").await.unwrap();
        db.save_plugin_policy(
            owner,
            "alpha",
            nuono_storage::plugin_global_settings::PluginPolicyPatch {
                expected_revision: policy.revision,
                allow_group_overrides: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let admin = ConfigurationActor {
            user_id: owner,
            mode: nuono_app::configuration::ConfigurationMode::Administrator,
        };
        save(
            &db,
            &manager,
            &admin,
            "alpha",
            OverrideTarget::Group(group.id),
            OverridePatch {
                config_version: 1,
                set_config: serde_json::json!({ "greeting": "group-a-hi" })
                    .as_object()
                    .unwrap()
                    .clone(),
                set_service: serde_json::json!({ "auto_listen_enabled": false })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let group_a_scope =
            event_configurations_for_scope(&db, &manager, ScopeTarget::Group(group.id))
                .await
                .unwrap();
        assert!(group_a_scope.has_service_overrides());
        assert_eq!(
            group_a_scope.get("alpha").unwrap().values["greeting"],
            "group-a-hi"
        );
        assert_eq!(
            group_a_scope.get("alpha").unwrap().values["auto_listen_enabled"],
            false
        );
        assert_eq!(
            group_a_scope.get("beta").unwrap().values["greeting"],
            "site-default"
        );

        // 群 B 仍无覆盖，应继续走全站零分配共享映射且 `has_service_overrides == false`。
        let group_b_scope =
            event_configurations_for_scope(&db, &manager, ScopeTarget::Group(other_group.id))
                .await
                .unwrap();
        assert!(!group_b_scope.has_service_overrides());
        assert_eq!(
            group_b_scope.get("alpha").unwrap().values["greeting"],
            "site-default"
        );

        // 模拟单插件 `beta` 的库中配置结构损坏（合法 JSON 但非对象）：仅禁用 `beta`，不影响健康的 `alpha`。
        use sea_orm::{ConnectionTrait, Statement};
        db.orm()
            .execute_raw(Statement::from_string(
                db.backend(),
                "UPDATE nuono_plugins SET config_json = '[]' WHERE plugin_id = 'beta'",
            ))
            .await
            .unwrap();
        db.invalidate_plugin_control_plane();

        let isolated =
            event_configurations_for_scope(&db, &manager, ScopeTarget::Group(other_group.id))
                .await
                .unwrap();
        assert!(isolated.get("alpha").unwrap().enabled);
        assert!(!isolated.get("beta").unwrap().enabled);
        assert!(manager.status("beta").await.runtime_error.is_some());

        db.shutdown().await.unwrap();
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
