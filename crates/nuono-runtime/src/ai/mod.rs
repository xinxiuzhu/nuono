#![doc = include_str!("example.md")]

pub(crate) mod chat_context_tools;
pub(crate) mod decision_gate;
pub(crate) mod image_generator;
pub(crate) mod image_inline;
pub(crate) mod interaction_tools;
pub mod llm_provider;
pub(crate) mod media_tools;
pub(crate) mod memory_embeddings;
pub(crate) mod memory_rerank;
pub(crate) mod reminder_tools;
pub(crate) mod tts_synthesizer;
#[path = "usage.rs"]
pub(crate) mod usage_tracking;
pub mod vector_store;

pub use llm_provider::{OpenAiCompatibleProvider, ProviderType, parse_provider_type};

pub use nuono_ai::*;
pub use nuono_app::ai::model_route_matches;

pub mod web;
pub(crate) mod web_tools;

/// 进程内按需惰性初始化的严格 HTTP 客户端（禁重定向、禁自动重试、5 秒建连超时），
/// 供向量库、重排、Embedding、决策门控与快速模型探测共用，避免启动期重复加载多份 TLS 根证书和连接池。
pub(crate) fn shared_strict_http_client() -> std::result::Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(std::time::Duration::from_secs(5))
                .pool_idle_timeout(std::time::Duration::from_secs(60))
                .pool_max_idle_per_host(8)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 进程内按需惰性初始化的媒体/语音严格 HTTP 客户端（禁重定向、禁自动重试、10 秒建连超时），
/// 供 TTS、文生图及媒体模型连通性测试共用，未调用时零内存开销。
pub(crate) fn shared_media_http_client() -> std::result::Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(std::time::Duration::from_secs(10))
                .pool_idle_timeout(std::time::Duration::from_secs(60))
                .pool_max_idle_per_host(8)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}
