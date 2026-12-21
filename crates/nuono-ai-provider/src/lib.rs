//! 通用 AI 接口的 HTTP 传输层实现。
//! 数据库查询、凭据管理与异步任务生命周期仍由宿主负责。
pub mod decision;
pub mod embedding;
pub mod image_gen;
pub mod llm_provider;
pub mod rerank;
pub mod tts;
pub mod usage;

pub use llm_provider::{OpenAiCompatibleProvider, ProviderType, parse_provider_type};
