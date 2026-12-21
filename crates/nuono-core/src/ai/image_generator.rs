//! 宿主侧文生图能力装配适配器：从模型目录读取配置并受并发信号量保护地调用上游接口。

use crate::{
    db::Database,
    error::{NuonoError, Result},
};
use nuono_ai::image_gen::{GeneratedImage, ImageGenPort, ImageGenRequest, validate_request};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

struct HostImageGenerator {
    db: Database,
    http: Result<reqwest::Client>,
}

pub(crate) fn for_agent(db: Database) -> Arc<dyn ImageGenPort> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| NuonoError::Internal("初始化文生图 HTTP 客户端失败".into()));
    Arc::new(HostImageGenerator { db, http })
}

#[async_trait::async_trait]
impl ImageGenPort for HostImageGenerator {
    async fn generate(&self, model_id: i64, request: &ImageGenRequest) -> Result<GeneratedImage> {
        validate_request(model_id, request)?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(2));
        let _permit = tokio::time::timeout(Duration::from_secs(15), GATE.acquire())
            .await
            .map_err(|_| NuonoError::Overloaded("当前文生图任务较多，请稍后再试".into()))?
            .map_err(|_| NuonoError::Internal("文生图并发门控不可用".into()))?;
        let model = self
            .db
            .get_ai_model(model_id)
            .await?
            .ok_or_else(|| NuonoError::ConfigValidation("未找到指定的文生图模型".into()))?;
        if !model.ready_for(crate::db::ModelCapability::ImageGen) {
            return Err(NuonoError::ConfigValidation(
                "当前文生图模型未启用或所属渠道缺少有效密钥".into(),
            ));
        }
        let api_key = model
            .api_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| NuonoError::ConfigValidation("文生图渠道缺少 API Key".into()))?;
        let client = self
            .http
            .as_ref()
            .map_err(|_| NuonoError::Internal("文生图 HTTP 客户端不可用".into()))?;
        nuono_ai_provider::image_gen::generate_for_protocol_with_usage(
            client,
            &model.base_url,
            &model.protocol,
            &model.model_id,
            api_key,
            request,
            Some(crate::ai::usage_tracking::tracking(
                &self.db,
                crate::ai::usage_tracking::model_context(&model, "image_gen"),
            )),
        )
        .await
        .map_err(|error| NuonoError::Http(error.to_string()))
    }
}
