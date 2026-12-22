//! Nuono Agent 执行引擎：负责多轮推理编排、子任务委派、工具并发调度、记忆图谱维护与睡眠巩固。
//!
//! 本 crate 依赖 `nuono-app` 的轻量契约与存储端口，但完全不引入数据库驱动、HTTP 传输层或宿主运行时，
//! 让存储层、插件 SDK 与平台适配器无需随 Agent 执行逻辑变动而重编译。

pub mod children;
pub mod compaction;
pub mod companion_memory;
pub mod context;
mod dag;
pub mod execution;
mod lifecycle;
pub mod memory;
pub mod ports;
mod resources;
pub mod run;
pub mod runtime;
mod scheduling;
mod semantic_memory;
pub mod sleep;
pub mod tool;

#[cfg(test)]
mod resource_tests;

pub use nuono_app::agent::{
    ACCOUNT_CHAT_PLATFORM, ACCOUNT_CHAT_PREFIX, AccountChatContext, AgentContext,
    AgentNativeContext, AgentPolicy, AgentReplySnapshot, AutonomyLevel, account_chat_owner,
    assistant_chat_key, companion_history_key, companion_scope_key, contracts,
    extract_companion_card_id, input, output, policy, store,
};
pub use resources::AgentResourceLimits;
