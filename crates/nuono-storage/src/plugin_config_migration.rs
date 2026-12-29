//! 插件配置版本升级与启动期废弃字段清理：在同一写事务内对插件全局配置差异及所有用户/群组级配置覆盖项执行原子更新。
use crate::{
    Database,
    entity::{plugin_overrides, plugins},
    error::{NuonoError, Result},
    plugins::PluginConfiguration,
};
use nuono_app::config_schema::ConfigurationTarget;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DbBackend, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    Set, TransactionTrait,
};
use serde_json::{Map, Value};

/// 单条用户/群组覆盖配置在迁移或校验时的内存快照（已还原密钥字段明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginOverrideMigrationEntry {
    pub id: i64,
    pub target: ConfigurationTarget,
    pub enabled: Option<bool>,
    pub revision: i64,
    pub values: Map<String, Value>,
    pub service: Map<String, Value>,
}

/// 启动期同步（版本升级或废弃字段清理）交给上层校验回调的完整事务输入。
#[derive(Debug, Clone)]
pub struct PluginConfigurationMigrationInput {
    pub from_version: i64,
    pub revision: i64,
    pub global_values: Map<String, Value>,
    pub global_service: Map<String, Value>,
    pub overrides: Vec<PluginOverrideMigrationEntry>,
}

/// 上层完成格式迁移或废弃字段清理并校验通过后返回的目标状态。
#[derive(Debug, Clone)]
pub struct PluginConfigurationMigrationOutput {
    pub global_values: Map<String, Value>,
    pub global_service: Map<String, Value>,
    pub overrides: Vec<PluginOverrideMigrationEntry>,
    /// 本次同步中自动清理的已删除旧字段名列表（已去重排序）。
    pub pruned_keys: Vec<String>,
}

/// 启动期配置同步执行结果，供核心层输出可观测日志。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginConfigurationUpgradeOutcome {
    pub upgraded: bool,
    pub pruned_keys: Vec<String>,
}

fn parse_object(raw: &str) -> Result<Map<String, Value>> {
    serde_json::from_str::<Map<String, Value>>(raw)
        .map_err(|_| NuonoError::ConfigValidation("配置差异必须是 JSON 对象".into()))
}

fn override_target(row: &plugin_overrides::Model) -> Result<ConfigurationTarget> {
    match (row.user_id, row.group_id) {
        (Some(id), None) => Ok(ConfigurationTarget::User(id)),
        (None, Some(id)) => Ok(ConfigurationTarget::Group(id)),
        _ => Err(NuonoError::ConfigValidation("覆盖对象约束无效".into())),
    }
}

fn secret_scope(target: ConfigurationTarget) -> String {
    match target {
        ConfigurationTarget::Global => String::new(),
        ConfigurationTarget::User(id) => format!("user.{id}."),
        ConfigurationTarget::Group(id) => format!("group.{id}."),
    }
}

impl Database {
    /// 在一致事务快照下读取指定插件的全局配置与全部用户/群组覆盖项（密钥字段已还原明文）。
    pub async fn plugin_configuration_with_overrides(
        &self,
        plugin: &str,
    ) -> Result<(PluginConfiguration, Vec<PluginOverrideMigrationEntry>)> {
        let tx = if self.backend() == DbBackend::Postgres {
            self.orm()
                .begin_with_config(
                    Some(sea_orm::IsolationLevel::RepeatableRead),
                    Some(sea_orm::AccessMode::ReadOnly),
                )
                .await?
        } else {
            self.orm().begin().await?
        };
        let global = plugins::Entity::find_by_id(plugin)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        let mut global_values = parse_object(&global.config_json)?;
        crate::plugin_global_settings::hydrate_secrets(&tx, plugin, &mut global_values).await?;
        let global_service = parse_object(&global.service_config_json)?;
        let rows = plugin_overrides::Entity::find()
            .filter(plugin_overrides::Column::PluginId.eq(plugin))
            .order_by_asc(plugin_overrides::Column::Id)
            .all(&tx)
            .await?;
        let mut overrides = Vec::with_capacity(rows.len());
        for row in rows {
            let target = override_target(&row)?;
            let mut values = parse_object(&row.config_patch_json)?;
            crate::plugin_global_settings::hydrate_secrets(&tx, plugin, &mut values).await?;
            let service = parse_object(&row.service_patch_json)?;
            overrides.push(PluginOverrideMigrationEntry {
                id: row.id,
                target,
                enabled: row.enabled,
                revision: row.revision,
                values,
                service,
            });
        }
        tx.commit().await?;
        Ok((
            PluginConfiguration {
                values: global_values,
                service: global_service,
                revision: global.revision,
                config_version: global.config_version,
            },
            overrides,
        ))
    }

    pub async fn upgrade_plugin_configuration<F>(
        &self,
        plugin: &str,
        version: i64,
        secret_fields: &[String],
        convert: F,
    ) -> Result<PluginConfigurationUpgradeOutcome>
    where
        F: FnOnce(PluginConfigurationMigrationInput) -> Result<PluginConfigurationMigrationOutput>
            + Send,
    {
        if version <= 0 {
            return Err(NuonoError::ConfigValidation(
                "插件配置格式版本必须大于零".into(),
            ));
        }
        self.plugin_configuration(plugin).await?;
        let tx = self.begin_write().await?;
        let mut query = plugins::Entity::find_by_id(plugin);
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let global = query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        if version < global.config_version {
            return Err(NuonoError::ConfigValidation(
                "插件代码配置版本低于已保存版本，拒绝降级解释".into(),
            ));
        }
        let mut global_values = parse_object(&global.config_json)?;
        crate::plugin_global_settings::hydrate_secrets(&tx, plugin, &mut global_values).await?;
        let global_service = parse_object(&global.service_config_json)?;

        let mut rows = plugin_overrides::Entity::find()
            .filter(plugin_overrides::Column::PluginId.eq(plugin))
            .order_by_asc(plugin_overrides::Column::Id);
        if self.backend() == DbBackend::Postgres {
            rows = rows.lock_exclusive();
        }
        let row_models = rows.all(&tx).await?;
        let mut overrides = Vec::with_capacity(row_models.len());
        for row in &row_models {
            let target = override_target(row)?;
            let mut values = parse_object(&row.config_patch_json)?;
            crate::plugin_global_settings::hydrate_secrets(&tx, plugin, &mut values).await?;
            let service = parse_object(&row.service_patch_json)?;
            overrides.push(PluginOverrideMigrationEntry {
                id: row.id,
                target,
                enabled: row.enabled,
                revision: row.revision,
                values,
                service,
            });
        }

        let original_global_values = global_values.clone();
        let original_global_service = global_service.clone();
        let original_overrides = overrides.clone();

        let output = convert(PluginConfigurationMigrationInput {
            from_version: global.config_version,
            revision: global.revision,
            global_values,
            global_service,
            overrides,
        })?;

        if output.overrides.len() != row_models.len() {
            return Err(NuonoError::ConfigValidation(
                "配置迁移返回的覆盖项数量与数据库记录不一致".into(),
            ));
        }

        let version_changed = global.config_version != version;
        let global_changed = output.global_values != original_global_values
            || output.global_service != original_global_service;
        let any_override_changed = output
            .overrides
            .iter()
            .zip(&original_overrides)
            .any(|(next, orig)| next.values != orig.values || next.service != orig.service);

        if version_changed || global_changed || any_override_changed {
            let previous_version = global.config_version;
            let now = chrono::Utc::now().timestamp_millis();

            for ((row, orig), next) in row_models
                .into_iter()
                .zip(original_overrides)
                .zip(output.overrides)
            {
                if row.id != next.id || orig.target != next.target {
                    return Err(NuonoError::ConfigValidation(
                        "配置迁移返回的覆盖项身份不匹配".into(),
                    ));
                }
                let changed = next.values != orig.values || next.service != orig.service;
                if !version_changed && !changed {
                    continue;
                }
                let mut next_values = next.values;
                let scope = secret_scope(next.target);
                crate::plugin_global_settings::store_scoped_secrets(
                    &tx,
                    plugin,
                    &scope,
                    &mut next_values,
                    secret_fields,
                )
                .await?;
                if row.enabled.is_none() && next_values.is_empty() && next.service.is_empty() {
                    plugin_overrides::Entity::delete_by_id(row.id)
                        .exec(&tx)
                        .await?;
                } else {
                    let revision = row
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| NuonoError::Conflict("覆盖版本已耗尽".into()))?;
                    let mut active: plugin_overrides::ActiveModel = row.into();
                    active.config_patch_json = Set(Value::Object(next_values).to_string());
                    active.service_patch_json = Set(Value::Object(next.service).to_string());
                    active.revision = Set(revision);
                    active.updated_at_ms = Set(now);
                    active.update(&tx).await?;
                }
            }

            if version_changed || global_changed {
                let mut converted_values = output.global_values;
                crate::plugin_global_settings::store_secrets(
                    &tx,
                    plugin,
                    &mut converted_values,
                    secret_fields,
                )
                .await?;
                let revision = global
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| NuonoError::Conflict("全局配置版本已耗尽".into()))?;
                let mut active: plugins::ActiveModel = global.into();
                active.config_json = Set(Value::Object(converted_values).to_string());
                active.service_config_json = Set(Value::Object(output.global_service).to_string());
                active.config_version = Set(version);
                active.revision = Set(revision);
                active.updated_at_ms = Set(now);
                crate::plugins::save_configuration_on(&tx, active).await?;
            }

            crate::plugin_global_settings::purge_unused_plugin_secrets_on(&tx, plugin).await?;

            if version_changed {
                let mut details = serde_json::json!({
                    "from_version": previous_version.to_string(),
                    "to_version": version.to_string(),
                });
                if !output.pruned_keys.is_empty() {
                    details["pruned_keys"] = serde_json::json!(output.pruned_keys);
                }
                crate::db::append_audit_on(
                    &tx,
                    crate::db::AuditEvent {
                        actor_user_id: None,
                        actor_plugin_id: Some(plugin),
                        action: "plugin.config.upgrade",
                        result: "success",
                        subject_user_id: None,
                        group_id: None,
                        operation_id: None,
                        details,
                    },
                )
                .await?;
            } else {
                crate::db::append_audit_on(
                    &tx,
                    crate::db::AuditEvent {
                        actor_user_id: None,
                        actor_plugin_id: Some(plugin),
                        action: "plugin.config.prune",
                        result: "success",
                        subject_user_id: None,
                        group_id: None,
                        operation_id: None,
                        details: serde_json::json!({
                            "version": version.to_string(),
                            "pruned_keys": output.pruned_keys,
                        }),
                    },
                )
                .await?;
            }
        }
        tx.commit().await?;
        self.invalidate_plugin_control_plane();
        Ok(PluginConfigurationUpgradeOutcome {
            upgraded: version_changed,
            pruned_keys: output.pruned_keys,
        })
    }

    /// 原子提交全局配置保存/重置，并同步清理指定覆盖记录中已失效的坏字段。
    pub async fn save_plugin_configuration_and_clean_overrides_as(
        &self,
        actor: Option<i64>,
        plugin: &str,
        configuration: &PluginConfiguration,
        secret_fields: &[String],
        override_removals: &[(i64, Vec<String>, Vec<String>)],
    ) -> Result<i64> {
        if override_removals.is_empty() {
            return self
                .save_plugin_configuration_as(actor, plugin, configuration, secret_fields)
                .await;
        }
        if configuration.revision <= 0 || configuration.config_version <= 0 {
            return Err(NuonoError::ConfigValidation("插件配置版本无效".into()));
        }
        let tx = self.begin_write().await?;
        let actor_user = match actor {
            Some(actor_id) => {
                Some(crate::plugin_global_settings::lock_administrator(&tx, actor_id).await?)
            }
            None => None,
        };
        let mut query = plugins::Entity::find_by_id(plugin);
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let row = query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::PluginNotFound(plugin.into()))?;
        if row.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str()
            && actor_user.as_ref().is_some_and(|user| user.role != "owner")
        {
            return Err(NuonoError::PermissionDenied(
                "仅部署所有者可配置底层服务插件".into(),
            ));
        }
        if row.revision != configuration.revision
            || row.config_version != configuration.config_version
        {
            return Err(NuonoError::Conflict("插件配置版本冲突，请刷新".into()));
        }
        let revision = row
            .revision
            .checked_add(1)
            .ok_or_else(|| NuonoError::Conflict("配置版本已耗尽".into()))?;
        let now = chrono::Utc::now().timestamp_millis();

        for (override_id, remove_values, remove_service) in override_removals {
            if remove_values.is_empty() && remove_service.is_empty() {
                continue;
            }
            let mut override_query = plugin_overrides::Entity::find_by_id(*override_id)
                .filter(plugin_overrides::Column::PluginId.eq(plugin));
            if self.backend() == DbBackend::Postgres {
                override_query = override_query.lock_exclusive();
            }
            let Some(override_row) = override_query.one(&tx).await? else {
                continue;
            };
            let target = override_target(&override_row)?;
            let mut values = parse_object(&override_row.config_patch_json)?;
            crate::plugin_global_settings::hydrate_secrets(&tx, plugin, &mut values).await?;
            let mut service = parse_object(&override_row.service_patch_json)?;
            let mut changed = false;
            for key in remove_values {
                changed |= values.remove(key).is_some();
            }
            for key in remove_service {
                changed |= service.remove(key).is_some();
            }
            if !changed {
                continue;
            }
            let scope = secret_scope(target);
            let storable_override_secrets: Vec<String> = secret_fields
                .iter()
                .filter(|key| values.get(*key).is_none_or(Value::is_string))
                .cloned()
                .collect();
            crate::plugin_global_settings::store_scoped_secrets(
                &tx,
                plugin,
                &scope,
                &mut values,
                &storable_override_secrets,
            )
            .await?;
            if override_row.enabled.is_none() && values.is_empty() && service.is_empty() {
                plugin_overrides::Entity::delete_by_id(override_row.id)
                    .exec(&tx)
                    .await?;
            } else {
                let next_rev = override_row
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| NuonoError::Conflict("覆盖版本已耗尽".into()))?;
                let mut active: plugin_overrides::ActiveModel = override_row.into();
                active.config_patch_json = Set(Value::Object(values).to_string());
                active.service_patch_json = Set(Value::Object(service).to_string());
                active.revision = Set(next_rev);
                active.updated_at_ms = Set(now);
                active.update(&tx).await?;
            }
        }

        let mut global_values = configuration.values.clone();
        crate::plugin_global_settings::store_secrets(
            &tx,
            plugin,
            &mut global_values,
            secret_fields,
        )
        .await?;
        let mut active: plugins::ActiveModel = row.into();
        active.config_version = Set(configuration.config_version);
        active.config_json = Set(Value::Object(global_values).to_string());
        active.service_config_json = Set(Value::Object(configuration.service.clone()).to_string());
        active.revision = Set(revision);
        active.updated_at_ms = Set(now);
        crate::plugins::save_configuration_on(&tx, active).await?;
        crate::plugin_global_settings::purge_unused_plugin_secrets_on(&tx, plugin).await?;
        crate::db::append_audit_on(
            &tx,
            crate::db::AuditEvent {
                actor_user_id: actor,
                actor_plugin_id: if actor.is_none() { Some(plugin) } else { None },
                action: "plugin.config.update",
                result: "success",
                subject_user_id: None,
                group_id: None,
                operation_id: None,
                details: serde_json::json!({
                    "plugin_id": plugin,
                    "revision": revision.to_string(),
                    "secret_fields": secret_fields,
                    "cleaned_override_count": override_removals.len(),
                }),
            },
        )
        .await?;
        tx.commit().await?;
        self.invalidate_plugin_control_plane();
        Ok(revision)
    }
}
