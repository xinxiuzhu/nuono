//! 插件测试宿主：同时提供轻量内存模式（`TestHost::new`）与真实 SQLite 内存库模式（`TestHost::with_sqlite`）。
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use nuono_plugin::config_validation::{
    config_defaults, validate_config_field_value, validate_config_fields,
};
use nuono_plugin::db::{
    Database, PluginDataStore, PluginDatabaseBackend, PluginMigration, PluginMigrationForBackend,
    PluginSqlValue, PluginStateCollection, PluginStateScope, PluginStateValue,
};
use nuono_plugin::permission::{PermissionManager, PermissionSettings, PermissionStore};
use nuono_plugin::{
    NuonoError, NuonoResult, Plugin, PluginContext, PluginHttpClient, PluginSecretField,
    PluginSecretStore, TriggerRegistry, plugin_secret_canonical_key,
};
use serde_json::Value;

use crate::MountedTestPlugin;

enum HostBackend {
    Memory(MemoryState, crate::subscriptions::MemorySubscriptions),
    Sqlite(Box<nuono_storage::Database>),
}

impl std::fmt::Debug for HostBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory(_, _) => f.write_str("Memory"),
            Self::Sqlite(_) => f.write_str("Sqlite"),
        }
    }
}

/// 插件本地测试宿主，隔离保存状态、服务注册表、临时数据目录及可选的 SQLite 内存数据库。
///
/// - [`TestHost::new`] 仅提供纯内存共享状态，微秒级启动，适合不涉及 SQL、迁移、事务与密钥的纯逻辑测试；
/// - [`TestHost::with_sqlite`] 启动真实 SQLite 内存数据库并自动完成框架表迁移，完整支持
///   `migrations`、SeaORM / 原生 SQL、事务、`state`、`secrets` 与 `subscriptions`；
/// - [`TestHost::mount`] 完整执行 `describe()` -> 配置默认值合并与校验 -> 迁移 -> `mount(ctx)` ->
///   `on_enable()` -> 构建指令与触发器路由表，返回可直接派发事件的 [`MountedTestPlugin`]。
///
/// `data_dir` 是自动回收的临时目录，测试中须让本对象比挂载结果或上下文活得更久。
/// HTTP 句柄是 SDK 的真实客户端，不会拦截插件主动发起的外部请求。
pub struct TestHost {
    backend: HostBackend,
    services: nuono_plugin::PluginServiceRegistry,
    llm: Option<Arc<dyn nuono_plugin::llm::PluginLlmPort>>,
    directory: tempfile::TempDir,
}

impl std::fmt::Debug for TestHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestHost")
            .field("backend", &self.backend)
            .field("services", &self.services)
            .field("has_llm", &self.llm.is_some())
            .field("directory", &self.directory)
            .finish()
    }
}

impl TestHost {
    /// 创建纯内存模式的轻量测试宿主，不连接数据库或启动外部服务。
    ///
    /// # Errors
    /// 临时目录无法创建时返回错误。
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            backend: HostBackend::Memory(
                MemoryState::default(),
                crate::subscriptions::MemorySubscriptions::default(),
            ),
            services: nuono_plugin::PluginServiceRegistry::new(),
            llm: None,
            directory: tempfile::tempdir()?,
        })
    }

    /// 创建由真实 SQLite 内存库驱动的测试宿主，自动执行全部框架基础表迁移。
    ///
    /// 适用于需要验证 `migrations`、原生 SQL / SeaORM 实体、事务、`secrets` 与 `subscriptions`
    /// 的完整插件单测，不依赖外部数据库进程。
    ///
    /// # Errors
    /// SQLite 内存库初始化、框架迁移或临时目录创建失败时返回错误。
    pub async fn with_sqlite() -> NuonoResult<Self> {
        let cfg = nuono_storage::config::DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
        };
        let db = nuono_storage::Database::from_config(&cfg).await?;
        let directory = tempfile::tempdir()
            .map_err(|err| NuonoError::Internal(format!("创建测试临时目录失败: {err}")))?;
        Ok(Self {
            backend: HostBackend::Sqlite(Box::new(db)),
            services: nuono_plugin::PluginServiceRegistry::new(),
            llm: None,
            directory,
        })
    }

    /// 挂载测试用无状态大模型补全端口，供离线单测验证依赖 `ctx.llm()` 的插件逻辑。
    #[must_use]
    pub fn with_llm(mut self, port: impl nuono_plugin::llm::PluginLlmPort + 'static) -> Self {
        self.llm = Some(Arc::new(port));
        self
    }

    /// 返回当前测试宿主共享的插件服务注册表。
    #[must_use]
    pub fn services(&self) -> &nuono_plugin::PluginServiceRegistry {
        &self.services
    }

    /// 预置指定插件的声明式密钥（仅 SQLite 模式支持），便于在 [`Self::mount`] 前准备好启动期依赖的密钥。
    ///
    /// # Errors
    /// 内存模式宿主、非法插件名/密钥名或数据库写入失败时返回错误。
    pub async fn set_secret(
        &self,
        plugin_id: &str,
        field_key: &str,
        value: &str,
    ) -> NuonoResult<()> {
        let canonical = plugin_secret_canonical_key(plugin_id, field_key)?;
        match &self.backend {
            HostBackend::Memory(_, _) => Err(unsupported()),
            HostBackend::Sqlite(db) => {
                db.sync_plugin(plugin_id, "0.0.0-test", &Value::Object(Default::default()))
                    .await?;
                db.set_secret(&canonical, value).await
            }
        }
    }

    /// 创建一个激活中的插件上下文，配置覆盖通过参数提供。
    ///
    /// 此方法不执行 `describe()` 校验或数据库迁移；如需完整宿主挂载流程，请使用 [`Self::mount`]。
    /// 在 SQLite 模式下直接通过此方法获取上下文并写入状态/密钥前，需确保插件已先经 [`Self::mount`] 登记。
    /// 如启动受管任务，测试结束前须调用 `context.tasks().shutdown().await`。
    ///
    /// # Errors
    /// 插件名不符合共享状态命名约定时返回错误。
    pub fn context(&self, plugin_name: &str, config: Value) -> NuonoResult<PluginContext> {
        PluginStateCollection::new(plugin_name, "test", PluginStateScope::global())?;
        self.build_context(plugin_name, config, Vec::new())
    }

    /// 按真实宿主流程完整挂载一个两段式插件，返回可直接路由分发事件的 [`MountedTestPlugin`]。
    ///
    /// 执行顺序与真实宿主保持一致：
    /// 1. 调用 `plugin.describe()` 获取静态元数据；
    /// 2. 校验 `config_fields` 与 `secret_fields`，将传入 `config` 与默认值合并并校验每个声明字段；
    /// 3. 在 SQLite 模式下同步插件登记记录并执行 `migrations` / 存储清单迁移（内存模式若声明迁移会明确报错）；
    /// 4. 构造带完整密钥白名单与配置的 [`PluginContext`]，调用 `plugin.mount(ctx).await`；
    /// 5. 若挂载了生命周期回调，调用 `on_enable().await`；
    /// 6. 将全部指令与触发器注册到 [`TriggerRegistry`] 并绑定默认 [`nuono_plugin::ServicePolicy`]。
    ///
    /// # Errors
    /// 插件 ID 非法、配置或密钥声明校验失败、迁移失败、`mount` 或 `on_enable` 返回错误时失败。
    pub async fn mount(
        &self,
        plugin: &impl Plugin,
        config: Value,
    ) -> NuonoResult<MountedTestPlugin> {
        let descriptor = plugin.describe();
        PluginStateCollection::new(&descriptor.id, "test", PluginStateScope::global())?;

        let merged_config = resolve_and_validate_config(&descriptor.config_fields, config)?;
        validate_secret_fields(&descriptor.id, &descriptor.secret_fields)?;

        let has_storage =
            !descriptor.migrations.is_empty() || descriptor.storage_declaration.is_some();
        match &self.backend {
            HostBackend::Memory(_, _) => {
                if has_storage {
                    return Err(NuonoError::DatabaseQuery(
                        "内存模式 TestHost::new() 不支持数据库迁移；请改用 TestHost::with_sqlite().await"
                            .into(),
                    ));
                }
            }
            HostBackend::Sqlite(db) => {
                db.sync_plugin(&descriptor.id, &descriptor.version, &merged_config)
                    .await?;
                if has_storage {
                    let declaration = descriptor.effective_storage_declaration()?;
                    db.register_plugin_storage(&descriptor.id, &descriptor.version, &declaration)
                        .await?;
                }
            }
        }

        let ctx = self.build_context(
            &descriptor.id,
            merged_config,
            descriptor.secret_fields.clone(),
        )?;
        let mut mounted = plugin.mount(ctx.clone()).await?;
        let diagnostics = mounted.diagnostics(&descriptor);
        mounted.validate(&descriptor)?;
        if let Some(lifecycle) = mounted.lifecycle.as_mut() {
            lifecycle.on_enable().await?;
        }

        let registry = TriggerRegistry::new();
        registry.set_registration_scope(Some(&descriptor.id));
        for command in mounted.commands.iter().cloned() {
            registry.register_command(command);
        }
        for trigger in mounted.triggers.iter().cloned() {
            registry.register(trigger);
        }
        registry.set_registration_scope(None);

        let policy = descriptor.effective_service_policy();
        Ok(MountedTestPlugin::new(
            descriptor,
            mounted,
            ctx,
            policy,
            registry,
            diagnostics,
        ))
    }

    /// 优雅关闭测试宿主底层资源（SQLite 模式下会关闭数据库连接池与后台写入器）。
    ///
    /// # Errors
    /// 数据库连接关闭失败时返回错误。
    pub async fn shutdown(self) -> NuonoResult<()> {
        match self.backend {
            HostBackend::Memory(_, _) => Ok(()),
            HostBackend::Sqlite(db) => db.shutdown().await,
        }
    }

    fn build_context(
        &self,
        plugin_name: &str,
        config: Value,
        secret_fields: Vec<PluginSecretField>,
    ) -> NuonoResult<PluginContext> {
        let (db, secrets, subscriptions) = match &self.backend {
            HostBackend::Memory(store, subs) => (
                Database::for_plugin(store.clone(), plugin_name),
                PluginSecretStore::new(store.clone(), plugin_name, secret_fields),
                crate::subscriptions::for_memory(subs.clone(), plugin_name),
            ),
            HostBackend::Sqlite(db) => (
                Database::for_plugin(db.as_ref().clone(), plugin_name),
                PluginSecretStore::new(db.as_ref().clone(), plugin_name, secret_fields),
                crate::subscriptions::for_sqlite(db.as_ref().clone(), plugin_name),
            ),
        };
        let http = PluginHttpClient::new();
        let data_dir = self.directory.path().join(plugin_name);
        let tasks = Arc::new(nuono_plugin::PluginTaskScope::new(plugin_name));
        let llm = self
            .llm
            .clone()
            .map(|port| nuono_plugin::llm::PluginLlm::from_port(port, tasks.clone()))
            .unwrap_or_default();
        Ok(PluginContext::from_parts(
            nuono_plugin::plugin::PluginContextParts {
                db,
                event_bus: Arc::new(nuono_plugin::core::event_bus::EventBus::new()),
                permission_manager: Arc::new(PermissionManager::new(UnavailablePermissions)),
                config: config.clone(),
                config_handle: nuono_plugin::PluginConfigHandle::new(config),
                config_updates: Default::default(),
                secrets,
                assets: nuono_plugin::PluginAssets::new(data_dir.join("assets"), http.clone()),
                data_dir,
                bot: None,
                http,
                embeddings: Default::default(),
                llm,
                subscriptions,
                account_conversations: nuono_plugin::agent::account::AccountConversations::new(
                    UnavailableConversations,
                ),
                locales: Default::default(),
                cooldown_tracker: Arc::new(nuono_plugin::core::CooldownTracker::new()),
                command_stats: Arc::new(nuono_plugin::core::CommandStatsManager::new()),
                framework_control: nuono_plugin::core::framework_control::FrameworkControl::new(),
                tasks,
                media_links: Default::default(),
                services: self.services.clone(),
            },
        ))
    }
}

fn resolve_and_validate_config(
    fields: &[nuono_plugin::PluginConfigField],
    override_config: Value,
) -> NuonoResult<Value> {
    let overrides = override_config
        .as_object()
        .ok_or_else(|| NuonoError::ConfigValidation("插件配置必须是 JSON 对象".into()))?;
    if fields.is_empty() {
        return Ok(override_config);
    }
    validate_config_fields(fields).map_err(NuonoError::ConfigValidation)?;
    let mut merged = config_defaults(fields);
    if let Some(target) = merged.as_object_mut() {
        for (key, value) in overrides {
            target.insert(key.clone(), value.clone());
        }
    }
    for field in fields {
        let value = merged.get(&field.key).unwrap_or(&field.default);
        validate_config_field_value(&field.key, value, field)
            .map_err(NuonoError::ConfigValidation)?;
    }
    Ok(merged)
}

fn validate_secret_fields(plugin_id: &str, fields: &[PluginSecretField]) -> NuonoResult<()> {
    let mut seen = BTreeSet::new();
    for field in fields {
        plugin_secret_canonical_key(plugin_id, &field.key)?;
        if !seen.insert(field.key.as_str()) {
            return Err(NuonoError::Validation(format!(
                "插件声明了重复的 secret 字段: {}",
                field.key
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StateAddress {
    plugin: String,
    collection: String,
    scope: String,
    key: String,
}

impl StateAddress {
    fn new(collection: &PluginStateCollection, key: &str) -> Self {
        Self {
            plugin: collection.plugin_id().into(),
            collection: collection.name().into(),
            scope: collection.scope_key().into(),
            key: key.into(),
        }
    }

    fn belongs_to(&self, collection: &PluginStateCollection) -> bool {
        self.plugin == collection.plugin_id()
            && self.collection == collection.name()
            && self.scope == collection.scope_key()
    }
}

#[derive(Clone, Debug, Default)]
struct MemoryState(Arc<Mutex<BTreeMap<StateAddress, PluginStateValue>>>);

fn unsupported() -> NuonoError {
    NuonoError::DatabaseQuery(
        "内存模式 TestHost::new() 仅支持共享状态；SQL、事务、迁移与密钥请改用 TestHost::with_sqlite().await"
            .into(),
    )
}

fn validate_key(key: &str) -> NuonoResult<()> {
    if key.is_empty() || key.len() > 200 || key.trim() != key || key.chars().any(char::is_control) {
        return Err(NuonoError::InvalidInput("插件状态键名不合法".into()));
    }
    Ok(())
}

#[async_trait::async_trait]
impl PluginDataStore for MemoryState {
    // 并不真正模拟任何 SQL 数据库后端；返回此值仅为了满足底层 PluginDataStore 接口要求。
    fn backend(&self) -> PluginDatabaseBackend {
        PluginDatabaseBackend::Sqlite
    }

    async fn state_get(
        &self,
        collection: &PluginStateCollection,
        key: &str,
    ) -> NuonoResult<Option<PluginStateValue>> {
        validate_key(key)?;
        Ok(self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&StateAddress::new(collection, key))
            .cloned())
    }

    async fn state_set(
        &self,
        collection: &PluginStateCollection,
        key: &str,
        value_version: i32,
        value_json: String,
    ) -> NuonoResult<()> {
        validate_key(key)?;
        if value_version <= 0 || value_json.len() > 64 * 1024 {
            return Err(NuonoError::InvalidInput(
                "插件状态版本必须为正整数且单条 JSON 不超过 64 KiB".into(),
            ));
        }
        let value = serde_json::from_str(&value_json)?;
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(
            StateAddress::new(collection, key),
            PluginStateValue {
                value_version,
                value,
            },
        );
        Ok(())
    }

    async fn state_delete(
        &self,
        collection: &PluginStateCollection,
        key: &str,
    ) -> NuonoResult<bool> {
        validate_key(key)?;
        Ok(self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&StateAddress::new(collection, key))
            .is_some())
    }

    async fn state_list(
        &self,
        collection: &PluginStateCollection,
        after: Option<&str>,
        limit: u32,
    ) -> NuonoResult<Vec<(String, PluginStateValue)>> {
        if let Some(key) = after {
            validate_key(key)?;
        }
        if !(1..=100).contains(&limit) {
            return Err(NuonoError::InvalidInput(
                "插件状态每页条数须为 1..=100".into(),
            ));
        }
        Ok(self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(address, _)| {
                address.belongs_to(collection) && after.is_none_or(|key| address.key.as_str() > key)
            })
            .take(limit as usize)
            .map(|(address, value)| (address.key.clone(), value.clone()))
            .collect())
    }

    async fn get_secret(&self, _key: &str) -> NuonoResult<Option<String>> {
        Err(unsupported())
    }
    async fn set_secret(&self, _key: &str, _value: &str) -> NuonoResult<()> {
        Err(unsupported())
    }
    async fn delete_secret(&self, _key: &str) -> NuonoResult<()> {
        Err(unsupported())
    }
    async fn migrate(&self, _namespace: &str, _migrations: &[PluginMigration]) -> NuonoResult<()> {
        Err(unsupported())
    }
    async fn migrate_backends(
        &self,
        _namespace: &str,
        _migrations: &[PluginMigrationForBackend],
    ) -> NuonoResult<()> {
        Err(unsupported())
    }
    async fn execute(&self, _sql: &str, _values: Vec<PluginSqlValue>) -> NuonoResult<u64> {
        Err(unsupported())
    }
    async fn query_json(
        &self,
        _sql: &str,
        _values: Vec<PluginSqlValue>,
    ) -> NuonoResult<Vec<Value>> {
        Err(unsupported())
    }
}

struct UnavailablePermissions;
#[async_trait::async_trait]
impl PermissionStore for UnavailablePermissions {
    async fn permission_settings(&self) -> Result<PermissionSettings, String> {
        Err("测试宿主不模拟宿主全局权限表，请在 dispatch 时显式传入 ActorPermission".into())
    }
}

struct UnavailableConversations;
#[async_trait::async_trait]
impl nuono_plugin::agent::account::AccountConversationPort for UnavailableConversations {
    async fn recent(
        &self,
        _account_id: i64,
    ) -> NuonoResult<Vec<nuono_plugin::agent::account::AccountMessage>> {
        Err(NuonoError::Validation("测试宿主不提供 AI 对话存储".into()))
    }

    async fn reply(
        &self,
        _account_id: i64,
        _text: &str,
        _system_prompt: &str,
    ) -> NuonoResult<String> {
        Err(NuonoError::Validation("测试宿主不提供 AI 对话存储".into()))
    }
}
