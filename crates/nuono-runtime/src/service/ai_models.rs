//! 管理对话与模型连通性测试使用的模型选择与 Provider 构造。

use std::time::{Duration, Instant};

use crate::ai::{OpenAiCompatibleProvider, parse_provider_type};
use crate::config::{AIConfig, ConfigManager};
use crate::db::{AiModelRecord, Database, ModelCapability};
use crate::error::{NuonoError, Result};
use nuono_ai::{AiService, ChatMessage, ChatRequest};

/// 单次模型连通性测试结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelTestOutcome {
    pub capability: ModelCapability,
    pub latency_ms: u64,
    pub detail: String,
}

/// AI 视觉识别生成的角色表情包标签与语境说明建议。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StickerTagSuggestion {
    pub label: String,
    pub description: String,
}

/// 使用已启用的视觉对话模型自动识别表情包情绪标签与适用语境。
pub async fn auto_tag_sticker_image(
    db: &Database,
    config: &ConfigManager,
    image_data_uri: &str,
    persona_name: &str,
    existing_labels: &[String],
) -> Result<StickerTagSuggestion> {
    let cfg = config.get().await;
    let model = select_vision_model(db, &cfg.ai).await?.ok_or_else(|| {
        NuonoError::Conflict(
            "未找到可用的视觉对话模型，请先在「模型与渠道」中启用至少一个支持图片识别的对话模型"
                .into(),
        )
    })?;
    let (provider, _) = provider_from_record_with_source(db, &model, None, "sticker_auto_tag")?;

    let mut prompt = format!(
        "请识别这张聊天表情包（所属角色：{}），为聊天机器人提炼一个情绪标签和适用语境说明。\n\
         严格只输出一个 JSON 对象，不要包含额外解释或代码块以外的内容：\n\
         {{\"label\":\"2到6字中文情绪或反应标签\",\"description\":\"10到35字简短画面或适用场景说明\"}}\n\
         要求：\n\
         1. label 简洁直观（如：开心、委屈、无语、点赞、贴贴、疑惑、震惊、害羞、破防、摸鱼、嘲讽、晚安），不要包含方括号、标点或换行。\n\
         2. description 概括画面表情动作、图中文字（如有）及适合什么时候发送，不要包含方括号或换行。",
        persona_name.trim()
    );
    let sample_labels: Vec<&str> = existing_labels
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(40)
        .collect();
    if !sample_labels.is_empty() {
        prompt.push_str(&format!(
            "\n3. 该角色已有标签：{}。若这张图表达的情绪与已有标签高度一致，可优先复用以保持归类统一；若不同则起一个更贴切的新标签。",
            sample_labels.join("、")
        ));
    }

    let request = ChatRequest::new(vec![
        ChatMessage::system(
            "你是精准的表情包标注助手，只输出合法 JSON 对象，键名为 label 和 description。",
        ),
        ChatMessage::user(prompt).with_images(vec![image_data_uri.to_owned()]),
    ])
    .with_max_tokens(200)
    .with_temperature(0.2);

    let response = tokio::time::timeout(Duration::from_secs(45), provider.chat(request))
        .await
        .map_err(|_| NuonoError::Timeout("AI 识别表情包超时".into()))?
        .map_err(|error| NuonoError::Http(format!("AI 识别表情包失败：{error}")))?;
    parse_sticker_tag_suggestion(&response.content)
}

fn sanitize_sticker_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\0' | '[' | ']' | '【' | '】') {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn parse_sticker_tag_suggestion(raw: &str) -> Result<StickerTagSuggestion> {
    #[derive(serde::Deserialize)]
    struct RawSuggestion {
        #[serde(default)]
        label: String,
        #[serde(default)]
        description: String,
    }

    let trimmed = raw.trim();
    let json_slice = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if start < end => &trimmed[start..=end],
        _ => {
            return Err(NuonoError::Http(
                "AI 返回的识别结果不是有效 JSON，请重试或手动填写标签".into(),
            ));
        }
    };
    let parsed: RawSuggestion = serde_json::from_str(json_slice)
        .map_err(|_| NuonoError::Http("AI 返回的识别结果解析失败，请重试或手动填写标签".into()))?;
    let label = sanitize_sticker_field(&parsed.label, 24);
    if label.is_empty() {
        return Err(NuonoError::Http(
            "AI 未识别出有效的情绪标签，请重试或手动填写".into(),
        ));
    }
    let description = sanitize_sticker_field(&parsed.description, 80);
    let label = nuono_app::persona::validate_sticker_label(&label)?;
    let description = nuono_app::persona::validate_sticker_description(&description)?;
    Ok(StickerTagSuggestion { label, description })
}

/// 为一次管理对话构造 Provider，并返回本次请求使用的模型名。
///
/// 只读取配置与模型记录，不发送 AI 请求，也不依赖 HTTP 请求或服务状态类型。
pub async fn build_chat_provider(
    db: &Database,
    config: &ConfigManager,
    model_id: Option<i64>,
    model_override: Option<&str>,
) -> Result<(OpenAiCompatibleProvider, String)> {
    if let Some(mid) = model_id {
        let model = db
            .get_ai_model(mid)
            .await?
            .ok_or_else(|| NuonoError::NotFound(format!("模型 #{mid}")))?;
        if model.capability != ModelCapability::Chat {
            return Err(NuonoError::Conflict("该模型不是对话模型".into()));
        }
        return provider_from_record(db, &model, model_override);
    }

    let cfg = config.get().await;
    if !cfg.ai.enabled {
        return Err(NuonoError::Conflict("AI 功能未启用".into()));
    }
    if let Some(model) = select_routed_model(db, &cfg.ai.chat_model_alias, &cfg.ai).await? {
        return provider_from_record(db, &model, model_override);
    }
    let ai_cfg = cfg
        .ai
        .to_ai_config()
        .ok_or_else(|| NuonoError::Conflict("AI 未配置或缺少 API Key".into()))?;
    let provider = OpenAiCompatibleProvider::from_config(&ai_cfg)
        .map_err(|e| NuonoError::ConfigValidation(e.to_string()))?
        .with_usage_observer(crate::ai::usage_tracking::tracking(
            db,
            crate::ai::usage_tracking::legacy_context(&cfg.ai, "model_test"),
        ));
    let model_name = model_override.unwrap_or(&ai_cfg.model).to_string();
    Ok((provider, model_name))
}

/// 按模型能力分流执行连通性测试：对话模型走短对话接口，嵌入模型走 `/embeddings` 接口。
pub async fn test_model_connection(db: &Database, model_id: i64) -> Result<ModelTestOutcome> {
    let model = db
        .get_ai_model(model_id)
        .await?
        .ok_or_else(|| NuonoError::NotFound(format!("模型 #{model_id}")))?;
    ensure_record_callable(&model)?;
    let started = Instant::now();
    match model.capability {
        ModelCapability::Chat => {
            let (provider, _selected_model) = provider_from_record(db, &model, None)?;
            let request = ChatRequest::new(vec![ChatMessage::user("只回复 OK")])
                .with_max_tokens(16)
                .with_temperature(0.0);
            let response = tokio::time::timeout(Duration::from_secs(30), provider.chat(request))
                .await
                .map_err(|_| NuonoError::Timeout("模型连接测试".into()))?
                .map_err(|error| NuonoError::Http(error.to_string()))?;
            let reply = response.content.trim();
            let detail = if reply.is_empty() {
                "对话接口响应正常".to_string()
            } else {
                let preview: String = reply.chars().take(40).collect();
                format!("对话响应：{preview}")
            };
            Ok(ModelTestOutcome {
                capability: ModelCapability::Chat,
                latency_ms: started.elapsed().as_millis() as u64,
                detail,
            })
        }
        ModelCapability::Embedding => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let vectors = nuono_ai_provider::embedding::embed_for_protocol_with_usage(
                &client,
                &model.base_url,
                &model.protocol,
                &model.model_id,
                api_key,
                &["ping".to_string()],
                Some(crate::ai::usage_tracking::tracking(
                    db,
                    crate::ai::usage_tracking::model_context(&model, "model_test"),
                )),
            )
            .await
            .map_err(|error| NuonoError::Http(error.to_string()))?;
            let dimensions = vectors.first().map(Vec::len).unwrap_or(0);
            if dimensions == 0 {
                return Err(NuonoError::Http("嵌入接口未返回有效向量".into()));
            }
            Ok(ModelTestOutcome {
                capability: ModelCapability::Embedding,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!("返回 {dimensions} 维向量"),
            })
        }
        ModelCapability::Rerank => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let hits = nuono_ai_provider::rerank::rerank_for_protocol_with_usage(
                &client,
                &model.base_url,
                &model.protocol,
                &model.model_id,
                api_key,
                "ping",
                &["ping".to_string(), "unrelated".to_string()],
                2,
                Some(crate::ai::usage_tracking::tracking(
                    db,
                    crate::ai::usage_tracking::model_context(&model, "model_test"),
                )),
            )
            .await
            .map_err(|error| NuonoError::Http(error.to_string()))?;
            let top = hits
                .first()
                .ok_or_else(|| NuonoError::Http("重排序接口未返回有效结果".into()))?;
            Ok(ModelTestOutcome {
                capability: ModelCapability::Rerank,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!("返回 {} 条排序结果（最高分 {:.3}）", hits.len(), top.score),
            })
        }
        ModelCapability::Decision => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let mut questions = std::collections::BTreeMap::new();
            questions.insert(
                "connectivity_check".to_string(),
                nuono_ai::decision::DecisionQuestion::Noul {
                    instructions: "Is this input a simple connectivity health check?".into(),
                },
            );
            let answers = nuono_ai_provider::decision::decide_for_protocol_with_usage(
                &client,
                &model.base_url,
                &model.protocol,
                &model.model_id,
                api_key,
                "Nuono connectivity health check ping.",
                &questions,
                Some(crate::ai::usage_tracking::tracking(
                    db,
                    crate::ai::usage_tracking::model_context(&model, "model_test"),
                )),
            )
            .await
            .map_err(|error| NuonoError::Http(error.to_string()))?;
            let detail = match answers.get("connectivity_check") {
                Some(nuono_ai::decision::DecisionAnswer::Noul { noul }) => {
                    format!("SystemOne 决策协议就绪（置信概率 {:.1}%）", noul * 100.0)
                }
                _ => "SystemOne 决策协议已返回有效结构化结果".to_string(),
            };
            Ok(ModelTestOutcome {
                capability: ModelCapability::Decision,
                latency_ms: started.elapsed().as_millis() as u64,
                detail,
            })
        }
        ModelCapability::ImageGen => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            if !matches!(
                model.protocol.as_str(),
                "openai_compatible" | "responses" | "gemini"
            ) {
                return Err(NuonoError::ConfigValidation(
                    "图像生成仅支持 OpenAI 兼容或 Google Gemini 原生协议渠道".into(),
                ));
            }
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let generated = nuono_ai_provider::image_gen::generate_for_protocol_with_usage(
                &client,
                &model.base_url,
                &model.protocol,
                &model.model_id,
                api_key,
                &nuono_ai::image_gen::ImageGenRequest {
                    prompt: "A minimal solid blue square icon on white background".into(),
                    size: None,
                    aspect_ratio: None,
                    quality: None,
                    reference_images: Vec::new(),
                },
                Some(crate::ai::usage_tracking::tracking(
                    db,
                    crate::ai::usage_tracking::model_context(&model, "model_test"),
                )),
            )
            .await
            .map_err(|error| NuonoError::Http(error.to_string()))?;
            Ok(ModelTestOutcome {
                capability: ModelCapability::ImageGen,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!(
                    "已返回 {} 图片（{:.1} KiB）",
                    generated.mime_type,
                    generated.bytes.len() as f64 / 1024.0
                ),
            })
        }
        ModelCapability::VideoGen => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            if !matches!(
                model.protocol.as_str(),
                "openai_compatible" | "responses" | "gemini"
            ) {
                return Err(NuonoError::ConfigValidation(
                    "视频生成目前仅支持 OpenAI 兼容或 Google Gemini 原生协议渠道".into(),
                ));
            }
            // 为避免测试按钮触发高额且长耗时的视频渲染计费，仅探测服务地址与密钥鉴权是否可用。
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let base = model.base_url.trim().trim_end_matches('/');
            let response = match model.protocol.as_str() {
                "gemini" => {
                    let root = base.strip_suffix("/openai").unwrap_or(base);
                    let mut req = client
                        .get(format!("{root}/models"))
                        .timeout(Duration::from_secs(15));
                    if !api_key.is_empty() {
                        req = req.header("x-goog-api-key", api_key);
                    }
                    req.send().await
                }
                _ => {
                    let mut req = client
                        .get(format!("{base}/models"))
                        .timeout(Duration::from_secs(15));
                    if !api_key.is_empty() {
                        req = req.bearer_auth(api_key);
                    }
                    req.send().await
                }
            }
            .map_err(|error| NuonoError::Http(format!("连接文生视频渠道失败：{error}")))?;
            if matches!(
                response.status(),
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                return Err(NuonoError::Http(format!(
                    "渠道鉴权失败（HTTP {}），请检查 API Key",
                    response.status()
                )));
            }
            Ok(ModelTestOutcome {
                capability: ModelCapability::VideoGen,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: "渠道连通与鉴权通过（为避免产生渲染费用，测试不发起实际视频生成）".into(),
            })
        }
        ModelCapability::Tts => {
            let api_key = model.api_key.as_deref().map(str::trim).unwrap_or_default();
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|error| NuonoError::Internal(error.to_string()))?;
            let audio = nuono_ai_provider::tts::synthesize_for_protocol_with_usage(
                &client,
                &model.base_url,
                &model.protocol,
                &model.model_id,
                api_key,
                &nuono_ai::tts::TtsRequest {
                    input: "你好".into(),
                    voice: None,
                    response_format: Some("mp3".into()),
                    speed: None,
                    instructions: None,
                },
                Some(crate::ai::usage_tracking::tracking(
                    db,
                    crate::ai::usage_tracking::model_context(&model, "model_test"),
                )),
            )
            .await
            .map_err(|error| NuonoError::Http(error.to_string()))?;
            Ok(ModelTestOutcome {
                capability: ModelCapability::Tts,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!(
                    "已返回 {} 语音（{:.1} KiB）",
                    audio.mime_type,
                    audio.bytes.len() as f64 / 1024.0
                ),
            })
        }
        ModelCapability::Stt => Err(NuonoError::NotImplemented(
            "语音识别模型暂未接入调用层，无法执行连接测试".into(),
        )),
    }
}

fn ensure_record_callable(model: &AiModelRecord) -> Result<()> {
    if !model.provider_enabled {
        return Err(NuonoError::Conflict(format!(
            "所属渠道「{}」已禁用",
            model.provider_name
        )));
    }
    if !model.enabled {
        return Err(NuonoError::Conflict("该模型已禁用".into()));
    }
    Ok(())
}

fn provider_from_record(
    db: &Database,
    model: &AiModelRecord,
    model_override: Option<&str>,
) -> Result<(OpenAiCompatibleProvider, String)> {
    provider_from_record_with_source(db, model, model_override, "model_test")
}

fn provider_from_record_with_source(
    db: &Database,
    model: &AiModelRecord,
    model_override: Option<&str>,
    usage_source: &str,
) -> Result<(OpenAiCompatibleProvider, String)> {
    ensure_record_callable(model)?;
    let context = crate::ai::usage_tracking::model_context(model, usage_source);
    let api_key = model.api_key.as_deref().unwrap_or_default().trim();
    let provider_type = parse_provider_type(&model.protocol);
    let mut provider = OpenAiCompatibleProvider::new(api_key, &model.base_url, provider_type)
        .map_err(|e| NuonoError::ConfigValidation(e.to_string()))?;
    provider = provider
        .model(&model.model_id)
        .with_reasoning_effort(model.reasoning_effort.clone())
        .with_supports_vision(model.supports_vision)
        .with_supports_tools(model.supports_tools)
        .with_concurrency_limit(&format!("model:{}", model.id), model.max_concurrency)
        .with_extra_headers(model.extra_headers.clone())
        .with_usage_observer(crate::ai::usage_tracking::tracking(db, context));
    let model_name = model_override.unwrap_or(&model.model_id).to_string();
    Ok((provider, model_name))
}

async fn select_vision_model(db: &Database, ai: &AIConfig) -> Result<Option<AiModelRecord>> {
    let models: Vec<AiModelRecord> = db
        .list_ai_models()
        .await?
        .into_iter()
        .filter(|model| {
            model.is_effective_enabled()
                && model.capability == ModelCapability::Chat
                && model.supports_vision
        })
        .collect();
    if models.is_empty() {
        return Ok(None);
    }
    for alias in route_aliases(&ai.chat_model_alias, ai) {
        if let Some(model) = models
            .iter()
            .find(|model| model_matches_route_alias(model, &alias))
        {
            return Ok(Some(model.clone()));
        }
    }
    Ok(models.into_iter().next())
}

async fn select_routed_model(
    db: &Database,
    scenario_alias: &str,
    ai: &AIConfig,
) -> Result<Option<AiModelRecord>> {
    let aliases = route_aliases(scenario_alias, ai);
    let models: Vec<AiModelRecord> = db
        .list_ai_models()
        .await?
        .into_iter()
        .filter(|model| model.is_effective_enabled() && model.capability == ModelCapability::Chat)
        .collect();
    for alias in aliases {
        if let Some(model) = models
            .iter()
            .find(|model| model_matches_route_alias(model, &alias))
        {
            return Ok(Some(model.clone()));
        }
    }
    Ok(models.into_iter().next())
}

fn route_aliases(scenario_alias: &str, ai: &AIConfig) -> Vec<String> {
    let mut aliases = Vec::new();
    for value in
        std::iter::once(scenario_alias).chain(ai.provider_fallback_chain.iter().map(String::as_str))
    {
        let value = value.trim();
        if !value.is_empty() {
            aliases.push(value.to_string());
        }
    }
    aliases
}

fn model_matches_route_alias(model: &AiModelRecord, alias: &str) -> bool {
    nuono_app::ai::model_route_matches(
        model.id,
        &model.name,
        &model.model_id,
        &model.provider_name,
        alias,
    ) || (!model.vendor.is_empty() && model.vendor.eq_ignore_ascii_case(alias.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NuonoConfig;
    use crate::db::{CreateAiModel, CreateAiProvider, UpdateAiModel};

    fn config(ai: AIConfig) -> ConfigManager {
        ConfigManager::for_test(
            NuonoConfig {
                ai,
                ..NuonoConfig::default()
            },
            std::env::temp_dir().join("nuono-ai-provider-test.toml"),
        )
    }

    fn legacy_ai() -> AIConfig {
        AIConfig {
            enabled: true,
            api_key: Some("test-key".to_string()),
            model: "legacy-model".to_string(),
            ..AIConfig::default()
        }
    }

    async fn provider(db: &Database, name: &str, key: Option<&str>, protocol: &str) -> i64 {
        db.create_ai_provider(CreateAiProvider {
            name,
            vendor: "custom",
            protocol,
            base_url: "https://example.invalid/v1",
            api_key: key,
            extra_headers: None,
        })
        .await
        .unwrap()
        .id
    }

    async fn model(
        db: &Database,
        provider_id: i64,
        name: &str,
        capability: ModelCapability,
    ) -> AiModelRecord {
        db.create_ai_model(CreateAiModel {
            provider_id,
            name,
            model_id: &format!("{name}-model"),
            capability,
            profile: nuono_app::model_catalog::ModelProfile::default(),
        })
        .await
        .unwrap()
    }

    async fn disable(db: &Database, id: i64) {
        db.update_ai_model(
            id,
            UpdateAiModel {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_model_can_be_tested_with_ai_off_but_cannot_bypass_model_validation() {
        let db = crate::test_support::test_db(2).await;
        let cfg = config(AIConfig::default());
        let p_ready = provider(&db, "ready-provider", Some("test-key"), "openai_compatible").await;
        let p_no_key = provider(&db, "no-key-provider", None, "openai_compatible").await;
        let ready = model(&db, p_ready, "ready", ModelCapability::Chat).await;
        let no_key = model(&db, p_no_key, "no-key", ModelCapability::Chat).await;
        let disabled = model(&db, p_ready, "disabled", ModelCapability::Chat).await;
        let embedding = model(&db, p_ready, "embed", ModelCapability::Embedding).await;
        disable(&db, disabled.id).await;

        let (_, selected) = build_chat_provider(&db, &cfg, Some(ready.id), None)
            .await
            .unwrap();
        assert_eq!(selected, "ready-model");
        let (_, selected) = build_chat_provider(&db, &cfg, Some(ready.id), Some("override"))
            .await
            .unwrap();
        assert_eq!(selected, "override");
        let (_, selected) = build_chat_provider(&db, &cfg, Some(no_key.id), None)
            .await
            .unwrap();
        assert_eq!(selected, "no-key-model");
        assert!(matches!(
            build_chat_provider(&db, &cfg, Some(disabled.id), None).await,
            Err(NuonoError::Conflict(error)) if error == "该模型已禁用"
        ));
        assert!(matches!(
            build_chat_provider(&db, &cfg, Some(embedding.id), None).await,
            Err(NuonoError::Conflict(error)) if error == "该模型不是对话模型"
        ));
        assert!(matches!(
            build_chat_provider(&db, &cfg, None, None).await,
            Err(NuonoError::Conflict(error)) if error == "AI 功能未启用"
        ));
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stable_model_id_supports_responses_and_survives_rename() {
        let db = crate::test_support::test_db(2).await;
        let pid = provider(&db, "custom", Some("test-key"), "responses").await;
        let saved = db
            .create_ai_model(CreateAiModel {
                provider_id: pid,
                name: "advanced",
                model_id: "reasoner",
                capability: ModelCapability::Chat,
                ..Default::default()
            })
            .await
            .unwrap();
        let mut ai = legacy_ai();
        ai.chat_model_alias = format!("id:{}", saved.id);
        db.update_ai_model(
            saved.id,
            UpdateAiModel {
                name: Some("renamed"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (provider, name) = build_chat_provider(&db, &config(ai), None, None)
            .await
            .unwrap();
        assert_eq!(name, "reasoner");
        assert_eq!(provider.provider_type(), crate::ai::ProviderType::Responses);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chat_routing_skips_embedding_and_follows_slot_then_fallback() {
        let db = crate::test_support::test_db(2).await;
        let pid = provider(&db, "test-provider", Some("test-key"), "openai_compatible").await;
        let _embed = model(&db, pid, "embed", ModelCapability::Embedding).await;
        let scenario = model(&db, pid, "scenario", ModelCapability::Chat).await;
        disable(&db, scenario.id).await;
        let fallback = model(&db, pid, "fallback", ModelCapability::Chat).await;
        let mut ai = legacy_ai();
        ai.chat_model_alias = format!("id:{}", scenario.id);
        ai.provider_fallback_chain = vec![format!("id:{}", fallback.id)];

        let selected = select_routed_model(&db, &ai.chat_model_alias, &ai)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.id, fallback.id);
        assert_eq!(selected.capability, ModelCapability::Chat);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_model_connection_dispatches_by_capability_to_chat_or_embeddings() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_server = seen.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or_default().to_string();
                let body = if first_line.contains("/embeddings") {
                    r#"{"model":"embed-a-model","data":[{"index":0,"embedding":[0.1,0.2,0.3]}],"usage":{"prompt_tokens":2,"total_tokens":2}}"#
                } else {
                    r#"{"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#
                };
                seen_server.lock().unwrap().push(first_line);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let db = crate::test_support::test_db(2).await;
        let pid = db
            .create_ai_provider(CreateAiProvider {
                name: "local-mock",
                vendor: "openai",
                protocol: "openai_compatible",
                base_url: &format!("http://{addr}/v1"),
                api_key: Some("mock-key"),
                extra_headers: None,
            })
            .await
            .unwrap()
            .id;
        let chat = model(&db, pid, "chat-a", ModelCapability::Chat).await;
        let embed = model(&db, pid, "embed-a", ModelCapability::Embedding).await;

        let chat_res = test_model_connection(&db, chat.id).await.unwrap();
        assert_eq!(chat_res.capability, ModelCapability::Chat);
        assert!(chat_res.detail.contains("OK"));

        let embed_res = test_model_connection(&db, embed.id).await.unwrap();
        assert_eq!(embed_res.capability, ModelCapability::Embedding);
        assert!(embed_res.detail.contains("3 维向量"));

        server.await.unwrap();
        {
            let lines = seen.lock().unwrap();
            assert!(lines[0].contains("/v1/chat/completions"));
            assert!(lines[1].contains("/v1/embeddings"));
        }
        db.shutdown().await.unwrap();
    }

    #[test]
    fn sticker_tag_suggestion_parser_handles_fences_and_sanitizes() {
        let parsed = parse_sticker_tag_suggestion(
            "```json\n{\"label\":\" 开心[!] \",\"description\":\"角色竖起大拇指点赞，适合夸奖对方\\n表示认可\"}\n```",
        )
        .unwrap();
        assert_eq!(parsed.label, "开心 !");
        assert_eq!(
            parsed.description,
            "角色竖起大拇指点赞，适合夸奖对方 表示认可"
        );
        assert!(parse_sticker_tag_suggestion("不是 JSON").is_err());
        assert!(parse_sticker_tag_suggestion(r#"{"label":"   ","description":"空"}"#).is_err());
    }

    #[tokio::test]
    async fn auto_tag_sticker_image_uses_enabled_vision_model() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("data:image/png;base64,AAAA"));
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"{\"label\":\"委屈\",\"description\":\"眼泪汪汪求安慰，适合撒娇或被吐槽时发\"}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":12,"total_tokens":22}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let db = crate::test_support::test_db(2).await;
        let cfg = config(AIConfig::default());
        let pid = db
            .create_ai_provider(CreateAiProvider {
                name: "vision-mock",
                vendor: "openai",
                protocol: "openai_compatible",
                base_url: &format!("http://{addr}/v1"),
                api_key: Some("mock-key"),
                extra_headers: None,
            })
            .await
            .unwrap()
            .id;
        // 非视觉模型必须被跳过。
        let _text_only = db
            .create_ai_model(CreateAiModel {
                provider_id: pid,
                name: "text-only",
                model_id: "text-only-model",
                capability: ModelCapability::Chat,
                profile: nuono_app::model_catalog::ModelProfile {
                    supports_vision: false,
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        assert!(
            auto_tag_sticker_image(&db, &cfg, "data:image/png;base64,AAAA", "小菲比", &[])
                .await
                .is_err()
        );

        let profile = nuono_app::model_catalog::ModelProfile {
            supports_vision: true,
            ..Default::default()
        };
        db.create_ai_model(CreateAiModel {
            provider_id: pid,
            name: "vision-chat",
            model_id: "vision-chat-model",
            capability: ModelCapability::Chat,
            profile,
        })
        .await
        .unwrap();

        let suggestion = auto_tag_sticker_image(
            &db,
            &cfg,
            "data:image/png;base64,AAAA",
            "小菲比",
            &["开心".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(suggestion.label, "委屈");
        assert_eq!(
            suggestion.description,
            "眼泪汪汪求安慰，适合撒娇或被吐槽时发"
        );
        server.await.unwrap();
        db.shutdown().await.unwrap();
    }
}
