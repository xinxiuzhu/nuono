//! Nuono 运行时宿主引擎与用例服务层。
//!
//! 本 crate 整合配置管理、插件宿主、事件内核、权限校验、核心指令与面向用例的 `service` 服务，
//! 供上层 `nuono-server` 装配为完整的 HTTP/WS 服务进程；库层不读取命令行参数，也不自行绑定监听端口。

pub mod agent;
pub mod ai;
pub mod audit;
pub mod auth;
pub mod clock;
pub mod config;
pub mod core;
pub mod core_commands;
pub mod db;
pub mod domain;
pub mod error;
pub mod localization;
pub mod media;
pub mod plugin;
pub mod service;
pub mod telemetry;

pub use nuono_storage::entity;

/// 测试基建（PG 独立测试库），供本 crate 与下游 crate 的集成测试复用。
pub mod test_support;

pub use auth::{CallerIdentity, Capability, Role, Scope};
pub use config::ConfigManager;
pub use core::event_bus::EventBus;
pub use core::system_monitor::{SystemMonitor, SystemStatus};
pub use db::Database;
pub use error::{NuonoError, Result};
pub use nuono_storage::conversation_store;

pub use ai::{
    AiConfig, AiError, AiService, ChatMessage, ChatRequest, ChatResponse, ChatTool, ChatToolCall,
    OpenAiCompatibleProvider, ProviderType, parse_provider_type,
};

pub use agent::{
    AgentContext, AgentPolicy, AgentResponse, AgentRuntime, AgentTool, AgentToolContext,
    AutonomyLevel, BuiltinToolRegistry, ToolExecution, ToolExecutionStatus, ToolParameter,
    ToolParameterType, ToolRegistry, ToolRiskLevel,
};
