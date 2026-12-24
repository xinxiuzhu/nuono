//! 插件可选的显式向量化（Embedding）模型调用接口；不猜测默认模型，也不在启动时发起请求。
use crate::{
    db::Database,
    error::{NuonoError, Result},
    plugin::{PluginHttpClient, PluginTaskScope},
};
use nuono_plugin::embedding::{
    PluginEmbeddingBatch, PluginEmbeddingModel, PluginEmbeddingPort, PluginEmbeddings,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

struct HostEmbeddings {
    db: Database,
    http: Result<PluginHttpClient>,
}

pub(super) fn for_plugin(
    db: Database,
    http: PluginHttpClient,
    scope: Arc<PluginTaskScope>,
) -> PluginEmbeddings {
    PluginEmbeddings::from_port(
        Arc::new(HostEmbeddings {
            db,
            http: http
                .without_redirects_and_retries()
                .map_err(NuonoError::from),
        }),
        scope,
    )
}

fn invalid() -> NuonoError {
    NuonoError::Validation("Embedding model configuration or response is invalid".into())
}

fn describe(model: &crate::db::AiModelRecord) -> Result<PluginEmbeddingModel> {
    if !model.is_effective_enabled()
        || model.capability != crate::db::ModelCapability::Embedding
        || model.model_id.trim().is_empty()
        || model.model_id.len() > 256
        || !matches!(
            model.protocol.as_str(),
            "openai_compatible" | "responses" | "gemini"
        )
    {
        return Err(invalid());
    }
    let url = nuono_ai_provider::embedding::endpoint_for_protocol(
        &model.base_url,
        &model.protocol,
        &model.model_id,
    )
    .map_err(|_| invalid())?;
    Ok(PluginEmbeddingModel {
        id: model.id,
        model: model.model_id.clone(),
        revision: hex::encode(Sha256::digest(
            serde_json::to_vec(&json!([model.id, model.model_id, url.as_str()]))
                .map_err(|_| invalid())?,
        )),
    })
}

#[async_trait::async_trait]
impl PluginEmbeddingPort for HostEmbeddings {
    async fn describe(&self, model_id: i64) -> Result<PluginEmbeddingModel> {
        let model = self.db.get_ai_model(model_id).await?.ok_or_else(invalid)?;
        describe(&model)
    }

    async fn embed(&self, model_id: i64, input: Vec<String>) -> Result<PluginEmbeddingBatch> {
        nuono_ai::embedding::validate_input(model_id, &input)?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(2));
        let _permit = tokio::time::timeout(Duration::from_secs(5), GATE.acquire())
            .await
            .map_err(|_| NuonoError::Validation("Embedding service is busy".into()))?
            .map_err(|_| invalid())?;
        let model = self.db.get_ai_model(model_id).await?.ok_or_else(invalid)?;
        let selected = describe(&model)?;
        let key = model
            .api_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(invalid)?;
        let http = self.http.as_ref().map_err(|_| invalid())?;
        let vectors = nuono_ai_provider::embedding::embed_for_protocol_with_usage(
            http.raw(),
            &model.base_url,
            &model.protocol,
            &selected.model,
            key,
            &input,
            Some(crate::ai::usage_tracking::tracking(
                &self.db,
                crate::ai::usage_tracking::model_context(&model, "plugin_embedding"),
            )),
        )
        .await
        .map_err(|_| invalid())?;
        if self.describe(model_id).await? != selected {
            return Err(NuonoError::Validation(
                "Embedding model changed during request".into(),
            ));
        }
        Ok(PluginEmbeddingBatch {
            model: selected,
            vectors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> crate::db::AiModelRecord {
        crate::db::AiModelRecord {
            id: 7,
            provider_id: 1,
            provider_name: "Test provider".into(),
            vendor: "custom".into(),
            protocol: "openai_compatible".into(),
            provider_protocol: "openai_compatible".into(),
            protocol_override: None,
            reasoning_effort: None,
            supports_vision: false,
            supports_audio: false,
            supports_video: false,
            supports_tools: false,
            max_concurrency: None,
            context_window: None,
            base_url: "https://example.com/v1".into(),
            api_key: Some("private-key".into()),
            extra_headers: Default::default(),
            provider_enabled: true,
            name: "Embedding".into(),
            model_id: "test-embedding".into(),
            capability: crate::db::ModelCapability::Embedding,
            enabled: true,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn host_embedding_identity_tracks_endpoint_and_model_without_credentials() {
        let mut model = model();
        let selected = describe(&model).unwrap();
        assert_eq!(selected.id, 7);
        assert_eq!(selected.model, "test-embedding");
        assert!(
            !serde_json::to_string(&selected)
                .unwrap()
                .contains("private-key")
        );

        model.base_url.push_str("/chat/completions");
        model.api_key = Some("rotated-private-key".into());
        assert_eq!(describe(&model).unwrap(), selected);

        model.model_id = "different-model".into();
        assert_ne!(describe(&model).unwrap().revision, selected.revision);
        model.model_id = selected.model.clone();
        model.base_url = "https://other.example.com/v1".into();
        assert_ne!(describe(&model).unwrap().revision, selected.revision);
    }

    #[test]
    fn host_embeddings_require_an_enabled_supported_selection() {
        let mut model = model();
        model.enabled = false;
        assert!(describe(&model).is_err());
        model.enabled = true;
        model.provider_enabled = false;
        assert!(describe(&model).is_err());
        model.provider_enabled = true;
        model.capability = crate::db::ModelCapability::Chat;
        assert!(describe(&model).is_err());
        model.capability = crate::db::ModelCapability::Embedding;
        model.protocol = "anthropic".into();
        assert!(describe(&model).is_err());
        model.protocol = "responses".into();
        assert!(describe(&model).is_ok());
        model.model_id = " ".into();
        assert!(describe(&model).is_err());
    }
}
