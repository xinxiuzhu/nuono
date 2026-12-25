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
