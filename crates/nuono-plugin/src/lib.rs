//! Nuono 插件 SDK
//!
//! 插件作者依赖此 crate，实现两段式 [`Plugin`] trait，将源码放入 `plugins/` 目录。
//! `plugins/*` 是独立 Cargo workspace；它们不会被根 workspace 的默认检查自动覆盖。
//!
//! SDK 按两层可见性组织（L3 宿主与部署级扩展已物理独立为 `nuono-host-ext` crate）：
//! - **L1 核心业务面**：`use nuono_plugin::prelude::*;`（两段式生命周期、指令分组与提取器、配置、键值状态、统一错误）；
//! - **L2 专项能力模块**：按需从对应子模块引入（如 [`web`]、[`db`]、[`agent`]、[`schedule`]、[`subscriptions`]、[`render`]、[`assets`]、[`browser`]、[`image_output`]、`mcp`（需 `mcp` feature）、[`embedding`]、[`media_link`]、[`localization`]、[`identity`]、[`assistant`]、[`onebot`]、[`domain`]、[`status`]）。
//!
//! ## 快速示例
//!
//! ```rust,standalone_crate
//! use std::sync::Arc;
//! use nuono_plugin::prelude::*;
//!
//! #[derive(Default)]
//! struct MyPlugin;
//!
//! struct AppState {
//!     count: usize,
//! }
//!
//! async fn ping(bot: Bot, CmdState(state): CmdState<Arc<AppState>>) -> CommandResult {
//!     bot.send(format!("pong! count={}", state.count)).await?;
//!     Ok(())
//! }
//!
//! #[async_trait]
//! impl Plugin for MyPlugin {
//!     fn describe(&self) -> PluginDescriptor {
//!         PluginDescriptor::new("MyPlugin", "1.0.0", "一个示例插件")
//!             .event_filter(PluginEventFilter::MESSAGES)
//!     }
//!
//!     async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
//!         let state = Arc::new(AppState { count: 1 });
//!         Ok(MountedPlugin::new().with_group(
//!             CommandGroup::with_state(state).command("ping", ping),
//!         ))
//!     }
//! }
//!
//! register_plugin!(MyPlugin);
//!
//! # let plugin = nuono_create_plugin();
//! # let desc = plugin.describe();
//! # assert_eq!(desc.id, "MyPlugin");
//! # assert_eq!(desc.version, "1.0.0");
//! ```

#![forbid(unsafe_code)]
#![warn(
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::exhaustive_enums,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::allow_attributes_without_reason
)]

pub mod agent;
pub mod api;
pub mod assets;
pub mod browser;
pub mod config;
pub mod config_validation;
pub mod core;
pub mod db;
pub mod embedding;
pub mod extract;
pub mod factory;
pub mod help;
pub mod image_output;
pub mod llm;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod media;
pub mod media_link;
pub mod onebot;
pub mod permission;
pub mod plugin;
pub mod render;
pub mod runtime;
pub mod schedule;
pub mod status;
pub mod subscriptions;
pub mod web;

/// 共享的 AI 接口定义。
pub use nuono_ai as ai;
/// 可复用的本地知识检索（RAG）索引与相似度计算工具（需显式开启 `rag` feature）。
#[cfg(feature = "rag")]
pub use nuono_rag as rag;

/// 与宿主无关的语言作用域、偏好与不可变消息快照。
pub mod localization {
    pub use nuono_app::localization::{
        Locale, LocaleContext, LocalePreferenceStore, LocaleScope, LocaleService, LocaleSource,
        MemoryLocalePreferenceStore, SystemLocaleProvider,
    };
}

/// 统一错误类型与 API 错误映射。
pub mod error {
    pub use nuono_error::{ErrorCause, NuonoError, Result, to_api_error};
}

/// 个人助手授权的数据结构定义；实际对话与额度扣减始终由框架宿主执行。
pub mod assistant {
    pub use nuono_app::assistant::{AssistantGrant, MAX_DAILY_LIMIT};
}

/// 规范化账号与群身份查询接口。
pub mod identity {
    pub use nuono_app::plugin_identity::{CanonicalGroup, IdentityAccess, IdentityAccountState};
}

/// 供宿主集成与结构化跨平台动作使用的统一领域模型。
pub mod domain {
    pub use nuono_domain::{
        ActionError, ActionErrorKind, ActionId, ActionReceipt, ActionReceiptStatus, BotIdentity,
        ButtonAction, ButtonOne, ButtonPermission, ButtonStyle, Capability, CapabilitySet,
        CapabilitySupport, ConversationRef, CorrelationId, DeliveryTarget, DomainEvent,
        DomainEventKind, DomainMessage, DomainModelError, FileSource, IdentityKind, IdentityRef,
        IdentityScheme, MessageSegment, MessageTarget, ModerationOperation, NativeId,
        OutboundAction, Platform, QueryOperation, SessionKey, SessionScope, UserType, action,
        button, database, deployment, event, identity, message, scalar,
    };
    pub mod projection;
}

/// 由宿主或插件测试桩提供的出站消息动作发送接口。
pub use nuono_app::transport::RuntimeActionSink;

pub use crate::agent::{
    AgentTool, AgentToolContext, AgentToolImage, AgentToolOutput, ToolContext, ToolExecution,
    ToolExecutionStatus, ToolParameter, ToolParameterType, ToolResource, ToolResourceMode,
    ToolRiskLevel, ToolScheduling, TypedTool,
};
pub use crate::api::bot::{MessageTarget, SendableMessage};
pub use crate::api::routed::{RuntimeMessageTarget, RuntimeTargetKind};
pub use crate::api::segment::{MessageBuilder, MessageSegment};
pub use crate::api::waiter::ReplyWaitMode;
pub use crate::api::{
    Bot, FetchedMessage, InboundFile, InboundFileRef, InboundImage, MessageLookup, NativeMessage,
    ReplySnapshot, UserAvatar,
};
pub use crate::assets::{AssetLimits, PluginAssets};
pub use crate::browser::{
    BrowserContent, BrowserPage, BrowserRequest, BrowserWaitUntil, PluginBrowser,
};
pub use crate::config::{
    ConfigSchema, LiveConfig, PluginConfigSnapshot, PluginConfigUpdatePort, PluginConfigUpdates,
};
pub use crate::core::command::{
    ActorPermission, Command, CommandChatScope, CommandHandler, CommandPolicyError,
    CommandPolicyOverride, CommandPolicyPatch, PermissionLevel,
};
pub use crate::core::config_schema::{
    ConfigFieldOption, ConfigFieldOptionsSource, ConfigFieldType, ConfigFieldUi,
    ConfigFieldVisibility, PluginConfigField,
};
pub use crate::core::event_bus::{Event as BusEvent, EventBus, EventType};
pub use crate::core::framework_control::{FrameworkControl, FrameworkControlSignal};
pub use crate::core::plugin_service::{PluginArea, ServicePolicy};
pub use crate::core::trigger::{MatchData, Trigger, TriggerType};
pub use crate::core::trigger_registry::TriggerRegistry;
pub use crate::core::{HostLogLevel, HostLogRecord, RuntimeActionReceipt, RuntimeBotRoute};
pub use crate::db::{
    Database, PluginDatabaseBackend, PluginMigration, PluginMigrationForBackend, PluginSqlValue,
};
pub use crate::embedding::{
    PluginEmbeddingBatch, PluginEmbeddingModel, PluginEmbeddingPort, PluginEmbeddings,
};
pub use crate::extract::{
    ArgCursor, Args, BotScope, CmdConfig, CmdState, CommandContext, CommandGroup, CommandGuard,
    CommandOutput, CommandRejection, CommandResult, EventSnapshot, FromArg, FromCommandArgs,
    FromCommandContext, FromCommandState, Group, GroupId, HasLiveConfig, InboundFiles,
    InboundImages, IntoCommandOutcome, IntoCommandOutput, MentionedUsers, OptionalGroupId,
    ParsedArg, ParsedArgs, RawArgs, ReplyMessage, Rest, Sender, SenderId, TypedCommandHandler,
    guard_fn,
};
pub use crate::factory::{
    MountedLifecycle, MountedPlugin, Plugin, PluginDescriptor, PluginDiagnostic,
    PluginDiagnosticLevel,
};
pub use crate::help::{
    AutoHelpConfig, CommandHelpOptions, HelpAppearance, HelpCard, HelpColumns, HelpIcon,
    HelpIconSet, HelpItem, HelpSection, HelpTheme, PluginHelp,
};
pub use crate::image_output::{
    ImageOutputFormat, ImageOutputSettings, ImageOutputSettingsSource, PluginImageOutput,
};
pub use crate::llm::{
    PluginLlm, PluginLlmPort, PluginLlmRequest, PluginLlmResponse, PluginLlmSlot,
};
pub use crate::localization::{Locale, LocaleContext, LocaleScope, LocaleService, LocaleSource};
pub use crate::media::ImageSource;
pub use crate::plugin::plugin_secret_canonical_key;
pub use crate::plugin::{
    Event, PluginActivationReason, PluginAgentSkill, PluginConfigHandle, PluginContext,
    PluginEventFilter, PluginHttpClient, PluginMessageListener, PluginResponse, PluginSecretField,
    PluginSecretSchema, PluginSecretStore, PluginServiceError, PluginServiceHandler,
    PluginServiceRegistry, PluginServiceResult, PluginStateScope, PluginStateStore,
    PluginStateValue, PluginTaskScope, PluginWebAccessPolicy, PluginWebAsset, PluginWebPage,
    PluginWebPagePlacement, PluginWebRequest, PluginWebResponse, PluginWebRoute,
};
pub use crate::render::{RenderLimits, RenderPool};
pub use crate::schedule::{Schedule, ScheduledTask};
pub use crate::status::{PluginStatusMetric, PluginStatusRequest};
pub use crate::subscriptions::{
    CursorMatch, DeliveryFailureOutcome, DeliveryFailurePolicy, PluginSubscriptionsPort,
    Subscription, SubscriptionQuery, SubscriptionRequest, SubscriptionScope, SubscriptionTarget,
    SubscriptionTargetKind, SubscriptionTopicMode, SubscriptionTopicSpec, Subscriptions,
};
pub use crate::web::{
    ApiJson, ErasedWebRouter, FromWebRequest, Html, IntoWebResponse, Json, MethodRouter,
    OptionalWebUser, Path, PluginWebRouter, Query, RawQuery, State, WebBody, WebContext,
    WebHeaders, WebUser, api_error_response, delete, error_to_response, get, patch, post, put,
};
pub use anyhow::anyhow;
pub use async_trait::async_trait;
pub use nuono_app::media::{FileSendResponse, NativeFileSendRequest, UserAvatarRequest};
/// 开启 `image` feature 时重导出 `nuono_canvas`，便于插件与 [`image_output::encode`] 共享同一套 [`nuono_canvas::Image`] 类型。
#[cfg(feature = "image")]
pub use nuono_canvas;
pub use nuono_domain::NoticeKind;
pub use nuono_error::{NuonoError, Result as NuonoResult};
pub use nuono_plugin_macros::ConfigSchema;
pub use schemars;
pub use schemars::JsonSchema;
pub use serde;
pub use serde_json;
pub use serde_json::Value;
pub use tracing;

/// 插件 SDK 包版本；源码兼容性通过 Cargo 和 Rust 类型检查验证。
pub const NUONO_PLUGIN_SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 插件 HTTP 调用常用别名。
pub type HttpClient = PluginHttpClient;

/// 插件作者主入口（L1 核心业务面）。
///
/// 推荐业务插件统一使用 `use nuono_plugin::prelude::*;`；
/// Web、数据库、Agent 工具、定时任务、渲染等专项能力从各自模块显式引入
/// （如 `nuono_plugin::web`、`nuono_plugin::agent`、`nuono_plugin::db`），
/// 宿主与部署级扩展独立于 `nuono-host-ext` crate。
pub mod prelude {
    pub use crate::{
        Args, Bot, BotScope, CmdConfig, CmdState, Command, CommandChatScope, CommandContext,
        CommandGroup, CommandGuard, CommandOutput, CommandRejection, CommandResult, ConfigSchema,
        Event, EventSnapshot, FetchedMessage, FromArg, FromCommandArgs, FromCommandContext,
        FromCommandState, Group, GroupId, HasLiveConfig, InboundFileRef, InboundFiles,
        InboundImage, InboundImages, LiveConfig, MatchData, MentionedUsers, MessageBuilder,
        MessageLookup, MessageSegment, MessageTarget, MountedLifecycle, MountedPlugin, NoticeKind,
        NuonoError, NuonoResult, OptionalGroupId, ParsedArg, ParsedArgs, PermissionLevel, Plugin,
        PluginArea, PluginContext, PluginDescriptor, PluginEventFilter, PluginHelp, PluginResponse,
        PluginStateScope, PluginStateStore, PluginStateValue, RawArgs, ReplyMessage, ReplySnapshot,
        Rest, Sender, SenderId, ServicePolicy, TriggerType, Value, async_trait, guard_fn,
        register_plugin,
    };
}

/// 导出两段式 [`Plugin`] 插件入口，由本地应用在统一构建时注册。
#[macro_export]
macro_rules! register_plugin {
    ($plugin_type:ty) => {
        pub fn nuono_create_plugin() -> Box<dyn $crate::Plugin> {
            Box::new(<$plugin_type as Default>::default())
        }
    };
}
