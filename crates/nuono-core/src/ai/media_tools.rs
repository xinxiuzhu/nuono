//! 将文生图能力装配为内置 Agent 工具（`media.generate_image`），生成图片后落盘到受控媒体缓存目录，
//! 供 QQ 平台直接发图及 Web 平台对话气泡内联渲染。

use crate::{
    config::ConfigManager,
    core::paths::Paths,
    db::Database,
    error::{NuonoError, Result},
};
use nuono_ai::{
    image_gen::{
        ImageGenPort, ImageGenRequest, MAX_GENERATED_IMAGE_BYTES, MAX_REFERENCE_IMAGES,
        ReferenceImage,
    },
    tts::{MAX_GENERATED_AUDIO_BYTES, TtsPort, TtsRequest},
};
use nuono_app::agent::{
    AgentContext,
    tool::{
        AgentTool, AgentToolContext, ToolParameter, ToolParameterType, ToolRegistry, ToolRiskLevel,
        ToolScheduling,
    },
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

const MAX_CACHED_MEDIA_FILES: usize = 200;
const MAX_CACHED_MEDIA_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

pub(crate) fn register(registry: &ToolRegistry, db: Database, config: Arc<ConfigManager>) {
    let image_tool = GenerateImageTool {
        config: config.clone(),
        generator: crate::ai::image_generator::for_agent(db.clone()),
    };
    if registry.get(image_tool.name()).is_none()
        && let Err(error) = registry.register(image_tool)
    {
        tracing::error!(%error, "内置文生图工具注册失败");
    }
    let speak_tool = SpeakTool {
        config,
        synthesizer: crate::ai::tts_synthesizer::for_agent(db),
    };
    if registry.get(speak_tool.name()).is_none()
        && let Err(error) = registry.register(speak_tool)
    {
        tracing::error!(%error, "内置语音合成工具注册失败");
    }
}

struct GenerateImageTool {
    config: Arc<ConfigManager>,
    generator: Arc<dyn ImageGenPort>,
}

fn optional_str(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn write_generated_media(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<()> {
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Err(NuonoError::Validation(
            "生成媒体文件大小超出允许范围".into(),
        ));
    }
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|error| NuonoError::Internal(format!("创建生成媒体目录失败：{error}")))?;
    let tmp = dir.join(format!(".{filename}.tmp"));
    let final_path = dir.join(filename);
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|error| NuonoError::Internal(format!("写入生成媒体失败：{error}")))?;
    if let Err(error) = tokio::fs::rename(&tmp, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(NuonoError::Internal(format!("提交生成媒体失败：{error}")));
    }
    Ok(())
}

/// 清理超过 7 天或超出数量上限的旧生成图片，防止缓存目录无限增长。
async fn prune_generated_media_dir(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let now = SystemTime::now();
    let mut files = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > MAX_CACHED_MEDIA_AGE)
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
            continue;
        }
        files.push((modified, entry.path()));
    }
    if files.len() > MAX_CACHED_MEDIA_FILES {
        files.sort_by_key(|(modified, _)| *modified);
        let remove_count = files.len() - MAX_CACHED_MEDIA_FILES;
        for (_, path) in files.into_iter().take(remove_count) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

#[async_trait::async_trait]
impl AgentTool for GenerateImageTool {
    fn name(&self) -> &str {
        "media.generate_image"
    }

    fn description(&self) -> &str {
        "Generate or edit an image using the configured image generation model. Supports both text-to-image and image-to-image (set use_reference_images=true to edit/restyle image(s) attached to the current or quoted user message). The generated image is automatically sent to the user in QQ or Web chat."
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(90)
    }

    fn scheduling(&self, _: &AgentContext, _: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([])
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "prompt".into(),
                description: "Detailed visual description of the image to generate.".into(),
                parameter_type: ToolParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "size".into(),
                description: "Optional image resolution for OpenAI-compatible models, e.g. 1024x1024, 1536x1024, 1024x1536.".into(),
                parameter_type: ToolParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "aspect_ratio".into(),
                description: "Optional aspect ratio for Gemini/Imagen models, e.g. 1:1, 16:9, 9:16.".into(),
                parameter_type: ToolParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "quality".into(),
                description: "Optional quality hint such as standard, hd, low, medium, or high.".into(),
                parameter_type: ToolParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "use_reference_images".into(),
                description: "Set true for image-to-image / image editing / style transfer using the image(s) from the current message or quoted reply.".into(),
                parameter_type: ToolParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "reference_image_index".into(),
                description: "Optional 0-based index of a specific reference image from the current/quoted message (implies use_reference_images=true).".into(),
                parameter_type: ToolParameterType::Integer,
                required: false,
            },
        ]
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let model_id = self
            .config
            .snapshot()
            .await
            .ai
            .image_gen_model_id
            .ok_or_else(|| {
                NuonoError::ConfigValidation(
                    "尚未配置默认图像生成模型，请先前往「默认模型与路由」绑定图像生成模型".into(),
                )
            })?;
        let prompt = optional_str(&input, "prompt")
            .ok_or_else(|| NuonoError::Validation("缺少画图提示词 prompt".into()))?;
        let ref_index = input
            .get("reference_image_index")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let use_refs = input
            .get("use_reference_images")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ref_index.is_some();

        let mut reference_images = Vec::new();
        if use_refs {
            let mut sources = Vec::new();
            for url in &ctx.agent.images {
                if !sources.iter().any(|existing| existing == url) {
                    sources.push(url.clone());
                }
            }
            if let Some(snapshot) = &ctx.agent.reply_to_snapshot {
                for url in &snapshot.images {
                    if !sources.iter().any(|existing| existing == url) {
                        sources.push(url.clone());
                    }
                }
            }
            if sources.is_empty() {
                return Err(NuonoError::Validation(
                    "当前消息及引用消息中没有可用的参考图片，请先发送或引用一张图片再进行图生图"
                        .into(),
                ));
            }
            let selected: Vec<String> = match ref_index {
                Some(idx) => {
                    let chosen = sources.get(idx).cloned().ok_or_else(|| {
                        NuonoError::Validation(format!(
                            "参考图序号 {idx} 超出范围（当前共 {} 张参考图）",
                            sources.len()
                        ))
                    })?;
                    vec![chosen]
                }
                None => sources.into_iter().take(MAX_REFERENCE_IMAGES).collect(),
            };
            for source in selected {
                let (mime_type, bytes) = crate::ai::image_inline::fetch_image_bytes(&source)
                    .await
                    .map_err(|reason| NuonoError::Http(format!("获取参考图片失败：{reason}")))?;
                reference_images.push(ReferenceImage { mime_type, bytes });
            }
        }

        let mode = if reference_images.is_empty() {
            "text_to_image"
        } else {
            "image_to_image"
        };
        let request = ImageGenRequest {
            prompt,
            size: optional_str(&input, "size"),
            aspect_ratio: optional_str(&input, "aspect_ratio"),
            quality: optional_str(&input, "quality"),
            reference_images,
        };
        let image = self.generator.generate(model_id, &request).await?;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let filename = if ctx.agent.account_chat.is_some() && ctx.agent.user_id > 0 {
            format!("u{}_{}.{}", ctx.agent.user_id, unique, image.extension)
        } else {
            format!("img_{}.{}", unique, image.extension)
        };
        let dir = Paths::root().generated_media();
        write_generated_media(&dir, &filename, &image.bytes, MAX_GENERATED_IMAGE_BYTES).await?;
        prune_generated_media_dir(&dir).await;
        Ok(json!({
            "mode": mode,
            "media_filename": filename,
            "media_url": format!("/api/assistant/generated-media/{filename}"),
            "mime_type": image.mime_type,
            "bytes": image.bytes.len(),
            "revised_prompt": image.revised_prompt,
            "instruction": "图片已生成并会自动随本次回复发送给用户，请用简洁自然的文字说明即可，不要重复捏造外部链接。"
        }))
    }
}

struct SpeakTool {
    config: Arc<ConfigManager>,
    synthesizer: Arc<dyn TtsPort>,
}

#[async_trait::async_trait]
impl AgentTool for SpeakTool {
    fn name(&self) -> &str {
        "media.speak"
    }

    fn description(&self) -> &str {
        "Synthesize short spoken text into a voice message using the configured TTS model and send it to the user in QQ or Web chat. Use on demand when the user asks for a voice reply / reading aloud, or when a brief spoken reply genuinely fits."
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(75)
    }

    fn scheduling(&self, _: &AgentContext, _: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([])
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "text".into(),
                description: "The spoken text to synthesize into audio (keep concise and natural for speech, max 2000 characters).".into(),
                parameter_type: ToolParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "voice".into(),
                description: "Optional voice ID override. Leave empty to use the active persona's configured voice_id or default voice.".into(),
                parameter_type: ToolParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "speed".into(),
                description: "Optional speaking speed between 0.25 and 4.0 (default 1.0).".into(),
                parameter_type: ToolParameterType::Number,
                required: false,
            },
            ToolParameter {
                name: "instructions".into(),
                description: "Optional tone or delivery style hint for expressive TTS models (e.g. warm, cheerful, calm).".into(),
                parameter_type: ToolParameterType::String,
                required: false,
            },
        ]
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let model_id = self
            .config
            .snapshot()
            .await
            .ai
            .tts_model_id
            .ok_or_else(|| {
                NuonoError::ConfigValidation(
                    "尚未配置默认语音合成（TTS）模型，请先前往「默认模型与路由」绑定 TTS 模型"
                        .into(),
                )
            })?;
        let text = optional_str(&input, "text")
            .ok_or_else(|| NuonoError::Validation("缺少需要合成语音的文本 text".into()))?;
        let persona_voice = ctx
            .agent
            .persona
            .as_ref()
            .and_then(|persona| persona.voice_id.as_deref())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let voice = optional_str(&input, "voice").or(persona_voice);
        let speed = input
            .get("speed")
            .and_then(Value::as_f64)
            .map(|value| value as f32);
        let request = TtsRequest {
            input: text,
            voice: voice.clone(),
            response_format: Some("mp3".to_string()),
            speed,
            instructions: optional_str(&input, "instructions"),
        };
        let audio = self.synthesizer.synthesize(model_id, &request).await?;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let filename = if ctx.agent.account_chat.is_some() && ctx.agent.user_id > 0 {
            format!("u{}_{}.{}", ctx.agent.user_id, unique, audio.extension)
        } else {
            format!("tts_{}.{}", unique, audio.extension)
        };
        let dir = Paths::root().generated_media();
        write_generated_media(&dir, &filename, &audio.bytes, MAX_GENERATED_AUDIO_BYTES).await?;
        prune_generated_media_dir(&dir).await;
        Ok(json!({
            "audio_filename": filename,
            "audio_url": format!("/api/assistant/generated-media/{filename}"),
            "mime_type": audio.mime_type,
            "voice": voice.unwrap_or_else(|| nuono_ai::tts::DEFAULT_TTS_VOICE.to_string()),
            "bytes": audio.bytes.len(),
            "instruction": "语音已合成并会自动随本次回复发送给用户，如需附带简短文字说明请保持精炼，不要重复捏造音频链接。"
        }))
    }
}
