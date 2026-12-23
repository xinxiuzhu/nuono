//! 宿主侧结构化决策模型（TypeSafe AI Jev / System One）装配适配器。
//! 不设默认模型，也不在启动时自动发起请求。

use crate::{
    db::Database,
    error::{NuonoError, Result},
};
use nuono_ai::decision::{DecisionBatch, DecisionModel, DecisionPort, DecisionQuestion};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

struct DecisionAdapter {
    db: Database,
    http: Result<reqwest::Client>,
}

pub(crate) fn for_agent(db: Database) -> Arc<dyn DecisionPort> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| invalid());
    Arc::new(DecisionAdapter { db, http })
}

fn invalid() -> NuonoError {
    NuonoError::Validation("决策模型配置或响应无效".into())
}

fn describe(model: &crate::db::AiModelRecord) -> Result<DecisionModel> {
    if !model.is_effective_enabled()
        || model.capability != crate::db::ModelCapability::Decision
        || model.model_id.trim().is_empty()
        || model.model_id.len() > 256
        || !matches!(model.protocol.as_str(), "systemone" | "openai_compatible")
    {
        return Err(invalid());
    }
    let endpoint =
        nuono_ai_provider::decision::endpoint_for_protocol(&model.base_url, &model.protocol)
            .map_err(|_| invalid())?;
    Ok(DecisionModel {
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
impl DecisionPort for DecisionAdapter {
    async fn describe(&self, model_id: i64) -> Result<DecisionModel> {
        describe(&self.db.get_ai_model(model_id).await?.ok_or_else(invalid)?)
    }

    async fn decide(
        &self,
        model_id: i64,
        state: &str,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> Result<DecisionBatch> {
        nuono_ai::decision::validate_input(model_id, state, &questions)?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(4));
        let _permit = tokio::time::timeout(Duration::from_secs(2), GATE.acquire())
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
        let answers = nuono_ai_provider::decision::decide_for_protocol_with_usage(
            self.http.as_ref().map_err(|_| invalid())?,
            &model.base_url,
            &model.protocol,
            &model.model_id,
            key,
            state,
            &questions,
            Some(crate::ai::usage_tracking::tracking(
                &self.db,
                crate::ai::usage_tracking::model_context(&model, "decision_gate"),
            )),
        )
        .await
        .map_err(|_| invalid())?;
        Ok(DecisionBatch {
            model: selected,
            answers,
        })
    }
}
