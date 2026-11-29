//! 两段式插件生命周期契约：静态描述 ([`PluginDescriptor`]) + 运行期挂载 ([`Plugin::mount`])。
//!
//! 将“静态元数据声明”与“持有 [`PluginContext`] 的运行期实例”彻底分离，
//! 从类型系统层面消灭 `OnceLock<Database>` 与未初始化状态检查。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::NuonoResult;

use crate::PluginMigrationForBackend;
use crate::agent::AgentTool;
use crate::config::ConfigSchema;
use crate::core::command::{Command, PermissionLevel};
use crate::core::config_schema::PluginConfigField;
use crate::core::plugin_service::{PluginArea, ServicePolicy};
use crate::core::trigger::Trigger;
use crate::extract::CommandGroup;
use crate::host_ext::auth::CapabilityProvider;
use crate::host_ext::core_seams::ServiceEntitlement;
use crate::host_ext::storage_manifest::PluginStorageDeclaration;
use crate::host_ext::{AccountMergeParticipant, DatabaseTablePolicy, PluginExtensions, PluginRole};
use crate::plugin::{
    Event, PluginAgentSkill, PluginContext, PluginEventFilter, PluginMessageListener,
    PluginResponse, PluginSecretField, PluginWebPage, PluginWebRoute,
};
use crate::status::{PluginStatusMetric, PluginStatusRequest};
use crate::web::{ErasedWebRouter, PluginWebRouter};

/// 宿主与部署级扩展声明构造器（面向框架内核或商业部署扩展，普通业务插件无需使用）。
pub struct HostExtensionDescriptor {
    pub(crate) plugin_role: PluginRole,
    pub(crate) config_resources:
        Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>,
    pub(crate) config_version: i64,
    pub(crate) config_migration: Option<Arc<dyn nuono_app::config_schema::ConfigurationMigration>>,
    pub(crate) storage_declaration: Option<PluginStorageDeclaration>,
    pub(crate) database_management: Vec<DatabaseTablePolicy>,
    pub(crate) protects_services: bool,
    pub(crate) capabilities: Option<Arc<dyn CapabilityProvider>>,
    pub(crate) account_merge: Option<Arc<dyn AccountMergeParticipant>>,
}

impl std::fmt::Debug for HostExtensionDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostExtensionDescriptor")
            .field("plugin_role", &self.plugin_role)
            .field("config_version", &self.config_version)
            .field("protects_services", &self.protects_services)
            .finish_non_exhaustive()
    }
}

impl Default for HostExtensionDescriptor {
    fn default() -> Self {
        Self {
            plugin_role: PluginRole::Feature,
            config_resources: Vec::new(),
            config_version: 1,
            config_migration: None,
            storage_declaration: None,
            database_management: Vec::new(),
            protects_services: false,
            capabilities: None,
            account_merge: None,
        }
    }
}

impl HostExtensionDescriptor {
    pub fn plugin_role(mut self, role: PluginRole) -> Self {
        self.plugin_role = role;
        self
    }

    pub fn config_resources(
        mut self,
        resources: Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>,
    ) -> Self {
        self.config_resources = resources;
        self
    }

    pub fn config_version(mut self, version: i64) -> Self {
        self.config_version = version;
        self
    }

    pub fn config_migration(
        mut self,
        migration: Arc<dyn nuono_app::config_schema::ConfigurationMigration>,
    ) -> Self {
        self.config_migration = Some(migration);
        self
    }

    pub fn storage_declaration(mut self, declaration: PluginStorageDeclaration) -> Self {
        self.storage_declaration = Some(declaration);
        self
    }

    pub fn database_management(mut self, policies: Vec<DatabaseTablePolicy>) -> Self {
        self.database_management = policies;
        self
    }

    /// 静态声明本插件提供部署级服务权益策略（确保加载失败或尚未完成挂载时严格 fail-closed）。
    pub fn protects_services(mut self, required: bool) -> Self {
        self.protects_services = required;
        self
    }

    pub fn capabilities(mut self, provider: Arc<dyn CapabilityProvider>) -> Self {
        self.capabilities = Some(provider);
        self
    }

    pub fn account_merge(mut self, participant: Arc<dyn AccountMergeParticipant>) -> Self {
        self.account_merge = Some(participant);
        self
    }
}

/// 阶段 1：纯同步、无副作用的插件静态声明。
///
/// 宿主在执行数据库迁移、构造 [`PluginContext`] 和校验部署策略前读取此描述符。
#[non_exhaustive]
pub struct PluginDescriptor {
    pub id: String,
    pub display_name: Option<String>,
    pub version: String,
    pub description: String,
    pub plugin_role: PluginRole,
    pub required_dependencies: Vec<&'static str>,
    pub optional_dependencies: Vec<&'static str>,
    pub config_fields: Vec<PluginConfigField>,
    pub config_resources: Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>,
    pub config_version: i64,
    pub config_migration: Option<Arc<dyn nuono_app::config_schema::ConfigurationMigration>>,
    pub secret_fields: Vec<PluginSecretField>,
    pub migrations: Vec<PluginMigrationForBackend>,
    pub storage_declaration: Option<PluginStorageDeclaration>,
    pub database_tables: Vec<String>,
    pub database_management: Vec<DatabaseTablePolicy>,
    pub service_policy: Option<ServicePolicy>,
    pub event_filter: PluginEventFilter,
    pub message_listener: Option<PluginMessageListener>,
    pub web_pages: Vec<PluginWebPage>,
    pub web_routes: Vec<PluginWebRoute>,
    pub protects_services: bool,
    pub capabilities: Option<Arc<dyn CapabilityProvider>>,
    pub account_merge: Option<Arc<dyn AccountMergeParticipant>>,
}

impl std::fmt::Debug for PluginDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginDescriptor")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("version", &self.version)
            .field("description", &self.description)
            .field("config_version", &self.config_version)
            .field("protects_services", &self.protects_services)
            .finish_non_exhaustive()
    }
}

impl PluginDescriptor {
    /// 构造必填标识、版本和描述的基础描述符。
    pub fn new(
        id: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: None,
            version: version.into(),
            description: description.into(),
            plugin_role: PluginRole::Feature,
            required_dependencies: Vec::new(),
            optional_dependencies: Vec::new(),
            config_fields: Vec::new(),
            config_resources: Vec::new(),
            config_version: 1,
            config_migration: None,
            secret_fields: Vec::new(),
            migrations: Vec::new(),
            storage_declaration: None,
            database_tables: Vec::new(),
            database_management: Vec::new(),
            service_policy: None,
            event_filter: PluginEventFilter::ALL,
            message_listener: None,
            web_pages: Vec::new(),
            web_routes: Vec::new(),
            protects_services: false,
            capabilities: None,
            account_merge: None,
        }
    }

    fn policy_mut(&mut self) -> &mut ServicePolicy {
        let id = self.id.clone();
        self.service_policy
            .get_or_insert_with(|| ServicePolicy::new(id))
    }

    pub fn display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    /// 快捷设置插件命令入口前缀，无需手动构造 [`ServicePolicy`]。
    pub fn prefix(mut self, prefixes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.policy_mut().prefix = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// 快捷设置插件允许响应的会话区域。
    pub fn area(mut self, area: PluginArea) -> Self {
        self.policy_mut().area = area;
        self
    }

    /// 快捷设置调用本插件所需的最低聊天权限等级。
    pub fn min_permission(mut self, level: PermissionLevel) -> Self {
        self.policy_mut().min_permission = level;
        self
    }

    /// 快捷设置自动消息监听默认开关。
    pub fn auto_listen(mut self, enabled: bool) -> Self {
        self.policy_mut().auto_listen_enabled = Some(enabled);
        self
    }

    /// 显式提供完整的插件级服务路由策略。
    pub fn service_policy(mut self, policy: ServicePolicy) -> Self {
        self.service_policy = Some(policy);
        self
    }

    /// 从 [`ConfigSchema`] 派生类型声明业务配置字段，等价于 `config_fields(T::get_schema())`。
    pub fn config<T: ConfigSchema>(mut self) -> Self {
        self.config_fields = T::get_schema();
        self
    }

    pub fn config_fields(mut self, fields: Vec<PluginConfigField>) -> Self {
        self.config_fields = fields;
        self
    }

    pub fn required_dependencies(
        mut self,
        dependencies: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.required_dependencies = dependencies.into_iter().collect();
        self
    }

    pub fn optional_dependencies(
        mut self,
        dependencies: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.optional_dependencies = dependencies.into_iter().collect();
        self
    }

    pub fn secret_fields(mut self, fields: Vec<PluginSecretField>) -> Self {
        self.secret_fields = fields;
        self
    }

    pub fn migrations(mut self, migrations: Vec<PluginMigrationForBackend>) -> Self {
        self.migrations = migrations;
        self
    }

    pub fn database_tables(mut self, tables: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.database_tables = tables.into_iter().map(Into::into).collect();
        self
    }

    pub fn event_filter(mut self, filter: PluginEventFilter) -> Self {
        self.event_filter = filter;
        self
    }

    pub fn message_listener(mut self, listener: PluginMessageListener) -> Self {
        self.message_listener = Some(listener);
        self
    }

    pub fn web_pages(mut self, pages: Vec<PluginWebPage>) -> Self {
        self.web_pages = pages;
        self
    }

    pub fn web_routes(mut self, routes: Vec<PluginWebRoute>) -> Self {
        self.web_routes = routes;
        self
    }

    /// 配置宿主与部署级扩展声明（角色、存储清单、表管理策略、权限能力、账号合并等）。
    pub fn host_extensions(
        mut self,
        configure: impl FnOnce(HostExtensionDescriptor) -> HostExtensionDescriptor,
    ) -> Self {
        let current = HostExtensionDescriptor {
            plugin_role: self.plugin_role,
            config_resources: std::mem::take(&mut self.config_resources),
            config_version: self.config_version,
            config_migration: self.config_migration.take(),
            storage_declaration: self.storage_declaration.take(),
            database_management: std::mem::take(&mut self.database_management),
            protects_services: self.protects_services,
            capabilities: self.capabilities.take(),
            account_merge: self.account_merge.take(),
        };
        let next = configure(current);
        self.plugin_role = next.plugin_role;
        self.config_resources = next.config_resources;
        self.config_version = next.config_version;
        self.config_migration = next.config_migration;
        self.storage_declaration = next.storage_declaration;
        self.database_management = next.database_management;
        self.protects_services = next.protects_services;
        self.capabilities = next.capabilities;
        self.account_merge = next.account_merge;
        self
    }

    /// 返回面向界面展示的名称；未显式设置时回退为稳定 `id`。
    pub fn effective_display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.id)
    }

    /// 返回当前插件的服务策略，未显式配置时按插件 `id` 构造默认策略。
    pub fn effective_service_policy(&self) -> ServicePolicy {
        self.service_policy
            .clone()
            .unwrap_or_else(|| ServicePolicy::new(&self.id))
    }

    /// 返回当前插件的持久化存储清单声明；未显式声明时从 `migrations` 派生。
    pub fn effective_storage_declaration(&self) -> nuono_error::Result<PluginStorageDeclaration> {
        if let Some(declaration) = &self.storage_declaration {
            return Ok(declaration.clone());
        }
        PluginStorageDeclaration::from_migrations(&self.id, self.migrations.clone())
    }

    /// 合并静态描述符与已挂载实例上的宿主扩展点声明。
    pub fn effective_extensions(&self, mounted: Option<&MountedPlugin>) -> PluginExtensions {
        let mut ext = PluginExtensions::new().with_service_policy_required(self.protects_services);
        if let Some(capabilities) = &self.capabilities {
            ext = ext.with_capabilities(capabilities.clone());
        }
        if let Some(mounted) = mounted {
            if let Some(entitlement) = &mounted.service_entitlement {
                ext = ext.with_service_entitlement(entitlement.clone());
            }
            if let Some(capabilities) = &mounted.capabilities {
                ext = ext.with_capabilities(capabilities.clone());
            }
        }
        ext
    }
}

/// 挂载后插件的可选生命周期与事件回调契约。
#[async_trait]
pub trait MountedLifecycle: Send + Sync {
    async fn on_enable(&mut self) -> NuonoResult<()> {
        Ok(())
    }

    async fn on_disable(&mut self) -> NuonoResult<()> {
        Ok(())
    }

    async fn on_unload(&mut self) -> NuonoResult<()> {
        Ok(())
    }

    async fn on_config_changed(&mut self, _config: &Value) -> NuonoResult<()> {
        Ok(())
    }

    async fn on_event(&self, _event: &Event) -> NuonoResult<PluginResponse> {
        Ok(PluginResponse::Continue)
    }

    async fn on_interaction(
        &self,
        _event: &Event<'_>,
        _interaction: &crate::api::interaction::PluginInteraction,
    ) -> NuonoResult<PluginResponse> {
        Ok(PluginResponse::Continue)
    }

    async fn on_message_listen(&self, _event: &Event) -> NuonoResult<PluginResponse> {
        Ok(PluginResponse::Continue)
    }

    async fn on_message(
        &self,
        _event: &Event,
        _session_id: &str,
        _callback_id: &str,
    ) -> NuonoResult<PluginResponse> {
        Ok(PluginResponse::Continue)
    }

    async fn status_metrics(
        &self,
        _request: &PluginStatusRequest,
    ) -> NuonoResult<Vec<PluginStatusMetric>> {
        Ok(Vec::new())
    }
}

/// 阶段 2 产物：由 [`Plugin::mount`] 基于已就绪的 [`PluginContext`] 构造的运行期插件。
#[non_exhaustive]
pub struct MountedPlugin {
    pub commands: Vec<Command>,
    pub triggers: Vec<Trigger>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub agent_skills: Vec<PluginAgentSkill>,
    pub web_router: Option<ErasedWebRouter>,
    pub service_entitlement: Option<Arc<dyn ServiceEntitlement>>,
    pub capabilities: Option<Arc<dyn CapabilityProvider>>,
    pub lifecycle: Option<Box<dyn MountedLifecycle>>,
}

impl std::fmt::Debug for MountedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountedPlugin")
            .field("command_count", &self.commands.len())
            .field("trigger_count", &self.triggers.len())
            .field("tool_count", &self.tools.len())
            .field("skill_count", &self.agent_skills.len())
            .field("has_web_router", &self.web_router.is_some())
            .field("has_lifecycle", &self.lifecycle.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for MountedPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl MountedPlugin {
    /// 创建空的运行期挂载对象。
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            triggers: Vec::new(),
            tools: Vec::new(),
            agent_skills: Vec::new(),
            web_router: None,
            service_entitlement: None,
            capabilities: None,
            lifecycle: None,
        }
    }

    /// 挂载一个指令与触发器分组，可多次调用以累加不同功能模块。
    pub fn with_group<S: Clone + Send + Sync + 'static>(mut self, group: CommandGroup<S>) -> Self {
        let (commands, triggers) = group.build_parts();
        self.commands.extend(commands);
        self.triggers.extend(triggers);
        self
    }

    pub fn with_commands(mut self, commands: impl IntoIterator<Item = Command>) -> Self {
        self.commands.extend(commands);
        self
    }

    pub fn with_triggers(mut self, triggers: impl IntoIterator<Item = Trigger>) -> Self {
        self.triggers.extend(triggers);
        self
    }

    /// 挂载单个 Agent 工具（支持 [`crate::agent::TypedTool`] 或自定义 [`AgentTool`] 实现）。
    pub fn with_tool(mut self, tool: impl AgentTool + 'static) -> Self {
        self.tools.push(Arc::new(tool));
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn AgentTool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    pub fn with_agent_skills(mut self, skills: impl IntoIterator<Item = PluginAgentSkill>) -> Self {
        self.agent_skills.extend(skills);
        self
    }

    /// 挂载强类型插件 Web 路由器（自动擦除状态类型，无需手动调用 `.into_erased()`）。
    pub fn with_web<S>(mut self, router: PluginWebRouter<S>) -> Self
    where
        S: Clone + Send + Sync + 'static,
    {
        self.web_router = Some(router.into_erased());
        self
    }

    pub fn with_web_router(mut self, router: ErasedWebRouter) -> Self {
        self.web_router = Some(router);
        self
    }

    pub fn with_service_entitlement(mut self, entitlement: Arc<dyn ServiceEntitlement>) -> Self {
        self.service_entitlement = Some(entitlement);
        self
    }

    pub fn with_capabilities(mut self, capabilities: Arc<dyn CapabilityProvider>) -> Self {
        self.capabilities = Some(capabilities);
        self
    }

    pub fn with_lifecycle(mut self, lifecycle: impl MountedLifecycle + 'static) -> Self {
        self.lifecycle = Some(Box::new(lifecycle));
        self
    }
}

/// Nuono 唯一插件契约（两段式生命周期）。
///
/// 1. [`Self::describe`] 纯同步声明插件静态元数据、配置表单、密钥与迁移脚本，宿主据此执行迁移并装配 [`PluginContext`]；
/// 2. [`Self::mount`] 接收已就绪的完整 [`PluginContext`]，直接构造强类型状态、指令组、Agent 工具、Web 路由和生命周期回调，
///    无需 `OnceLock` 或未初始化状态检查。
#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    /// 阶段 1：纯同步声明插件静态元数据与声明式约束。
    fn describe(&self) -> PluginDescriptor;

    /// 阶段 2：数据库迁移与宿主上下文就绪后挂载运行期能力。
    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin>;
}
