//! 为模型调用挂载宿主侧用量持久化记录，不记录任何密钥凭据或请求正文。
use crate::{config::AIConfig, db::Database};
use nuono_ai::usage::UsageContext;
use nuono_ai_provider::{OpenAiCompatibleProvider, usage::UsageTracking};

pub(crate) fn tracking(db: &Database, context: UsageContext) -> UsageTracking {
    UsageTracking {
        observer: db.ai_usage_observer(),
        context,
    }
}
pub(crate) fn model_context(model: &crate::db::AiModelRecord, source: &str) -> UsageContext {
    UsageContext {
        model_id: Some(model.id),
        name: model.name.clone(),
        provider: model.provider_name.clone(),
        source: source.into(),
        account_id: None,
        group_id: None,
        persona_id: None,
        quota_counted: false,
    }
}
pub(crate) fn legacy_context(ai: &AIConfig, source: &str) -> UsageContext {
    UsageContext {
        model_id: None,
        name: ai.model.clone(),
        provider: ai.provider.clone(),
        source: source.into(),
        account_id: None,
        group_id: None,
        persona_id: None,
        quota_counted: false,
    }
}
pub(crate) fn from_config(
    config: &nuono_ai::AiConfig,
    db: &Database,
) -> Result<OpenAiCompatibleProvider, nuono_ai::AiError> {
    let context = UsageContext {
        model_id: config
            .extra
            .get("nuono.usage.model_id")
            .and_then(|id| id.parse().ok()),
        name: config
            .extra
            .get("nuono.usage.name")
            .cloned()
            .unwrap_or_else(|| config.model.clone()),
        provider: config
            .extra
            .get("nuono.usage.provider")
            .cloned()
            .unwrap_or_else(|| config.provider.clone()),
        source: config
            .extra
            .get("nuono.usage.source")
            .cloned()
            .unwrap_or_else(|| "agent".into()),
        account_id: config
            .extra
            .get("nuono.usage.account_id")
            .and_then(|id| id.parse().ok()),
        group_id: config
            .extra
            .get("nuono.usage.group_id")
            .and_then(|id| id.parse().ok()),
        persona_id: config
            .extra
            .get("nuono.usage.persona_id")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty()),
        quota_counted: config
            .extra
            .get("nuono.usage.quota_counted")
            .is_some_and(|flag| flag == "1" || flag == "true"),
    };
    OpenAiCompatibleProvider::from_config(config)
        .map(|provider| provider.with_usage_observer(tracking(db, context)))
}

#[cfg(test)]
#[path = "../../tests/unit/ai/usage_tests.rs"]
mod tests;
