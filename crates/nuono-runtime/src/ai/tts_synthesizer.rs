//! 宿主侧语音合成（TTS）能力装配适配器：读取已配置的 TTS 模型并在并发保护下调用上游接口。

use crate::{
    db::Database,
    error::{NuonoError, Result},
};
use nuono_ai::tts::{GeneratedAudio, TtsPort, TtsRequest, validate_request};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

struct HostTtsSynthesizer {
    db: Database,
    http: Result<reqwest::Client>,
}

pub(crate) fn for_agent(db: Database) -> Arc<dyn TtsPort> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| NuonoError::Internal("初始化语音合成 HTTP 客户端失败".into()));
    Arc::new(HostTtsSynthesizer { db, http })
}

#[async_trait::async_trait]
impl TtsPort for HostTtsSynthesizer {
    async fn synthesize(&self, model_id: i64, request: &TtsRequest) -> Result<GeneratedAudio> {
        validate_request(model_id, request)?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(3));
        let _permit = tokio::time::timeout(Duration::from_secs(15), GATE.acquire())
            .await
            .map_err(|_| NuonoError::Overloaded("当前语音合成请求较多，请稍后再试".into()))?
            .map_err(|_| NuonoError::Internal("语音合成并发门控不可用".into()))?;
        let model = self
            .db
            .get_ai_model(model_id)
            .await?
            .ok_or_else(|| NuonoError::ConfigValidation("未找到指定的语音合成模型".into()))?;
        if !model.ready_for(crate::db::ModelCapability::Tts) {
            return Err(NuonoError::ConfigValidation(
                "当前语音合成模型未启用或所属渠道缺少有效密钥".into(),
            ));
        }
        let api_key = model
            .api_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| NuonoError::ConfigValidation("语音合成渠道缺少 API Key".into()))?;
        let client = self
            .http
            .as_ref()
            .map_err(|_| NuonoError::Internal("语音合成 HTTP 客户端不可用".into()))?;
        nuono_ai_provider::tts::synthesize_for_protocol_with_usage(
            client,
            &model.base_url,
            &model.protocol,
            &model.model_id,
            api_key,
            request,
            Some(crate::ai::usage_tracking::tracking(
                &self.db,
                crate::ai::usage_tracking::model_context(&model, "tts"),
            )),
        )
        .await
        .map_err(|error| NuonoError::Http(error.to_string()))
    }
}
