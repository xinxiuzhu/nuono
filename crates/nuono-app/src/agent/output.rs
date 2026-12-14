//! AI 回复的输出投递策略配置（完整发送、原生流式、分段发送）及流式输出进度快照。
use super::AgentContext;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

/// 单次流式模型请求可发布的累计文本上限。
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// 宿主如何呈现仅回复的 Agent 答案。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// 等完整答案就绪后一次性发送。
    #[default]
    Complete,
    /// 优先使用原生流式；不支持的会话退回完整投递。
    Native,
    /// 将连续文本分段作为多条消息发送。
    Segmented,
}

/// 投递时序与所选模型及其凭据无关。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputPolicy {
    /// 请求的呈现方式；默认完整投递。
    pub mode: OutputMode,
    /// 原生更新或文本分段之间的间隔（毫秒）。
    pub interval_ms: u64,
    /// 单个文本分段的 Unicode 标量值上限。
    pub segment_chars: usize,
}
impl Default for OutputPolicy {
    fn default() -> Self {
        Self {
            mode: OutputMode::Complete,
            interval_ms: 1000,
            segment_chars: 400,
        }
    }
}
impl OutputPolicy {
    /// 校验支持的时序与分段大小边界。
    ///
    /// # Errors
    /// 越界时返回配置错误。
    pub fn validate(&self) -> Result<()> {
        if !(300..=10_000).contains(&self.interval_ms) || !(80..=2000).contains(&self.segment_chars)
        {
            return Err(NuonoError::ConfigValidation(
                "AI 输出间隔须为 300–10000 毫秒，每段须为 80–2000 字符".into(),
            ));
        }
        Ok(())
    }
}

/// 全局默认输出策略；角色卡自身显式指定回复方式时优先于全局默认。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    /// 当角色未单独指定（选择「跟随全局」）时使用的默认回复策略。
    pub default: OutputPolicy,
}
impl OutputSettings {
    /// 结合当前上下文关联的角色卡解析最终回复方式（角色显式设置优先于全局默认）。
    pub fn resolve(&self, ctx: &AgentContext) -> OutputPolicy {
        let mut policy = self.default.clone();
        if let Some(persona) = ctx.persona.as_ref() {
            policy.mode = persona.output_mode.resolve(policy.mode);
        }
        policy
    }

    /// 校验全局默认输出策略边界。
    ///
    /// # Errors
    /// 拒绝越界的发送间隔与分段长度设置。
    pub fn validate(&self) -> Result<()> {
        self.default.validate()
    }
}

/// 流式输出进度快照（通过 `watch` 通道仅保留最新累计文本与工具状态，不逐 token 排队；
/// `complete` 仅代表模型生成完毕，不代表平台已投递成功）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputProgress {
    /// 截至目前已生成的累计文本（不超过 `MAX_OUTPUT_BYTES`），便于接收方直接合并中间更新。
    pub content: String,
    /// 当前正在执行的只读/联网工具列表（用于网页端实时展示检索或工具调用进度）。
    pub active_tools: Vec<String>,
    /// 提供方已成功结束；投递仍由宿主负责。
    pub complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::{
        PersonaCapabilityTier, PersonaExpressionStyle, PersonaOutputMode, PersonaQuoteReply,
        PersonaRecord, PersonaReplyLength, PersonaScope,
    };

    fn sample_persona(output_mode: PersonaOutputMode) -> PersonaRecord {
        PersonaRecord {
            id: "persona-output-test".into(),
            name: "测试角色".into(),
            description: String::new(),
            system_prompt: String::new(),
            enabled: true,
            avatar_filename: None,
            portrait_filename: None,
            reference_audio_filename: None,
            reference_text: String::new(),
            language: "zh".into(),
            tts_provider: None,
            voice_id: None,
            scope: PersonaScope::Global,
            trigger_keywords: Vec::new(),
            poke_enabled: false,
            capability_tier: PersonaCapabilityTier::FollowGlobal,
            reply_length: PersonaReplyLength::Balanced,
            output_mode,
            quote_reply: PersonaQuoteReply::FollowGlobal,
            expression_style: PersonaExpressionStyle::FollowGlobal,
            stickers: Vec::new(),
            revision: 1,
            updated_at: String::new(),
        }
    }

    #[test]
    fn empty_config_defaults_to_complete_and_invalid_modes_are_rejected() {
        let settings: OutputSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.default.mode, OutputMode::Complete);
        settings.validate().unwrap();
        for value in [
            serde_json::json!({"mode":"typo"}),
            serde_json::json!({"interval_ms":299}),
            serde_json::json!({"segment_chars":0}),
        ] {
            assert!(
                serde_json::from_value::<OutputPolicy>(value)
                    .and_then(|policy| policy.validate().map_err(serde::de::Error::custom))
                    .is_err()
            );
        }
    }

    #[test]
    fn persona_output_mode_overrides_global_default_while_preserving_timing() {
        let mut ctx = AgentContext::from_runtime_event(
            1,
            &serde_json::json!({"post_type":"message","user_id":2,"message":"hi"}),
        )
        .unwrap();
        let settings = OutputSettings {
            default: OutputPolicy {
                mode: OutputMode::Complete,
                interval_ms: 800,
                segment_chars: 260,
            },
        };
        settings.validate().unwrap();
        assert_eq!(settings.resolve(&ctx).mode, OutputMode::Complete);

        ctx.persona = Some(sample_persona(PersonaOutputMode::Segmented));
        let resolved = settings.resolve(&ctx);
        assert_eq!(resolved.mode, OutputMode::Segmented);
        assert_eq!(resolved.interval_ms, 800);
        assert_eq!(resolved.segment_chars, 260);

        ctx.persona = Some(sample_persona(PersonaOutputMode::FollowGlobal));
        assert_eq!(settings.resolve(&ctx).mode, OutputMode::Complete);
    }
}
