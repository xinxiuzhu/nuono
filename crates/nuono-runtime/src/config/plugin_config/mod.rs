//! 插件业务配置与服务级触发配置的持久化管理。
//!
//! 数据库只保存显式差异，未覆盖字段使用代码默认值；自动注入的 prefix、
//! 权限和名单字段随后由插件宿主读取，决定触发器暴露与调度。这里的 schema
//! 校验面向管理输入，插件仍应在产生外部副作用前校验业务参数和权限。

use super::plugin_files::{
    PluginConfigFieldError, PluginConfigHandle, PluginConfigMigrationSource, PluginConfigStatus,
    PluginFiles, validate_name,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

use crate::config::schema::{ConfigSchema, ConfigValue};
#[cfg(test)]
use crate::core::config_schema::ConfigFieldUi;
use crate::core::plugin_service::ServicePolicy;
use crate::error::{NuonoError, Result};

/// 管理表单的一致快照；值、声明与版本必须一起取得，不能分别读取后拼接。
pub struct PluginConfigManagementSnapshot {
    pub schema: ConfigSchema,
    pub values: HashMap<String, ConfigValue>,
    pub overridden_keys: Vec<String>,
    pub status: PluginConfigStatus,
}

#[derive(Debug, serde::Serialize)]
pub struct PluginImportPreview {
    pub plugin_id: String,
    pub source_revision: String,
    pub database_revision: String,
    pub fields: Vec<PluginImportField>,
}
#[derive(Debug, serde::Serialize)]
pub struct PluginImportField {
    pub key: String,
    pub value: Option<serde_json::Value>,
    pub secret: bool,
    pub service: bool,
    pub conflict: bool,
    pub error: Option<String>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginImportChoice {
    Import,
    Inherit,
    KeepDatabase,
    Discard,
}
#[derive(Debug, serde::Deserialize)]
pub struct PluginImportRequest {
    pub source_revision: String,
    pub database_revision: String,
    pub fields: HashMap<String, PluginImportChoice>,
}

/// 站点级已编译插件运行时配置缓存条目。
#[derive(Debug, Clone)]
pub(crate) struct SiteRuntimeEntry {
    pub values: Arc<serde_json::Value>,
    pub site_enabled: bool,
    pub loaded_ok: bool,
}

/// 按 `(site_version, schema_epoch)` 编译缓存的全站默认插件运行时配置。
#[derive(Debug)]
pub(crate) struct CachedSiteRuntimeConfigurations {
    pub site_version: u64,
    pub schema_epoch: u64,
    pub entries: HashMap<String, SiteRuntimeEntry>,
    /// 当当前会话无受限准入范围且无目标覆盖时，可直接零分配共享注入的任务作用域映射。
    pub unconstrained_map: Arc<HashMap<String, nuono_plugin::config::RuntimePluginConfiguration>>,
}

/// 以数据库为权威来源并维护不可变运行时快照的插件配置管理器；
/// 未挂载数据库的独立调用方仍可使用基于本地文件的嵌入模式。
#[derive(Debug)]
pub struct PluginConfigManager {
    schemas: Arc<RwLock<HashMap<String, ConfigSchema>>>,
    resources: RwLock<
        HashMap<String, Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>>,
    >,
    versions: RwLock<HashMap<String, i64>>,
    declared_versions: RwLock<HashMap<String, i64>>,
    import_secret_declarations: RwLock<HashMap<String, Vec<crate::plugin::PluginSecretField>>>,
    // 未完成的历史迁移只保留校验输入，不向表单或普通配置读写发布候选声明。
    migration_candidates: Mutex<HashMap<String, ConfigSchema>>,
    // 启动校验冲突的插件仅保留修复态 schema，供管理面板展示冲突、单字段重置与覆盖保存，不参与运行期派发。
    failed_schemas: RwLock<HashMap<String, ConfigSchema>>,
    // schema 或已声明版本变动时递增，用于校验站点级编译配置缓存是否仍新鲜。
    runtime_schema_epoch: AtomicU64,
    site_runtime_cache: std::sync::RwLock<Option<Arc<CachedSiteRuntimeConfigurations>>>,
    config_dir: PathBuf,
    database: Option<crate::db::Database>,
    files: PluginFiles,
    writes: Mutex<()>,
}

impl PluginConfigManager {
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            schemas: Arc::new(RwLock::new(HashMap::new())),
            resources: RwLock::new(HashMap::new()),
            versions: RwLock::new(HashMap::new()),
            declared_versions: RwLock::new(HashMap::new()),
            import_secret_declarations: RwLock::new(HashMap::new()),
            migration_candidates: Mutex::new(HashMap::new()),
            failed_schemas: RwLock::new(HashMap::new()),
            runtime_schema_epoch: AtomicU64::new(1),
            site_runtime_cache: std::sync::RwLock::new(None),
            config_dir,
            database: None,
            files: PluginFiles::default(),
            writes: Mutex::new(()),
        }
    }

    /// schema 或版本变更后递增代次并清空站点级运行时配置缓存。
    pub(super) fn invalidate_site_runtime_cache(&self) {
        self.runtime_schema_epoch.fetch_add(1, Ordering::AcqRel);
        *self
            .site_runtime_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 按站点控制面快照编译或复用全站默认运行时配置表；命中缓存时零分配、零 JSON 校验。
    pub(crate) async fn site_runtime_configurations(
        &self,
        site: &nuono_storage::plugin_control_plane::PluginSiteSnapshot,
    ) -> Arc<CachedSiteRuntimeConfigurations> {
        let epoch_before = self.runtime_schema_epoch.load(Ordering::Acquire);
        if let Some(cached) = self
            .site_runtime_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && cached.site_version == site.version
            && cached.schema_epoch == epoch_before
        {
            return Arc::clone(cached);
        }

        let empty_json = Arc::new(serde_json::json!({}));
        let mut entries = HashMap::new();
        let mut unconstrained = HashMap::new();
        let mut errors_to_record: Vec<(String, String)> = Vec::new();

        {
            let schemas = self.schemas.read().await;
            let versions = self.versions.read().await;
            entries.reserve(schemas.len());
            unconstrained.reserve(schemas.len());

            for (plugin, schema) in schemas.iter() {
                let compiled = match site.plugins.get(plugin) {
                    Some(nuono_storage::plugin_control_plane::PluginSiteRecord::Ready(record)) => {
                        if versions.get(plugin).copied()
                            != Some(record.configuration.config_version)
                        {
                            Err("插件配置版本与当前代码不一致".to_owned())
                        } else {
                            database_values(schema, &record.configuration)
                                .and_then(|structured| {
                                    structured
                                        .into_iter()
                                        .map(|(key, value)| {
                                            serde_json::to_value(value.data_value())
                                                .map(|val| (key, val))
                                        })
                                        .collect::<std::result::Result<serde_json::Map<_, _>, _>>()
                                        .map(serde_json::Value::Object)
                                        .map_err(Into::into)
                                })
                                .map(|val| (Arc::new(val), record.policy.enabled))
                                .map_err(|err| err.to_string())
                        }
                    }
                    Some(nuono_storage::plugin_control_plane::PluginSiteRecord::Broken(msg)) => {
                        Err(msg.clone())
                    }
                    None => Err(NuonoError::PluginNotFound(plugin.clone()).to_string()),
                };

                match compiled {
                    Ok((values, site_enabled)) => {
                        unconstrained.insert(
                            plugin.clone(),
                            nuono_plugin::config::RuntimePluginConfiguration {
                                values: Arc::clone(&values),
                                enabled: site_enabled,
                            },
                        );
                        entries.insert(
                            plugin.clone(),
                            SiteRuntimeEntry {
                                values,
                                site_enabled,
                                loaded_ok: true,
                            },
                        );
                    }
                    Err(message) => {
                        errors_to_record.push((plugin.clone(), message));
                        unconstrained.insert(
                            plugin.clone(),
                            nuono_plugin::config::RuntimePluginConfiguration {
                                values: Arc::clone(&empty_json),
                                enabled: false,
                            },
                        );
                        entries.insert(
                            plugin.clone(),
                            SiteRuntimeEntry {
                                values: Arc::clone(&empty_json),
                                site_enabled: false,
                                loaded_ok: false,
                            },
                        );
                    }
                }
            }
        }

        for (plugin, message) in errors_to_record {
            self.set_runtime_error(&plugin, Some(message)).await;
        }

        let compiled = Arc::new(CachedSiteRuntimeConfigurations {
            site_version: site.version,
            schema_epoch: epoch_before,
            entries,
            unconstrained_map: Arc::new(unconstrained),
        });
        let mut cache = self
            .site_runtime_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if self.runtime_schema_epoch.load(Ordering::Acquire) == epoch_before {
            *cache = Some(Arc::clone(&compiled));
        }
        compiled
    }

    /// 创建基于数据库的运行时插件配置管理器，由源码插件声明提供默认值。
    pub fn with_database(config_dir: PathBuf, database: crate::db::Database) -> Self {
        Self::with_legacy_database(config_dir, database)
    }

    pub fn with_legacy_database(config_dir: PathBuf, database: crate::db::Database) -> Self {
        Self {
            database: Some(database),
            ..Self::new(config_dir)
        }
    }

    pub async fn resource_definitions(
        &self,
        name: &str,
    ) -> Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition> {
        self.resources
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default()
    }
    pub async fn register_resources(
        &self,
        name: &str,
        resources: Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>,
    ) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        for resource in &resources {
            resource.initial()?;
            if !keys.insert(&resource.key) {
                return Err(NuonoError::ConfigValidation("重复结构配置字段".into()));
            }
        }
        self.resources.write().await.insert(name.into(), resources);
        Ok(())
    }
    pub async fn resource_definition(
        &self,
        name: &str,
        key: &str,
    ) -> Result<nuono_app::configuration_resources::ConfigurationResourceDefinition> {
        self.resources
            .read()
            .await
            .get(name)
            .and_then(|resources| resources.iter().find(|r| r.key == key))
            .cloned()
            .ok_or_else(|| NuonoError::ConfigValidation(format!("未声明结构配置字段 {key}")))
    }
    async fn validate_resources(
        &self,
        name: &str,
        values: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        for resource in self.resources.read().await.get(name).into_iter().flatten() {
            if let Some(raw) = values.get(&resource.key) {
                let raw = raw.as_str().ok_or_else(|| {
                    NuonoError::ConfigValidation("结构配置必须使用 JSON 文本".into())
                })?;
                resource.check(&serde_json::from_str(raw)?)?;
            }
        }
        Ok(())
    }

    pub fn plugin_dir(&self, name: &str) -> PathBuf {
        self.config_dir.join(name)
    }

    /// 注册当前配置声明；数据库模式要求先明确处理尚未导入的 TOML。
    pub async fn register(&self, name: &str, schema: ConfigSchema) -> Result<()> {
        self.register_with_service_config(name, schema, None).await
    }

    pub async fn register_with_service_config(
        &self,
        name: &str,
        schema: ConfigSchema,
        service_config: Option<&ServicePolicy>,
    ) -> Result<()> {
        self.register_with_migration(name, schema, service_config, 1, None)
            .await
    }

    pub async fn register_with_migration(
        &self,
        name: &str,
        schema: ConfigSchema,
        service_config: Option<&ServicePolicy>,
        version: i64,
        migration: Option<&dyn nuono_app::config_schema::ConfigurationMigration>,
    ) -> Result<()> {
        validate_name(name)?;
        for (key, field) in &schema {
            nuono_plugin::config_validation::validate_config_ui_credentials(key, field.ui())
                .map_err(NuonoError::ConfigValidation)?;
        }
        if schema.contains_key("auto_listen_enabled") {
            return Err(NuonoError::ConfigValidation(
                "auto_listen_enabled 是框架自动监听设置，不能声明为插件业务配置".into(),
            ));
        }
        let _write = self.writes.lock().await;
        let mut combined = service_schema(service_config);
        combined.extend(schema);
        let schema = combined;
        self.declared_versions
            .write()
            .await
            .insert(name.into(), version);
        self.migration_candidates.lock().await.remove(name);

        if let Some(db) = &self.database {
            if let Err(error) = self.ensure_database_source(name).await {
                self.migration_candidates
                    .lock()
                    .await
                    .insert(name.to_owned(), schema);
                self.files.record_error(name, error.to_string()).await;
                return Err(error);
            }
            let resources = self
                .resources
                .read()
                .await
                .get(name)
                .cloned()
                .unwrap_or_default();
            let mut captured_revision = None;
            let mut captured_errors: Vec<PluginConfigFieldError> = Vec::new();
            let upgrade_result = db
                .upgrade_plugin_configuration(name, version, &secret_fields(&schema), |input| {
                    use nuono_app::config_schema::ConfigurationTarget;
                    use nuono_storage::plugin_config_migration::{
                        PluginConfigurationMigrationOutput, PluginOverrideMigrationEntry,
                    };

                    captured_revision = Some(input.revision.to_string());
                    let same_version = input.from_version == version;
                    let mut pruned_set = BTreeSet::new();

                    let mut global_values = if same_version || input.global_values.is_empty() {
                        input.global_values
                    } else {
                        migration
                            .ok_or_else(|| {
                                NuonoError::ConfigValidation(
                                    "配置格式改变但插件未提供转换器".into(),
                                )
                            })?
                            .upgrade(
                                input.from_version,
                                version,
                                ConfigurationTarget::Global,
                                &input.global_values,
                            )
                            .map_err(NuonoError::ConfigValidation)?
                    };
                    let mut global_service = input.global_service;
                    for key in prune_obsolete_fields(
                        &schema,
                        &mut global_values,
                        &mut global_service,
                        same_version,
                    ) {
                        pruned_set.insert(key);
                    }

                    let mut next_overrides = Vec::with_capacity(input.overrides.len());
                    for entry in input.overrides {
                        let mut values = if same_version || entry.values.is_empty() {
                            entry.values
                        } else {
                            migration
                                .ok_or_else(|| {
                                    NuonoError::ConfigValidation(
                                        "配置格式改变但插件未提供转换器".into(),
                                    )
                                })?
                                .upgrade(input.from_version, version, entry.target, &entry.values)
                                .map_err(NuonoError::ConfigValidation)?
                        };
                        let mut service = entry.service;
                        for key in
                            prune_obsolete_fields(&schema, &mut values, &mut service, same_version)
                        {
                            pruned_set.insert(key);
                        }
                        next_overrides.push(PluginOverrideMigrationEntry {
                            id: entry.id,
                            target: entry.target,
                            enabled: entry.enabled,
                            revision: entry.revision,
                            values,
                            service,
                        });
                    }

                    let field_errors = collect_configuration_errors(
                        &schema,
                        &resources,
                        &global_values,
                        &global_service,
                        &next_overrides,
                    );
                    if !field_errors.is_empty() {
                        let summary = format_field_errors_summary(&field_errors);
                        captured_errors = field_errors;
                        return Err(NuonoError::ConfigValidation(summary));
                    }

                    Ok(PluginConfigurationMigrationOutput {
                        global_values,
                        global_service,
                        overrides: next_overrides,
                        pruned_keys: pruned_set.into_iter().collect(),
                    })
                })
                .await;

            match upgrade_result {
                Ok(outcome) => {
                    if !outcome.pruned_keys.is_empty() {
                        warn!(
                            plugin = %name,
                            pruned_keys = ?outcome.pruned_keys,
                            "插件配置启动同步：已自动清理不再声明的旧配置字段"
                        );
                    }
                    self.failed_schemas.write().await.remove(name);
                    self.versions.write().await.insert(name.into(), version);
                    self.load_database(name, &schema).await?;
                    self.schemas.write().await.insert(name.to_owned(), schema);
                    self.invalidate_site_runtime_cache();
                    return Ok(());
                }
                Err(error) => {
                    if captured_revision.is_none() {
                        captured_revision = db
                            .plugin_policy(name)
                            .await
                            .ok()
                            .map(|policy| policy.revision.to_string());
                    }
                    self.record_failed_registration(
                        name,
                        schema,
                        error.to_string(),
                        captured_errors,
                        captured_revision,
                    )
                    .await;
                    return Err(error);
                }
            }
        }

        if let Err(error) = self.migrate_legacy_with_schema(name, None, &schema).await {
            self.migration_candidates
                .lock()
                .await
                .insert(name.to_string(), schema);
            self.files.record_error(name, error.to_string()).await;
            return Err(error);
        }
        if let Err(error) = self.ensure_config_file(name, &schema).await {
            self.files.record_error(name, error.to_string()).await;
            return Err(error);
        }

        // 文件和迁移通过候选声明校验后才发布；失败注册保留原有声明和有效快照。
        self.schemas.write().await.insert(name.to_string(), schema);
        self.invalidate_site_runtime_cache();
        debug!("已为插件 {} 初始化配置: {}/config.toml", name, name);
        Ok(())
    }

    pub async fn list_configs(&self) -> Vec<String> {
        self.schemas.read().await.keys().cloned().collect()
    }

    pub async fn get_schema(&self, name: &str) -> Option<ConfigSchema> {
        let schemas = self.schemas.read().await;
        schemas.get(name).cloned()
    }

    /// 插件当前是否处于启动配置冲突的待修复态（尚未进入运行期有效配置）。
    pub async fn is_in_config_recovery(&self, name: &str) -> bool {
        self.failed_schemas.read().await.contains_key(name)
    }

    async fn schema_for_management(&self, name: &str) -> Option<ConfigSchema> {
        if let Some(schema) = self.schemas.read().await.get(name).cloned() {
            return Some(schema);
        }
        self.failed_schemas.read().await.get(name).cloned()
    }

    async fn record_failed_registration(
        &self,
        name: &str,
        schema: ConfigSchema,
        message: String,
        field_errors: Vec<PluginConfigFieldError>,
        revision: Option<String>,
    ) {
        if !self.schemas.read().await.contains_key(name) {
            self.failed_schemas
                .write()
                .await
                .insert(name.to_owned(), schema);
        }
        self.files
            .record_validation_failure(name, message, field_errors, revision)
            .await;
    }

    pub async fn ensure_service_fields(&self, name: &str) -> Result<()> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        let schema = self
            .schemas
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        self.ensure_config_file(name, &schema).await
    }

    /// 表单仅由当前已注册的代码声明生成，用户文件不能定义表单或权限。
    pub async fn get_form_schema(&self, name: &str) -> Option<ConfigSchema> {
        self.schema_for_management(name).await
    }

    /// 读取当前配置值
    pub async fn get_values(&self, name: &str) -> Result<HashMap<String, ConfigValue>> {
        if !self.config_exists(name).await? && self.files.handle(name).await.is_none() {
            let schemas = self.schemas.read().await;
            let schema = schemas
                .get(name)
                .ok_or_else(|| NuonoError::ConfigLoad(format!("配置 '{}' 未注册", name)))?;
            return Ok(schema_to_defaults(schema));
        }

        let structured = self.read_structured(name).await?;
        Ok(structured
            .iter()
            .map(|(k, v)| (k.clone(), v.data_value()))
            .collect())
    }

    /// 返回同一轮读取的表单值和版本；配置校验冲突时保留声明元数据、尽力而为的有效值及结构化错误明细。
    pub async fn management_snapshot(&self, name: &str) -> Result<PluginConfigManagementSnapshot> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        let schema = self.schema_for_management(name).await.unwrap_or_default();
        let secret_keys: HashSet<String> = secret_fields(&schema).into_iter().collect();

        if let Some(db) = self.database.as_ref()
            && self.failed_schemas.read().await.contains_key(name)
        {
            let resources = self
                .resources
                .read()
                .await
                .get(name)
                .cloned()
                .unwrap_or_default();
            let (values, mut overridden_keys) =
                match db.plugin_configuration_with_overrides(name).await {
                    Ok((saved, overrides)) => {
                        let declared_version = self
                            .declared_versions
                            .read()
                            .await
                            .get(name)
                            .copied()
                            .unwrap_or(saved.config_version);
                        if saved.config_version == declared_version {
                            let mut inspect_values = saved.values.clone();
                            let mut inspect_service = saved.service.clone();
                            prune_obsolete_fields(
                                &schema,
                                &mut inspect_values,
                                &mut inspect_service,
                                true,
                            );
                            let mut inspect_overrides = overrides.clone();
                            for entry in &mut inspect_overrides {
                                prune_obsolete_fields(
                                    &schema,
                                    &mut entry.values,
                                    &mut entry.service,
                                    true,
                                );
                            }
                            let field_errors = collect_configuration_errors(
                                &schema,
                                &resources,
                                &inspect_values,
                                &inspect_service,
                                &inspect_overrides,
                            );
                            if !field_errors.is_empty() {
                                let summary = format_field_errors_summary(&field_errors);
                                self.files
                                    .record_validation_failure(
                                        name,
                                        summary,
                                        field_errors,
                                        Some(saved.revision.to_string()),
                                    )
                                    .await;
                            }
                        } else {
                            let current = self.status(name).await;
                            self.files
                                .record_validation_failure(
                                    name,
                                    current.error.unwrap_or_else(|| {
                                        "配置格式版本与当前插件声明不一致".into()
                                    }),
                                    current.field_errors,
                                    Some(saved.revision.to_string()),
                                )
                                .await;
                        }
                        let values = best_effort_values(&schema, &resources, &saved);
                        let overridden_keys = saved
                            .values
                            .keys()
                            .filter(|key| {
                                schema.contains_key(*key)
                                    && !is_service_field(key)
                                    && !secret_keys.contains(*key)
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        (values, overridden_keys)
                    }
                    Err(error) => {
                        let fallback_revision = db
                            .plugin_policy(name)
                            .await
                            .ok()
                            .map(|policy| policy.revision.to_string());
                        self.files
                            .record_validation_failure(
                                name,
                                error.to_string(),
                                Vec::new(),
                                fallback_revision,
                            )
                            .await;
                        (schema_to_defaults(&schema), Vec::new())
                    }
                };
            overridden_keys.sort();
            let status = self.status(name).await;
            return Ok(PluginConfigManagementSnapshot {
                schema,
                values,
                overridden_keys,
                status,
            });
        }

        let values = match self.read_structured_locked(name).await {
            Ok(structured) => structured
                .into_iter()
                .map(|(key, entry)| (key, entry.data_value()))
                .collect(),
            Err(error) => {
                self.files.record_error(name, error.to_string()).await;
                HashMap::new()
            }
        };
        let mut overridden_keys = if let Some(db) = self.database.as_ref() {
            match db.plugin_configuration(name).await {
                Ok(saved) => saved
                    .values
                    .keys()
                    .filter(|key| {
                        schema.contains_key(*key)
                            && !is_service_field(key)
                            && !secret_keys.contains(*key)
                    })
                    .cloned()
                    .collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            }
        } else {
            let defaults = schema_to_defaults(&schema);
            values
                .iter()
                .filter(|(key, value)| {
                    !is_service_field(key)
                        && !secret_keys.contains(*key)
                        && defaults.get(*key) != Some(*value)
                })
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>()
        };
        overridden_keys.sort();
        let status = self.status(name).await;
        Ok(PluginConfigManagementSnapshot {
            schema,
            values,
            overridden_keys,
            status,
        })
    }

    /// 读取插件运行时使用的扁平 JSON 值。
    ///
    /// 数据库中的显式差异覆盖当前代码默认值，运行时只读取验证后的扁平值。
    pub async fn runtime_from_configuration(
        &self,
        name: &str,
        saved: &nuono_storage::plugins::PluginConfiguration,
    ) -> Result<serde_json::Value> {
        let schemas = self.schemas.read().await;
        let schema = schemas
            .get(name)
            .ok_or_else(|| NuonoError::PluginNotFound(name.into()))?;
        if self.versions.read().await.get(name).copied() != Some(saved.config_version) {
            return Err(NuonoError::ConfigValidation(
                "插件配置版本与当前代码不一致".into(),
            ));
        }
        let values = database_values(schema, saved)?
            .into_iter()
            .map(|(key, value)| serde_json::to_value(value.data_value()).map(|value| (key, value)))
            .collect::<std::result::Result<serde_json::Map<_, _>, _>>()?;
        Ok(values.into())
    }

    pub async fn get_runtime_config(&self, name: &str) -> Result<serde_json::Value> {
        self.read_structured(name).await?;
        Ok(self
            .files
            .runtime(name)
            .await
            .unwrap_or_else(|| serde_json::json!({})))
    }

    /// 将持久化的运行时值覆盖到插件默认配置上。
    pub async fn merge_runtime_config(
        &self,
        name: &str,
        defaults: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut merged = match defaults {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        if let serde_json::Value::Object(file_values) = self.get_runtime_config(name).await? {
            merged.extend(file_values);
        }
        Ok(serde_json::Value::Object(merged))
    }

    /// 保存配置值（只更新 data 字段，保留元数据）
    pub async fn set_values(&self, name: &str, values: HashMap<String, ConfigValue>) -> Result<()> {
        self.set_values_if_revision(name, values, None).await
    }

    pub async fn set_values_if_revision(
        &self,
        name: &str,
        values: HashMap<String, ConfigValue>,
        expected: Option<&str>,
    ) -> Result<()> {
        self.set_values_with_snapshot(name, values, expected)
            .await
            .map(|_| ())
    }

    /// 在同一个写锁下读取当前配置及匹配的修订版本；非法配置明确失败。
    pub async fn read_latest(&self, name: &str) -> Result<nuono_plugin::PluginConfigSnapshot> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        let schema = self
            .schemas
            .read()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| NuonoError::ConfigLoad(format!("配置 '{name}' 未注册")))?;
        if self.database.is_some() {
            self.load_database(name, &schema).await?;
            return self
                .files
                .snapshot(name)
                .await
                .ok_or_else(|| NuonoError::ConfigLoad("插件配置快照不存在".into()));
        }
        self.migrate_legacy(name, None).await?;
        self.files
            .load(name, &self.config_path(name), &schema, true)
            .await?;
        self.files
            .snapshot(name)
            .await
            .ok_or_else(|| NuonoError::ConfigLoad("插件配置快照不存在".into()))
    }

    /// SDK 配置更新复用与管理面板相同的校验和写入路径，
    /// 但会校验期望版本号（CAS）并在释放锁前返回一致的写入后快照。
    pub async fn update_config_versioned(
        &self,
        name: &str,
        patch: serde_json::Value,
        expected: &str,
    ) -> Result<nuono_plugin::PluginConfigSnapshot> {
        if expected.trim().is_empty() {
            return Err(NuonoError::ConfigValidation(
                "插件配置保存需要版本号".into(),
            ));
        }
        let values: HashMap<String, ConfigValue> = serde_json::from_value(patch).map_err(|_| {
            NuonoError::ConfigValidation("插件配置补丁必须包含受支持的字段值".into())
        })?;
        self.set_values_with_snapshot(name, values, Some(expected))
            .await
    }

    /// 移除指定字段的显式覆盖值，使后续读取回退到当前代码声明的默认值。
    pub async fn reset_fields(&self, name: &str, fields: &[String], expected: &str) -> Result<()> {
        self.reset_fields_as(None, name, fields, expected).await
    }

    pub async fn reset_fields_as(
        &self,
        actor: Option<i64>,
        name: &str,
        fields: &[String],
        expected: &str,
    ) -> Result<()> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        let db = self
            .database
            .as_ref()
            .ok_or_else(|| NuonoError::NotImplemented("恢复继承需要数据库配置存储".into()))?;
        let schema = self
            .schema_for_management(name)
            .await
            .ok_or_else(|| NuonoError::ConfigLoad(format!("配置 '{name}' 未注册")))?;
        let in_recovery = self.failed_schemas.read().await.contains_key(name);
        let (mut saved, overrides) = db.plugin_configuration_with_overrides(name).await?;
        if expected != saved.revision.to_string() {
            return Err(NuonoError::ConfigValidation(
                "插件配置版本冲突，请刷新后重试".into(),
            ));
        }
        let resources = self
            .resources
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        let mut reset_set = HashSet::with_capacity(fields.len());
        for field in fields {
            if !schema.contains_key(field) {
                return Err(NuonoError::ConfigValidation(format!(
                    "未声明的插件配置字段 {field}"
                )));
            }
            reset_set.insert(field.clone());
            if let Ok(resource) = self.resource_definition(name, field).await {
                let current_revision = match saved.values.get(field) {
                    Some(raw) => match raw
                        .as_str()
                        .and_then(|text| serde_json::from_str(text).ok())
                        .filter(|parsed| resource.check(parsed).is_ok())
                    {
                        Some(current) => current.revision,
                        None if in_recovery => 0,
                        None => {
                            let current = serde_json::from_str(raw.as_str().ok_or_else(|| {
                                NuonoError::ConfigValidation("结构配置必须使用JSON文本".into())
                            })?)?;
                            resource.check(&current)?;
                            current.revision
                        }
                    },
                    None => resource.initial()?.revision,
                };
                let next = resource
                    .validated_write(name, current_revision, resource.default.clone())?
                    .next()?;
                saved.values.insert(
                    field.clone(),
                    serde_json::Value::String(serde_json::to_string(&next)?),
                );
            } else {
                saved.values.remove(field);
                saved.service.remove(field);
            }
        }
        let declared_version = self
            .declared_versions
            .read()
            .await
            .get(name)
            .copied()
            .unwrap_or(saved.config_version);
        let obsolete_overrides = if saved.config_version == declared_version {
            prune_obsolete_fields(&schema, &mut saved.values, &mut saved.service, true);
            obsolete_override_removals(&schema, &overrides)
        } else {
            Vec::new()
        };
        let override_removals = merge_override_removals(
            obsolete_overrides,
            invalid_override_removals(&schema, &resources, &overrides, &reset_set),
        );
        if !in_recovery {
            database_values(&schema, &saved)?;
        }
        let storable_secrets = storable_secret_fields(&schema, &saved.values);
        let revision = db
            .save_plugin_configuration_and_clean_overrides_as(
                actor,
                name,
                &saved,
                &storable_secrets,
                &override_removals,
            )
            .await?;
        self.reconcile_database_after_write(name, &schema, revision)
            .await?;
        Ok(())
    }

    async fn set_values_with_snapshot(
        &self,
        name: &str,
        values: HashMap<String, ConfigValue>,
        expected: Option<&str>,
    ) -> Result<nuono_plugin::PluginConfigSnapshot> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        if self.database.is_some() {
            return self.save_database_patch(name, values, expected).await;
        }
        self.migrate_legacy(name, None).await?;
        let before = self.status(name).await.revision;
        if expected.is_some() && expected != before.as_deref() {
            return Err(NuonoError::ConfigValidation(
                "插件配置版本冲突，请刷新后重试".into(),
            ));
        }

        if !self.config_exists(name).await? {
            let schema = {
                let schemas = self.schemas.read().await;
                schemas
                    .get(name)
                    .cloned()
                    .ok_or_else(|| NuonoError::ConfigLoad(format!("配置 '{}' 未注册", name)))?
            };
            self.ensure_config_file(name, &schema).await?;
        }

        let schema = self
            .schemas
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        let mut structured = self
            .files
            .load(name, &self.config_path(name), &schema, true)
            .await?;
        if expected.is_some() && expected != self.status(name).await.revision.as_deref() {
            return Err(NuonoError::ConfigValidation(
                "插件配置已被手工编辑，请刷新后重试".into(),
            ));
        }
        for (key, value) in values {
            let entry = structured
                .get_mut(&key)
                .ok_or_else(|| NuonoError::ConfigValidation(format!("未知插件配置字段 {key}")))?;
            let field = schema.get(&key).ok_or_else(|| {
                NuonoError::ConfigValidation(format!("未声明的插件配置字段 {key}"))
            })?;
            validate_config_value(&key, &value, field).map_err(NuonoError::ConfigValidation)?;
            set_entry_data(&key, entry, value)?;
        }

        self.write_structured(name, &structured).await?;
        self.files
            .snapshot(name)
            .await
            .ok_or_else(|| NuonoError::ConfigLoad("插件配置快照不存在".into()))
    }

    fn config_path(&self, name: &str) -> PathBuf {
        self.config_dir.join(name).join("config.toml")
    }

    pub async fn status(&self, name: &str) -> PluginConfigStatus {
        let mut status = self.files.status(name, self.config_path(name)).await;
        if self.database.is_some() {
            status.source = "database";
            if !status.migration_conflict {
                status.path.clear();
            }
        }
        status
    }

    pub async fn config_handle(&self, name: &str) -> Option<PluginConfigHandle> {
        self.files.handle(name).await
    }

    pub async fn set_runtime_error(&self, name: &str, error: Option<String>) {
        self.files.runtime_error(name, error).await;
    }

    pub async fn refresh(&self, name: &str) -> Result<()> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        if self.migration_candidates.lock().await.contains_key(name) {
            return Err(NuonoError::ConfigValidation(
                "插件配置迁移冲突：请先明确选择导入 TOML 或使用数据库配置".into(),
            ));
        }
        self.migrate_legacy(name, None).await?;
        let schema = self
            .schemas
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        if self.database.is_some() {
            self.load_database(name, &schema).await?;
            return Ok(());
        }
        self.files
            .load(name, &self.config_path(name), &schema, true)
            .await?;
        Ok(())
    }

    pub async fn set_values_as(
        &self,
        actor: i64,
        name: &str,
        values: HashMap<String, ConfigValue>,
        expected: &str,
    ) -> Result<()> {
        validate_name(name)?;
        let _write = self.writes.lock().await;
        let schema = self
            .schema_for_management(name)
            .await
            .ok_or_else(|| NuonoError::PluginNotFound(name.into()))?;
        self.save_database_patch_with_schema_as(Some(actor), name, values, Some(expected), &schema)
            .await?;
        Ok(())
    }

    async fn save_database_patch_with_schema(
        &self,
        name: &str,
        patch: HashMap<String, ConfigValue>,
        expected: Option<&str>,
        schema: &ConfigSchema,
    ) -> Result<nuono_plugin::PluginConfigSnapshot> {
        self.save_database_patch_with_schema_as(None, name, patch, expected, schema)
            .await
    }

    async fn save_database_patch_with_schema_as(
        &self,
        actor: Option<i64>,
        name: &str,
        patch: HashMap<String, ConfigValue>,
        expected: Option<&str>,
        schema: &ConfigSchema,
    ) -> Result<nuono_plugin::PluginConfigSnapshot> {
        let db = self
            .database
            .as_ref()
            .ok_or_else(|| NuonoError::ConfigLoad("未连接插件配置数据库".into()))?;
        let in_recovery = self.failed_schemas.read().await.contains_key(name);
        let (mut saved, overrides) = db.plugin_configuration_with_overrides(name).await?;
        if expected.is_some_and(|value| value != saved.revision.to_string()) {
            return Err(NuonoError::ConfigValidation(
                "插件配置版本冲突，请刷新后重试".into(),
            ));
        }
        let service_fields = service_schema(None);
        for (key, mut value) in patch {
            let field = schema.get(&key).ok_or_else(|| {
                NuonoError::ConfigValidation(format!("未声明的插件配置字段 {key}"))
            })?;
            validate_config_value(&key, &value, field).map_err(NuonoError::ConfigValidation)?;
            let is_resource = if let Ok(resource) = self.resource_definition(name, &key).await {
                let raw = serde_json::to_value(&value)?;
                let submitted: nuono_app::configuration_resources::ConfigurationResource =
                    serde_json::from_str(raw.as_str().ok_or_else(|| {
                        NuonoError::ConfigValidation("结构配置必须使用JSON文本".into())
                    })?)?;
                resource.check(&submitted)?;
                let current_revision = match saved.values.get(&key) {
                    Some(raw) => match raw
                        .as_str()
                        .and_then(|text| serde_json::from_str(text).ok())
                        .filter(|parsed| resource.check(parsed).is_ok())
                    {
                        Some(current) => {
                            if submitted.revision != current.revision {
                                return Err(NuonoError::Conflict(
                                    "配置资源已变化，请刷新后重试".into(),
                                ));
                            }
                            current.revision
                        }
                        None if in_recovery => 0,
                        None => {
                            let current = serde_json::from_str(raw.as_str().ok_or_else(|| {
                                NuonoError::ConfigValidation("结构配置必须使用JSON文本".into())
                            })?)?;
                            resource.check(&current)?;
                            current.revision
                        }
                    },
                    None => {
                        let initial = resource.initial()?;
                        if submitted.revision != initial.revision {
                            return Err(NuonoError::Conflict(
                                "配置资源已变化，请刷新后重试".into(),
                            ));
                        }
                        initial.revision
                    }
                };
                let next = resource
                    .validated_write(name, current_revision, submitted.value)?
                    .next()?;
                value = serde_json::from_value(serde_json::Value::String(serde_json::to_string(
                    &next,
                )?))?;
                true
            } else {
                false
            };
            let target = if service_fields.contains_key(&key) || key == "auto_listen_enabled" {
                &mut saved.service
            } else {
                &mut saved.values
            };
            // 数据库仅保存显式差异：与代码默认值一致的非资源字段直接移除，避免把默认快照固化到库里。
            if !is_resource && matches_field_default(field, &value) {
                target.remove(&key);
            } else {
                target.insert(key, serde_json::to_value(value)?);
            }
        }
        let declared_version = self
            .declared_versions
            .read()
            .await
            .get(name)
            .copied()
            .unwrap_or(saved.config_version);
        let override_removals = if saved.config_version == declared_version {
            prune_obsolete_fields(schema, &mut saved.values, &mut saved.service, true);
            obsolete_override_removals(schema, &overrides)
        } else {
            Vec::new()
        };
        if !in_recovery {
            database_values(schema, &saved)?;
        }
        let storable_secrets = storable_secret_fields(schema, &saved.values);
        let revision = db
            .save_plugin_configuration_and_clean_overrides_as(
                actor,
                name,
                &saved,
                &storable_secrets,
                &override_removals,
            )
            .await?;
        self.reconcile_database_after_write(name, schema, revision)
            .await
    }

    async fn reconcile_database_after_write(
        &self,
        name: &str,
        schema: &ConfigSchema,
        revision: i64,
    ) -> Result<nuono_plugin::PluginConfigSnapshot> {
        let db = self
            .database
            .as_ref()
            .ok_or_else(|| NuonoError::ConfigLoad("未连接插件配置数据库".into()))?;
        let (saved, overrides) = db.plugin_configuration_with_overrides(name).await?;
        let resources = self
            .resources
            .read()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        let declared_version = self
            .declared_versions
            .read()
            .await
            .get(name)
            .copied()
            .unwrap_or(saved.config_version);
        let field_errors = collect_configuration_errors(
            schema,
            &resources,
            &saved.values,
            &saved.service,
            &overrides,
        );
        let revision_str = revision.to_string();
        if field_errors.is_empty() && saved.config_version == declared_version {
            let structured = database_values(schema, &saved)?;
            let runtime = structured
                .iter()
                .map(|(key, entry)| {
                    serde_json::to_value(entry.data_value()).map(|value| (key.clone(), value))
                })
                .collect::<std::result::Result<serde_json::Map<_, _>, _>>()?;
            self.failed_schemas.write().await.remove(name);
            self.versions
                .write()
                .await
                .insert(name.into(), saved.config_version);
            self.schemas
                .write()
                .await
                .insert(name.to_owned(), schema.clone());
            self.invalidate_site_runtime_cache();
            self.files
                .publish_database(
                    name,
                    structured,
                    runtime.clone().into(),
                    revision_str.clone(),
                )
                .await;
            return Ok(nuono_plugin::PluginConfigSnapshot {
                values: runtime.into(),
                revision: revision_str,
            });
        }
        let summary = if !field_errors.is_empty() {
            format_field_errors_summary(&field_errors)
        } else {
            "配置格式版本与当前插件声明不一致".to_owned()
        };
        if !self.schemas.read().await.contains_key(name) {
            self.failed_schemas
                .write()
                .await
                .insert(name.to_owned(), schema.clone());
        }
        self.files
            .record_validation_failure(name, summary, field_errors, Some(revision_str.clone()))
            .await;
        let runtime = best_effort_values(schema, &resources, &saved)
            .into_iter()
            .map(|(key, value)| serde_json::to_value(value).map(|value| (key, value)))
            .collect::<std::result::Result<serde_json::Map<_, _>, _>>()?;
        Ok(nuono_plugin::PluginConfigSnapshot {
            values: runtime.into(),
            revision: revision_str,
        })
    }
}

/// 过滤出当前值合法（空缺或字符串）的密钥字段，避免多字段冲突分步修复时被另一个损坏的密钥阻塞。
fn storable_secret_fields(
    schema: &ConfigSchema,
    values: &serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    secret_fields(schema)
        .into_iter()
        .filter(|key| values.get(key).is_none_or(serde_json::Value::is_string))
        .collect()
}

mod import;
mod migration;
mod schema_projection;

pub(crate) use schema_projection::set_entry_data;
use schema_projection::{
    best_effort_values, collect_configuration_errors, database_values, format_field_errors_summary,
    invalid_override_removals, matches_field_default, merge_override_removals,
    obsolete_override_removals, prune_obsolete_fields, schema_to_defaults, service_schema,
    toml_contains_datetime,
};
pub use schema_projection::{
    is_service_field, plugin_fields_to_schema, secret_fields, validate_config_value,
};

#[cfg(test)]
#[path = "tests.rs"]
mod test_suite;
