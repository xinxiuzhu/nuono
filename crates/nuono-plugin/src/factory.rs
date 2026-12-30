//! 两段式插件生命周期契约：静态描述 ([`PluginDescriptor`]) + 运行期挂载 ([`Plugin::mount`])。
//!
//! 将“静态元数据声明”与“持有 [`PluginContext`] 的运行期实例”彻底分离，
//! 从类型系统层面消灭 `OnceLock<Database>` 与未初始化状态检查。

use std::collections::HashMap;
use std::fmt;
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
use crate::help::{AutoHelpConfig, PluginHelp, build_auto_help_command};
use crate::plugin::{
    Event, PluginAgentSkill, PluginContext, PluginEventFilter, PluginMessageListener,
    PluginResponse, PluginSecretField, PluginWebPage, PluginWebRoute,
};
use crate::status::{PluginStatusMetric, PluginStatusRequest};
use crate::subscriptions::SubscriptionTopicSpec;
use crate::web::{ErasedWebRouter, PluginWebRouter};
use nuono_app::auth::CapabilityProvider;
use nuono_app::entitlement::ServiceEntitlement;
use nuono_app::plugin_extensions::PluginExtensions;
use nuono_app::plugin_manifest::PluginStorageDeclaration;
use nuono_app::plugin_role::PluginRole;
use nuono_domain::database::DatabaseTablePolicy;

/// 阶段 1：纯同步、无副作用的插件静态声明。
///
/// 宿主在执行数据库迁移、构造 [`PluginContext`] 和校验部署策略前读取此描述符。
#[non_exhaustive]
pub struct PluginDescriptor {
    pub id: String,
    pub display_name: Option<String>,
    pub version: String,
    pub description: String,
    #[doc(hidden)]
    pub plugin_role: PluginRole,
    pub required_dependencies: Vec<&'static str>,
    pub optional_dependencies: Vec<&'static str>,
    pub config_fields: Vec<PluginConfigField>,
    #[doc(hidden)]
    pub config_resources: Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition>,
    #[doc(hidden)]
    pub config_version: i64,
    #[doc(hidden)]
    pub config_migration: Option<Arc<dyn nuono_app::config_schema::ConfigurationMigration>>,
    pub secret_fields: Vec<PluginSecretField>,
    pub migrations: Vec<PluginMigrationForBackend>,
    #[doc(hidden)]
    pub storage_declaration: Option<PluginStorageDeclaration>,
    pub database_tables: Vec<String>,
    #[doc(hidden)]
    pub database_management: Vec<DatabaseTablePolicy>,
    pub service_policy: Option<ServicePolicy>,
    pub help: Option<PluginHelp>,
    pub event_filter: PluginEventFilter,
    pub message_listener: Option<PluginMessageListener>,
    pub web_pages: Vec<PluginWebPage>,
    pub web_routes: Vec<PluginWebRoute>,
    pub subscription_topics: Vec<SubscriptionTopicSpec>,
    #[doc(hidden)]
    pub protects_services: bool,
    #[doc(hidden)]
    pub capabilities: Option<Arc<dyn CapabilityProvider>>,
    /// 擦除具体 ORM 类型的账号合并参与者槽位，由 `nuono-host-ext` 负责强类型存取。
    #[doc(hidden)]
    pub account_merge: Option<Arc<dyn std::any::Any + Send + Sync>>,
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
            help: None,
            event_filter: PluginEventFilter::MESSAGES,
            message_listener: None,
            web_pages: Vec::new(),
            web_routes: Vec::new(),
            subscription_topics: Vec::new(),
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

    /// 声明本插件在一级菜单（`nuono帮助`）中的二级帮助入口、简介与图标。
    pub fn help(mut self, help: PluginHelp) -> Self {
        self.help = Some(help);
        self
    }

    /// 快捷声明本插件的二级帮助入口子指令名（不含前缀，如 `"帮助"`）；简介默认复用插件 `description`。
    pub fn help_entry(mut self, entry: impl Into<String>) -> Self {
        self.help = Some(PluginHelp::new(entry));
        self
    }

    /// 将本插件从面向普通用户的 `nuono帮助` 一级菜单中隐藏（适合纯后台或运维类插件）。
    pub fn hide_from_help(mut self) -> Self {
        self.help = Some(PluginHelp::hidden());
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

    /// 声明一个可供管理后台展示与治理的推送订阅主题。
    pub fn subscription_topic(mut self, topic: SubscriptionTopicSpec) -> Self {
        self.subscription_topics.push(topic);
        self
    }

    /// 批量声明本插件支持的推送订阅主题。
    pub fn subscription_topics(
        mut self,
        topics: impl IntoIterator<Item = SubscriptionTopicSpec>,
    ) -> Self {
        self.subscription_topics.extend(topics);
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
    #[doc(hidden)]
    pub service_entitlement: Option<Arc<dyn ServiceEntitlement>>,
    #[doc(hidden)]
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

    /// **指令即帮助**：自动基于当前已挂载的全部业务指令注册二级帮助菜单指令。
    ///
    /// 请在挂载完所有业务 [`CommandGroup`] 之后调用本方法；运行时会自动读取实时前缀与调用者权限，
    /// 渲染带图标、皮肤与指纹自失效缓存的帮助图片卡（不支持图片时自动回退纯文本）。
    pub fn with_auto_help(mut self, ctx: PluginContext, config: AutoHelpConfig) -> Self {
        let cmd = build_auto_help_command(ctx, self.commands.clone(), config);
        self.commands.push(cmd);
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

    pub fn with_lifecycle(mut self, lifecycle: impl MountedLifecycle + 'static) -> Self {
        self.lifecycle = Some(Box::new(lifecycle));
        self
    }

    /// 对挂载后的指令、触发器、工具、帮助入口与 Web 路由执行静态一致性诊断。
    ///
    /// - [`PluginDiagnosticLevel::Error`] 表示必然导致运行期失效或静默覆盖的硬错误
    ///   （如非法正则、空模式、缺失处理器、同一分组下重复指令键）；
    /// - [`PluginDiagnosticLevel::Warning`] 表示高概率误配（如重复别名、重叠触发词、
    ///   帮助入口缺少对应指令、声明了 Web 路由却未挂载路由器、重名 Agent 工具）。
    #[must_use]
    pub fn diagnostics(&self, descriptor: &PluginDescriptor) -> Vec<PluginDiagnostic> {
        let mut items = Vec::new();
        let mut seen_command_keys: HashMap<(Option<&str>, &str), usize> = HashMap::new();
        let mut seen_patterns: HashMap<
            (crate::core::trigger::TriggerType, String),
            (&str, crate::core::command::CommandChatScope),
        > = HashMap::new();

        for (idx, cmd) in self.commands.iter().enumerate() {
            let cmd_label = if cmd.name.trim().is_empty() {
                format!("commands[{idx}]")
            } else {
                format!("指令「{}」", cmd.name)
            };

            if cmd.name.trim().is_empty() {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "empty_command_pattern",
                    subject: cmd_label.clone(),
                    message: "指令主模式为空，永远无法正常匹配".into(),
                    suggestion: Some("请为该指令指定非空的主触发词或模式".into()),
                });
            }

            if cmd.handler.is_none() {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "missing_command_handler",
                    subject: cmd_label.clone(),
                    message: "指令未绑定处理器".into(),
                    suggestion: Some(
                        "请通过 CommandGroup::command 或 Command::new 传入处理函数".into(),
                    ),
                });
            }

            if !cmd.name.trim().is_empty() {
                let key = (cmd.group.as_deref(), cmd.name.as_str());
                if let Some(prev_idx) = seen_command_keys.insert(key, idx) {
                    items.push(PluginDiagnostic {
                        level: PluginDiagnosticLevel::Error,
                        code: "duplicate_command_key",
                        subject: cmd_label.clone(),
                        message: format!(
                            "与同插件第 {} 条指令共享相同的分组与主名称，会在注册表中发生静默覆盖",
                            prev_idx + 1
                        ),
                        suggestion: Some("请合并重复指令、修改主名称或归入不同功能分组".into()),
                    });
                }
            }

            if cmd.trigger_type == crate::core::trigger::TriggerType::Regex
                && !cmd.name.trim().is_empty()
                && let Err(err) = regex::Regex::new(&cmd.name)
            {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "invalid_command_regex",
                    subject: cmd_label.clone(),
                    message: format!("正则表达式编译失败：{err}"),
                    suggestion: Some(
                        "请修正该正则表达式语法（可在单测中通过 TestHost::mount 验证）".into(),
                    ),
                });
            }

            let mut local_patterns: Vec<String> = Vec::with_capacity(cmd.aliases.len() + 1);
            if !cmd.name.trim().is_empty() {
                local_patterns.push(cmd.name.to_ascii_lowercase());
            }

            for (alias_idx, alias) in cmd.aliases.iter().enumerate() {
                if alias.trim().is_empty() {
                    items.push(PluginDiagnostic {
                        level: PluginDiagnosticLevel::Error,
                        code: "empty_command_alias",
                        subject: format!("{cmd_label} 别名[{alias_idx}]"),
                        message: "指令别名为空字符串".into(),
                        suggestion: Some("请移除空别名或填写有效触发词".into()),
                    });
                    continue;
                }
                if cmd.trigger_type == crate::core::trigger::TriggerType::Regex
                    && let Err(err) = regex::Regex::new(alias)
                {
                    items.push(PluginDiagnostic {
                        level: PluginDiagnosticLevel::Error,
                        code: "invalid_command_regex",
                        subject: format!("{cmd_label} 别名「{alias}」"),
                        message: format!("别名正则表达式编译失败：{err}"),
                        suggestion: Some("请修正该别名的正则表达式语法".into()),
                    });
                }
                let lower = alias.to_ascii_lowercase();
                if local_patterns.contains(&lower) {
                    items.push(PluginDiagnostic {
                        level: PluginDiagnosticLevel::Warning,
                        code: "duplicate_command_alias",
                        subject: format!("{cmd_label} 别名「{alias}」"),
                        message: "该别名与当前指令的主名称或已有别名重复（忽略大小写）".into(),
                        suggestion: Some("请删除重复别名以避免产生冗余触发器".into()),
                    });
                } else {
                    local_patterns.push(lower);
                }
            }

            for pattern in local_patterns {
                let sig = (cmd.trigger_type, pattern.clone());
                if let Some((other_name, other_scope)) = seen_patterns.get(&sig) {
                    if *other_name != cmd.name.as_str()
                        && chat_scopes_overlap(*other_scope, cmd.chat_scope)
                    {
                        items.push(PluginDiagnostic {
                            level: PluginDiagnosticLevel::Warning,
                            code: "overlapping_command_pattern",
                            subject: cmd_label.clone(),
                            message: format!(
                                "触发词「{pattern}」与同插件指令「{other_name}」存在重叠（匹配类型 {:?}）",
                                cmd.trigger_type
                            ),
                            suggestion: Some(
                                "若非刻意链式匹配，请调整触发词或通过 chat_scope / priority 明确分工"
                                    .into(),
                            ),
                        });
                    }
                } else {
                    seen_patterns.insert(sig, (cmd.name.as_str(), cmd.chat_scope));
                }
            }
        }

        for (idx, trigger) in self.triggers.iter().enumerate() {
            let subject = format!("triggers[{idx}] ({:?})", trigger.trigger_type);
            if trigger.trigger_type != crate::core::trigger::TriggerType::Message
                && trigger.pattern.trim().is_empty()
            {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "empty_trigger_pattern",
                    subject: subject.clone(),
                    message: "非任意消息触发器的匹配模式为空".into(),
                    suggestion: Some("请提供非空模式，或改用 CommandGroup::on_message".into()),
                });
            }
            if trigger.trigger_type == crate::core::trigger::TriggerType::Regex
                && trigger.regex.is_none()
            {
                let reason = regex::Regex::new(&trigger.pattern)
                    .err()
                    .map(|err| err.to_string())
                    .unwrap_or_else(|| "正则未编译".into());
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "invalid_trigger_regex",
                    subject,
                    message: format!("触发器正则「{}」编译失败：{reason}", trigger.pattern),
                    suggestion: Some("请修正该正则表达式语法".into()),
                });
            }
        }

        let mut seen_tools: HashMap<&str, usize> = HashMap::new();
        for (idx, tool) in self.tools.iter().enumerate() {
            let name = tool.name().trim();
            if name.is_empty() {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Error,
                    code: "empty_tool_name",
                    subject: format!("tools[{idx}]"),
                    message: "Agent 工具名称为空".into(),
                    suggestion: Some("请为该工具提供稳定的非空英文标识名".into()),
                });
            } else if let Some(prev) = seen_tools.insert(name, idx) {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Warning,
                    code: "duplicate_tool_name",
                    subject: format!("工具「{name}」"),
                    message: format!("与同插件第 {} 个 Agent 工具重名，前者将被覆盖", prev + 1),
                    suggestion: Some("请确保同一插件内的工具名称互不重复".into()),
                });
            }
        }

        if let Some(help) = &descriptor.help
            && !help.hidden
            && let Some(entry) = help
                .entry
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let has_match = self.commands.iter().any(|cmd| {
                cmd.name.eq_ignore_ascii_case(entry)
                    || cmd
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(entry))
            });
            if !has_match {
                items.push(PluginDiagnostic {
                    level: PluginDiagnosticLevel::Warning,
                    code: "help_entry_missing_command",
                    subject: format!("帮助入口「{entry}」"),
                    message: "PluginDescriptor 声明了二级帮助入口，但已挂载指令中未找到同名指令或别名"
                        .into(),
                    suggestion: Some(format!(
                        "请在 mount 末尾调用 .with_auto_help(ctx, AutoHelpConfig::new(...).trigger({entry:?}))，或手动注册「{entry}」指令"
                    )),
                });
            }
        }

        if !descriptor.web_routes.is_empty() && self.web_router.is_none() {
            items.push(PluginDiagnostic {
                level: PluginDiagnosticLevel::Warning,
                code: "web_routes_without_router",
                subject: "web_routes".into(),
                message: format!(
                    "PluginDescriptor 静态声明了 {} 条 Web 路由，但 MountedPlugin 未挂载 web_router",
                    descriptor.web_routes.len()
                ),
                suggestion: Some("请在 mount 中通过 .with_web(router) 挂载对应的 PluginWebRouter".into()),
            });
        }

        items
    }

    /// 校验挂载结果不存在 [`PluginDiagnosticLevel::Error`] 级硬错误。
    ///
    /// # Errors
    /// 当存在非法正则、空模式、缺失处理器或重复指令键等硬错误时，返回包含完整诊断清单与修复建议的校验错误。
    pub fn validate(&self, descriptor: &PluginDescriptor) -> NuonoResult<()> {
        let errors: Vec<PluginDiagnostic> = self
            .diagnostics(descriptor)
            .into_iter()
            .filter(|diag| diag.is_error())
            .collect();
        if errors.is_empty() {
            return Ok(());
        }
        let details = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        Err(crate::NuonoError::Validation(format!(
            "插件「{}」挂载契约校验失败（共 {} 项错误）：\n{details}",
            descriptor.id,
            errors.len()
        )))
    }
}

fn chat_scopes_overlap(
    a: crate::core::command::CommandChatScope,
    b: crate::core::command::CommandChatScope,
) -> bool {
    use crate::core::command::CommandChatScope;
    !matches!(
        (a, b),
        (CommandChatScope::GroupOnly, CommandChatScope::PrivateOnly)
            | (CommandChatScope::PrivateOnly, CommandChatScope::GroupOnly)
    )
}

/// 插件声明或挂载期静态诊断严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PluginDiagnosticLevel {
    /// 必然导致运行期失效或静默覆盖的硬错误。
    Error,
    /// 高概率配置遗漏或规则冲突告警。
    Warning,
}

impl fmt::Display for PluginDiagnosticLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error => f.write_str("错误"),
            Self::Warning => f.write_str("告警"),
        }
    }
}

/// 插件声明或挂载阶段产出的结构化开发诊断条目。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PluginDiagnostic {
    pub level: PluginDiagnosticLevel,
    pub code: &'static str,
    pub subject: String,
    pub message: String,
    pub suggestion: Option<String>,
}

impl PluginDiagnostic {
    /// 是否为 [`PluginDiagnosticLevel::Error`] 级硬错误。
    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(self.level, PluginDiagnosticLevel::Error)
    }

    /// 是否为 [`PluginDiagnosticLevel::Warning`] 级告警。
    #[must_use]
    pub const fn is_warning(&self) -> bool {
        matches!(self.level, PluginDiagnosticLevel::Warning)
    }
}

impl fmt::Display for PluginDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}][{}] {}: {}",
            self.level, self.code, self.subject, self.message
        )?;
        if let Some(suggestion) = &self.suggestion {
            write!(f, "（建议：{suggestion}）")?;
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::command::CommandChatScope;
    use crate::core::trigger::TriggerType;
    use crate::extract::CommandResult;

    async fn noop() -> CommandResult {
        Ok(())
    }

    #[test]
    fn diagnostics_catch_invalid_regex_duplicate_keys_and_missing_help_entry() {
        let desc = PluginDescriptor::new("DiagDemo", "0.1.0", "诊断测试").help_entry("帮助");
        let mounted = MountedPlugin::new().with_group(
            CommandGroup::named("测试")
                .command("ping", noop)
                .command("ping", noop)
                .command_with("[unclosed", noop, |c| c.match_type(TriggerType::Regex))
                .regex("[bad-trigger", noop),
        );

        let diags = mounted.diagnostics(&desc);
        let codes: Vec<&str> = diags.iter().map(|d| d.code).collect();
        assert!(codes.contains(&"duplicate_command_key"), "{codes:?}");
        assert!(codes.contains(&"invalid_command_regex"), "{codes:?}");
        assert!(codes.contains(&"invalid_trigger_regex"), "{codes:?}");
        assert!(codes.contains(&"help_entry_missing_command"), "{codes:?}");

        let err = mounted.validate(&desc).expect_err("存在硬错误必须校验失败");
        let text = err.to_string();
        assert!(text.contains("DiagDemo"));
        assert!(text.contains("invalid_command_regex"));
    }

    #[test]
    fn diagnostics_allow_same_pattern_in_disjoint_chat_scopes_without_overlap_warning() {
        let desc = PluginDescriptor::new("CleanDemo", "0.1.0", "无冲突测试").help_entry("帮助");
        let mounted = MountedPlugin::new()
            .with_group(
                CommandGroup::named("群聊")
                    .chat_scope(CommandChatScope::GroupOnly)
                    .command("状态", noop),
            )
            .with_group(
                CommandGroup::named("私聊")
                    .chat_scope(CommandChatScope::PrivateOnly)
                    .command("状态", noop)
                    .command("帮助", noop),
            );

        let diags = mounted.diagnostics(&desc);
        assert!(diags.is_empty(), "互斥作用域不应产生任何诊断: {diags:?}");
        mounted.validate(&desc).unwrap();
    }
}
