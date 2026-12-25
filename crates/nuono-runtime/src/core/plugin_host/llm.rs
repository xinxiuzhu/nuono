//! 供插件使用的宿主无状态大模型文本补全实现。
//!
//! 复用后台「AI → 模型管理」中已配置的模型槽位与备用链，统一接入宿主用量统计与并发门控，
//! 不暴露任何 API Key 或宿主内部配置给插件。

use std::{
    collections::HashSet,
    sync::{Arc, RwLock, Weak},
    time::Duration,
};

use nuono_ai::{AiConfig, AiService, ChatMessage, ChatRequest};
use nuono_plugin::llm::{
    PluginLlm, PluginLlmPort, PluginLlmRequest, PluginLlmResponse, PluginLlmSlot,
};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::{
    config::{AIConfig, ConfigManager},
    db::{AiModelRecord, Database, ModelCapability},
    error::{NuonoError, Result},
    plugin::PluginTaskScope,
};

const DEFAULT_MAX_TOKENS: u32 = 2048;
const DEFAULT_TEMPERATURE: f32 = 0.2;

struct HostLlm {
    db: Database,
    runtime_config: Weak<RwLock<Option<Arc<ConfigManager>>>>,
    plugin_name: String,
}

pub(super) fn for_plugin(
    db: Database,
    runtime_config: Weak<RwLock<Option<Arc<ConfigManager>>>>,
    plugin_name: &str,
    scope: Arc<PluginTaskScope>,
) -> PluginLlm {
    PluginLlm::from_port(
        Arc::new(HostLlm {
            db,
            runtime_config,
            plugin_name: plugin_name.to_owned(),
        }),
        scope,
    )
}

fn slot_aliases(ai: &AIConfig, slot: PluginLlmSlot) -> Vec<String> {
    let mut aliases = Vec::new();
    match slot {
        PluginLlmSlot::Compact => {
            if !ai.judge_model_alias.trim().is_empty() {
                aliases.push(ai.judge_model_alias.trim().to_owned());
            }
            if !ai.chat_model_alias.trim().is_empty() {
                aliases.push(ai.chat_model_alias.trim().to_owned());
            }
            let has_judge_chain = ai
                .judge_fallback_chain
                .iter()
                .any(|item| !item.trim().is_empty());
            let chain = if has_judge_chain {
                &ai.judge_fallback_chain
            } else {
                &ai.provider_fallback_chain
            };
            aliases.extend(
                chain
                    .iter()
                    .map(|item| item.trim())
                    .filter(|item| !item.is_empty())
                    .map(ToOwned::to_owned),
            );
        }
        PluginLlmSlot::Chat | _ => {
            if !ai.chat_model_alias.trim().is_empty() {
                aliases.push(ai.chat_model_alias.trim().to_owned());
            }
            aliases.extend(
                ai.provider_fallback_chain
                    .iter()
                    .map(|item| item.trim())
                    .filter(|item| !item.is_empty())
                    .map(ToOwned::to_owned),
            );
        }
    }
    aliases
}

fn model_matches_alias(model: &AiModelRecord, alias: &str) -> bool {
    nuono_app::ai::model_route_matches(
        model.id,
        &model.name,
        &model.model_id,
        &model.provider_name,
        alias,
    ) || (!model.vendor.is_empty() && model.vendor.eq_ignore_ascii_case(alias.trim()))
}

fn is_usable_chat_model(model: &AiModelRecord) -> bool {
    model.is_effective_enabled()
        && model.capability == ModelCapability::Chat
        && !model.model_id.trim().is_empty()
        && model
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
}

fn select_candidates(
    models: Vec<AiModelRecord>,
    ai: &AIConfig,
    slot: PluginLlmSlot,
) -> Vec<AiModelRecord> {
    let usable: Vec<AiModelRecord> = models.into_iter().filter(is_usable_chat_model).collect();
    if usable.is_empty() {
        return Vec::new();
    }

    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    for alias in slot_aliases(ai, slot) {
        for model in &usable {
            if model_matches_alias(model, &alias) && seen.insert(model.id) {
                ordered.push(model.clone());
            }
        }
    }

    // 显式开启自动兜底或后台尚未分配任何匹配槽位时，按其余已启用的对话模型兜底。
    if ai.provider_auto_fallback || ordered.is_empty() {
        for model in usable {
            if seen.insert(model.id) {
                ordered.push(model);
            }
        }
    }
    ordered
}

fn build_ai_config(
    model: &AiModelRecord,
    plugin_name: &str,
    request: &PluginLlmRequest,
) -> AiConfig {
    let api_key = model
        .api_key
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut config = AiConfig {
        provider: model.provider_name.clone(),
        provider_type: model.protocol.clone(),
        api_key,
        base_url: model.base_url.clone(),
        model: model.model_id.clone(),
        max_tokens: request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        temperature: request.temperature.unwrap_or(DEFAULT_TEMPERATURE),
        ..AiConfig::default()
    };
    config
        .extra
        .insert("nuono.usage.model_id".into(), model.id.to_string());
    config
        .extra
        .insert("nuono.usage.name".into(), model.name.clone());
    config
        .extra
        .insert("nuono.usage.provider".into(), model.provider_name.clone());
    config.extra.insert(
        "nuono.usage.source".into(),
        format!("plugin_llm:{plugin_name}"),
    );
    if let Some(effort) = model.reasoning_effort.as_deref() {
        config
            .extra
            .insert("nuono.model.reasoning_effort".into(), effort.to_owned());
    }
    if let Some(limit) = model.max_concurrency {
        config
            .extra
            .insert("nuono.model.max_concurrency".into(), limit.to_string());
    }
    if !model.extra_headers.is_empty()
        && let Ok(serialized) = serde_json::to_string(&model.extra_headers)
    {
        config
            .extra
            .insert("nuono.provider.extra_headers".into(), serialized);
    }
    config
}

#[async_trait::async_trait]
impl PluginLlmPort for HostLlm {
    async fn complete(&self, request: PluginLlmRequest) -> Result<PluginLlmResponse> {
        request.validate()?;
        static GATE: std::sync::LazyLock<Semaphore> =
            std::sync::LazyLock::new(|| Semaphore::new(4));
        let _permit = tokio::time::timeout(Duration::from_secs(10), GATE.acquire())
            .await
            .map_err(|_| NuonoError::Internal("宿主大模型调用并发已满，请稍后重试".into()))?
            .map_err(|_| NuonoError::Internal("宿主大模型并发门控不可用".into()))?;

        let ai_cfg = match self
            .runtime_config
            .upgrade()
            .and_then(|slot| slot.read().unwrap_or_else(|err| err.into_inner()).clone())
        {
            Some(manager) => manager.snapshot().await.ai.clone(),
            None => return Err(NuonoError::Internal("宿主 AI 配置尚未就绪".into())),
        };
        if !ai_cfg.enabled {
            return Err(NuonoError::PermissionDenied(
                "全站 AI 功能未启用，请先在管理后台开启 AI 并配置对话模型".into(),
            ));
        }

        let models = self.db.list_ai_models().await?;
        let candidates = select_candidates(models, &ai_cfg, request.slot);
        if candidates.is_empty() {
            return Err(NuonoError::NotFound(
                "未找到可用的对话模型，请先在管理后台「AI → 模型管理」配置并启用对话模型".into(),
            ));
        }

        let mut messages = Vec::with_capacity(2);
        if let Some(system) = request
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            messages.push(ChatMessage::system(system));
        }
        messages.push(ChatMessage::user(request.prompt.clone()));

        let per_call_timeout = Duration::from_secs(ai_cfg.provider_timeout_secs.clamp(15, 90));
        let mut last_error: Option<String> = None;

        for model in candidates {
            let config = build_ai_config(&model, &self.plugin_name, &request);
            let provider = match crate::ai::usage_tracking::from_config(&config, &self.db) {
                Ok(provider) => provider,
                Err(err) => {
                    warn!(
                        plugin = %self.plugin_name,
                        model_id = model.id,
                        protocol = %model.protocol,
                        error = %err,
                        "插件无状态大模型跳过不支持的模型配置"
                    );
                    last_error = Some(err.to_string());
                    continue;
                }
            };

            let mut chat_req = ChatRequest::new(messages.clone())
                .with_model(model.model_id.clone())
                .with_max_tokens(config.max_tokens)
                .with_temperature(config.temperature);
            if request.max_tokens.is_none() && ai_cfg.max_tokens > 0 {
                chat_req = chat_req.with_max_tokens(ai_cfg.max_tokens.clamp(512, 4096));
            }

            match tokio::time::timeout(per_call_timeout, provider.chat(chat_req)).await {
                Ok(Ok(response)) => {
                    let content = response.content.trim().to_owned();
                    if content.is_empty() {
                        warn!(
                            plugin = %self.plugin_name,
                            model = %model.model_id,
                            "插件无状态大模型返回空内容，尝试下一个备用模型"
                        );
                        last_error = Some("模型返回了空内容".into());
                        continue;
                    }
                    let model_name = if response.model.trim().is_empty() {
                        model.model_id
                    } else {
                        response.model
                    };
                    return Ok(PluginLlmResponse::new(content, model_name));
                }
                Ok(Err(err)) => {
                    warn!(
                        plugin = %self.plugin_name,
                        model_id = model.id,
                        model = %model.model_id,
                        error = %err,
                        "插件无状态大模型调用失败，尝试切换备用模型"
                    );
                    last_error = Some(err.to_string());
                }
                Err(_) => {
                    warn!(
                        plugin = %self.plugin_name,
                        model_id = model.id,
                        model = %model.model_id,
                        timeout_secs = per_call_timeout.as_secs(),
                        "插件无状态大模型调用超时，尝试切换备用模型"
                    );
                    last_error = Some("调用上游大模型超时".into());
                }
            }
        }

        Err(NuonoError::Internal(format!(
            "宿主大模型调用失败：{}",
            last_error.unwrap_or_else(|| "所有候选模型均不可用".into())
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_model(id: i64, name: &str, model_id: &str, enabled: bool) -> AiModelRecord {
        AiModelRecord {
            id,
            provider_id: 1,
            provider_name: "TestProvider".into(),
            vendor: "openai".into(),
            protocol: "openai_compatible".into(),
            provider_protocol: "openai_compatible".into(),
            protocol_override: None,
            reasoning_effort: None,
            supports_vision: false,
            supports_audio: false,
            supports_video: false,
            supports_tools: true,
            max_concurrency: None,
            context_window: None,
            base_url: "https://example.com/v1".into(),
            api_key: Some("sk-test".into()),
            extra_headers: Default::default(),
            provider_enabled: true,
            name: name.into(),
            model_id: model_id.into(),
            capability: ModelCapability::Chat,
            enabled,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn compact_slot_prefers_judge_then_chat_then_fallback() {
        let m_chat = make_model(1, "Chat", "gpt-chat", true);
        let m_judge = make_model(2, "Judge", "gpt-mini", true);
        let m_backup = make_model(3, "Backup", "gpt-backup", true);
        let m_disabled = make_model(4, "Disabled", "gpt-off", false);

        let ai = AIConfig {
            chat_model_alias: "id:1".into(),
            judge_model_alias: "id:2".into(),
            judge_fallback_chain: vec!["id:3".into()],
            ..AIConfig::default()
        };

        let compact = select_candidates(
            vec![
                m_chat.clone(),
                m_judge.clone(),
                m_backup.clone(),
                m_disabled.clone(),
            ],
            &ai,
            PluginLlmSlot::Compact,
        );
        let compact_ids: Vec<i64> = compact.iter().map(|m| m.id).collect();
        assert_eq!(compact_ids, vec![2, 1, 3]);

        let chat = select_candidates(
            vec![m_chat, m_judge, m_backup, m_disabled],
            &ai,
            PluginLlmSlot::Chat,
        );
        let chat_ids: Vec<i64> = chat.iter().map(|m| m.id).collect();
        assert_eq!(chat_ids, vec![1]);
    }
}
