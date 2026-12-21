//! 宿主侧记忆重排序（Rerank）能力装配。不设默认模型，也不在启动时自动发起请求。
use crate::{
    db::Database,
    error::{NuonoError, Result},
};
use nuono_ai::rerank::{RerankBatch, RerankModel, RerankPort};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

struct MemoryReranker {
    db: Database,
    http: Result<reqwest::Client>,
}

pub(crate) fn for_memory(db: Database) -> Arc<dyn RerankPort> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| invalid());
    Arc::new(MemoryReranker { db, http })
}

fn invalid() -> NuonoError {
    NuonoError::Validation("记忆重排序模型配置或响应无效".into())
}

fn describe(model: &crate::db::AiModelRecord) -> Result<RerankModel> {
    if !model.is_effective_enabled()
        || model.capability != crate::db::ModelCapability::Rerank
        || model.model_id.trim().is_empty()
        || model.model_id.len() > 256
        || !matches!(model.protocol.as_str(), "openai_compatible" | "responses")
    {
        return Err(invalid());
    }
    let endpoint =
        nuono_ai_provider::rerank::endpoint_for_protocol(&model.base_url, &model.protocol)
            .map_err(|_| invalid())?;
    Ok(RerankModel {
        id: model.id,
        model: model.model_id.clone(),
        revision: hex::encode(Sha256::digest(
            serde_json::to_vec(&serde_json::json!([
                model.id,
                model.model_id,
                endpoint.as_str()
            ]))
            .map_err(|_| invalid())?,
        )),
    })
}

#[async_trait::async_trait]
impl RerankPort for MemoryReranker {
    async fn describe(&self, model_id: i64) -> Result<RerankModel> {
        describe(&self.db.get_ai_model(model_id).await?.ok_or_else(invalid)?)
    }

    async fn rerank(
        &self,
        model_id: i64,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> Result<RerankBatch> {
        nuono_ai::rerank::validate_input(model_id, query, documents, top_n)?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(2));
        let _permit = tokio::time::timeout(Duration::from_secs(5), GATE.acquire())
            .await
            .map_err(|_| invalid())?
            .map_err(|_| invalid())?;
        let model = self.db.get_ai_model(model_id).await?.ok_or_else(invalid)?;
        let selected = describe(&model)?;
        let key = model
            .api_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(invalid)?;
        let hits = nuono_ai_provider::rerank::rerank_for_protocol_with_usage(
            self.http.as_ref().map_err(|_| invalid())?,
            &model.base_url,
            &model.protocol,
            &model.model_id,
            key,
            query,
            documents,
            top_n,
            Some(crate::ai::usage_tracking::tracking(
                &self.db,
                crate::ai::usage_tracking::model_context(&model, "memory_rerank"),
            )),
        )
        .await
        .map_err(|_| invalid())?;
        Ok(RerankBatch {
            model: selected,
            hits,
        })
    }
}
