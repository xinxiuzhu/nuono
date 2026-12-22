//! 插件运行期宿主上下文与能力契约。
//!
//! 插件通过两段式 [`Plugin`] trait 声明静态元数据（`describe`）并在宿主上下文就绪后挂载运行期能力（`mount`）。

pub use crate::config::PluginConfigHandle;
pub use crate::factory::Plugin;
pub use nuono_app::plugin_role::PluginRole;

/// 本轮激活的来源；三种来源遵循相同的初始化和启用顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginActivationReason {
    Startup,
    Enable,
    Rebuild,
}

mod agent_skill;
mod context;
pub mod event;
mod http;
mod invocation;
mod message_listener;
mod secrets;
mod services;
mod state;
mod task_scope;
mod web;
mod web_page;

pub use agent_skill::PluginAgentSkill;
pub use context::{PluginContext, PluginContextParts};
pub use event::Event;
pub use http::{PluginHttpClient, PluginHttpClientBuilder};
#[doc(hidden)]
pub use invocation::with_invocation_guard;
pub use message_listener::PluginMessageListener;
pub use secrets::{
    PluginSecretField, PluginSecretSchema, PluginSecretStore, plugin_secret_canonical_key,
    validate_plugin_secret_component,
};
pub use services::{
    PluginServiceError, PluginServiceHandler, PluginServiceRegistry, PluginServiceResult,
};
pub use state::{PluginStateScope, PluginStateStore, PluginStateValue};
pub use task_scope::PluginTaskScope;
pub use web::{
    PluginEventFilter, PluginResponse, PluginWebAccessPolicy, PluginWebRequest, PluginWebResponse,
    PluginWebRoute, PluginWebUser,
};
pub use web_page::{PluginWebAsset, PluginWebPage, PluginWebPagePlacement};
