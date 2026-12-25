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

/// 仅在提供非空密钥时附带 Bearer 鉴权头，避免本地免密服务收到空令牌。
pub(crate) fn with_optional_bearer(
    request: reqwest::RequestBuilder,
    api_key: &str,
) -> reqwest::RequestBuilder {
    let key = api_key.trim();
    if key.is_empty() {
        request
    } else {
        request.bearer_auth(key)
    }
}

/// 仅在提供非空密钥时附带指定名称的鉴权请求头。
pub(crate) fn with_optional_auth_header(
    request: reqwest::RequestBuilder,
    header_name: &'static str,
    api_key: &str,
) -> reqwest::RequestBuilder {
    let key = api_key.trim();
    if key.is_empty() {
        request
    } else {
        request.header(header_name, key)
    }
}
