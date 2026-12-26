//! 按聊天平台分流的 AI 输出投递策略配置（完整回复、原生流式、分段发送、引用原消息、平台 Markdown）及流式输出进度快照。
use std::collections::BTreeMap;

use super::AgentContext;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Deserializer, Serialize};

/// 外接聊天平台私聊触发 AI 回复的方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivateTriggerMode {
    /// 私聊任意消息直接触发 AI 回复。
    #[default]
    Always,
    /// 仅当消息带 `/ai ` 前缀或命中角色触发关键词时才回复（不打扰其他插件指令）。
    TriggerOnly,
    /// 关闭该平台的私聊 AI 自动回复（Web 平台与群聊不受影响）。
    Off,
}

/// 平台或单次回复的引用原消息策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteReplyMode {
    /// 智能自动：根据发消息瞬间的实时会话活跃度、回复耗时与私聊/群聊语境决定是否引用。
    #[default]
    Auto,
    /// 回复时始终附带原消息引用条。
    Always,
    /// 直接发送纯回复（QQ 官机受协议限制仍保留关联）。
    Never,
}

impl QuoteReplyMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

impl<'de> Deserialize<'de> for QuoteReplyMode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = QuoteReplyMode;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("auto / always / never 或布尔值")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                v: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(if v {
                    QuoteReplyMode::Always
                } else {
                    QuoteReplyMode::Never
                })
            }
            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<Self::Value, E> {
                match v.trim().to_ascii_lowercase().as_str() {
                    "auto" | "smart" => Ok(QuoteReplyMode::Auto),
                    "always" | "true" => Ok(QuoteReplyMode::Always),
                    "never" | "false" => Ok(QuoteReplyMode::Never),
                    other => Err(E::custom(format!("无效的引用回复策略：{other}"))),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// 单次流式模型请求可发布的累计文本上限。
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// 宿主如何呈现仅回复的 Agent 答案。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// 等完整答案就绪后一次性发送。
    #[default]
    Complete,
    /// 优先使用平台原生流式（如 QQ 官方私聊）；不支持的会话自动退回完整投递。
    Native,
    /// 将连续文本分段作为多条消息发送。
    Segmented,
}

fn default_interval_ms() -> u64 {
    1000
}

fn default_segment_chars() -> usize {
    400
}

/// 默认连发消息合并防抖窗口（毫秒）；0 表示立即响应不合并。
pub const DEFAULT_DEBOUNCE_MS: u64 = 1500;
/// 连发消息合并防抖窗口上限（毫秒）。
pub const MAX_DEBOUNCE_MS: u64 = 5_000;

fn default_debounce_ms() -> u64 {
    DEFAULT_DEBOUNCE_MS
}

fn default_quote_reply() -> QuoteReplyMode {
    QuoteReplyMode::Auto
}

/// 规整平台标识，兼容适配器商店标识与运行时平台名的写法差异。
pub fn normalize_platform_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "one_bot" | "one-bot" | "onebotv11" | "onebot_v11" | "onebot-v11" | "onebot11" => {
            "onebot".to_string()
        }
        "qq-official" | "qqofficial" => "qq_official".to_string(),
        _ => trimmed,
    }
}

/// 投递时序与所选模型及其凭据无关。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputPolicy {
    /// 请求的呈现方式；默认完整投递。
    pub mode: OutputMode,
    /// 原生更新或文本分段之间的间隔（毫秒）。
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    /// 单个文本分段的 Unicode 标量值上限。
    #[serde(default = "default_segment_chars")]
    pub segment_chars: usize,
    /// 同人连发消息合并防抖窗口（毫秒；0 表示关闭防抖立即响应）。
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
}
impl Default for OutputPolicy {
    fn default() -> Self {
        Self {
            mode: OutputMode::Complete,
            interval_ms: default_interval_ms(),
            segment_chars: default_segment_chars(),
            debounce_ms: default_debounce_ms(),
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
        if self.debounce_ms > MAX_DEBOUNCE_MS {
            return Err(NuonoError::ConfigValidation(
                "连发合并防抖窗口须为 0–5000 毫秒".into(),
            ));
        }
        Ok(())
    }
}

/// 单个聊天平台的独立回复协议与投递配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformDeliveryPolicy {
    /// 该平台默认（群聊/通用）回复方式。
    pub mode: OutputMode,
    /// 私聊回复方式覆盖（留空时沿用 `mode`；QQ 官方私聊可设为 `native` 开启原生流式）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_mode: Option<OutputMode>,
    /// 该平台默认回复时的引用策略（智能自动 / 始终引用 / 直接发送；QQ 官方受协议限制始终关联）。
    #[serde(default = "default_quote_reply")]
    pub quote_reply: QuoteReplyMode,
    /// 外接平台私聊触发 AI 回复的方式（默认直接回复，可设为仅 `/ai` 或唤醒词，或关闭私聊）。
    #[serde(default)]
    pub private_trigger: PrivateTriggerMode,
    /// 是否以平台原生 Markdown 发送 AI 回复（当前 QQ 官方支持；不开启时按纯文本发送）。
    #[serde(default)]
    pub markdown_enabled: bool,
    /// 原生流式刷新或文本分段之间的间隔（毫秒）。
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    /// 分段模式下单段最大字符数。
    #[serde(default = "default_segment_chars")]
    pub segment_chars: usize,
    /// 同人连发消息合并防抖窗口（毫秒；0 表示关闭防抖立即响应）。
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
}

impl Default for PlatformDeliveryPolicy {
    fn default() -> Self {
        Self {
            mode: OutputMode::Complete,
            private_mode: None,
            quote_reply: default_quote_reply(),
            private_trigger: PrivateTriggerMode::default(),
            markdown_enabled: false,
            interval_ms: default_interval_ms(),
            segment_chars: default_segment_chars(),
            debounce_ms: default_debounce_ms(),
        }
    }
}

impl PlatformDeliveryPolicy {
    pub fn validate(&self) -> Result<()> {
        if !(300..=10_000).contains(&self.interval_ms) || !(80..=2000).contains(&self.segment_chars)
        {
            return Err(NuonoError::ConfigValidation(
                "平台输出间隔须为 300–10000 毫秒，每段须为 80–2000 字符".into(),
            ));
        }
        if self.debounce_ms > MAX_DEBOUNCE_MS {
            return Err(NuonoError::ConfigValidation(
                "平台连发合并防抖窗口须为 0–5000 毫秒".into(),
            ));
        }
        Ok(())
    }
}

/// 解析平台配置与角色覆盖后得到的最终单次回复投递方案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDelivery {
    pub policy: OutputPolicy,
    pub quote_reply: QuoteReplyMode,
    pub markdown_enabled: bool,
}

/// 按聊天平台分流的 AI 输出与协议配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    /// 未单独配置的新接入平台使用的兜底投递参数。
    pub default: OutputPolicy,
    /// 按规范化平台名（`onebot`、`qq_official` 等）分流的独立投递与协议配置。
    #[serde(default)]
    pub platforms: BTreeMap<String, PlatformDeliveryPolicy>,
}

impl OutputSettings {
    fn find_platform(&self, platform: &str) -> Option<&PlatformDeliveryPolicy> {
        let key = normalize_platform_key(platform);
        if key.is_empty() {
            return None;
        }
        self.platforms.get(&key).or_else(|| {
            self.platforms
                .iter()
                .find(|(k, _)| normalize_platform_key(k) == key)
                .map(|(_, v)| v)
        })
    }

    /// 查询指定平台的默认引用原消息策略（未单独配置时默认智能自动；QQ 官方受协议限制始终关联）。
    pub fn default_quote_reply(&self, platform: &str) -> QuoteReplyMode {
        if normalize_platform_key(platform) == "qq_official" {
            return QuoteReplyMode::Always;
        }
        self.find_platform(platform)
            .map_or(QuoteReplyMode::Auto, |policy| policy.quote_reply)
    }

    /// 查询指定外接平台的私聊触发方式（未单独配置时默认直接回复）。
    pub fn private_trigger_mode(&self, platform: &str) -> PrivateTriggerMode {
        self.find_platform(platform)
            .map_or(PrivateTriggerMode::Always, |policy| policy.private_trigger)
    }

    /// 结合当前会话所属平台、私聊/群聊类型以及生效角色卡，解析最终投递方案：
    /// 平台层决定物理能力（原生流式、Markdown、平台默认引用），角色层覆盖说话节奏与引用偏好。
    pub fn resolve_delivery(&self, ctx: &AgentContext) -> ResolvedDelivery {
        let platform_raw = ctx
            .native
            .as_ref()
            .map(|native| native.bot.platform().as_str())
            .unwrap_or(ctx.platform.as_str());
        let platform = normalize_platform_key(platform_raw);
        let is_private = !matches!(ctx.message_type.as_str(), "group" | "channel");

        let (mut mode, interval_ms, segment_chars, debounce_ms, platform_quote, platform_markdown) =
            if let Some(plat) = self.find_platform(&platform) {
                let base_mode = if is_private {
                    plat.private_mode.unwrap_or(plat.mode)
                } else {
                    plat.mode
                };
                (
                    base_mode,
                    plat.interval_ms,
                    plat.segment_chars,
                    plat.debounce_ms,
                    plat.quote_reply,
                    plat.markdown_enabled,
                )
            } else {
                (
                    self.default.mode,
                    self.default.interval_ms,
                    self.default.segment_chars,
                    self.default.debounce_ms,
                    QuoteReplyMode::Auto,
                    false,
                )
            };

        if let Some(persona) = ctx.persona.as_ref() {
            mode = persona.output_mode.resolve(mode);
        }

        // 仅 QQ 官方私聊支持原生流式，其余场景自动退回完整回复。
        if mode == OutputMode::Native && !(platform == "qq_official" && is_private) {
            mode = OutputMode::Complete;
        }

        let is_qq_official = platform == "qq_official";
        let quote_reply = if is_qq_official {
            QuoteReplyMode::Always
        } else {
            ctx.persona
                .as_ref()
                .map_or(platform_quote, |p| p.quote_reply.resolve(platform_quote))
        };
        let markdown_enabled = is_qq_official && platform_markdown;

        ResolvedDelivery {
            policy: OutputPolicy {
                mode,
                interval_ms,
                segment_chars,
                debounce_ms,
            },
            quote_reply,
            markdown_enabled,
        }
    }

    /// 兼容获取纯输出时序策略。
    pub fn resolve(&self, ctx: &AgentContext) -> OutputPolicy {
        self.resolve_delivery(ctx).policy
    }

    /// 校验兜底与所有平台独立输出策略边界。
    ///
    /// # Errors
    /// 拒绝空平台名或越界的发送间隔与分段长度设置。
    pub fn validate(&self) -> Result<()> {
        self.default.validate()?;
        for (platform, policy) in &self.platforms {
            let key = normalize_platform_key(platform);
            if key.is_empty() || key.len() > 64 || key.contains('\0') {
                return Err(NuonoError::ConfigValidation(
                    "平台输出配置包含无效平台标识".into(),
                ));
            }
            policy.validate()?;
        }
        Ok(())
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
        PersonaRecord, PersonaScope,
    };

    fn sample_persona(
        output_mode: PersonaOutputMode,
        quote_reply: PersonaQuoteReply,
    ) -> PersonaRecord {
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
            capability_tier: PersonaCapabilityTier::FollowGlobal,
            output_mode,
            quote_reply,
            expression_style: PersonaExpressionStyle::FollowGlobal,
            max_output_tokens: None,
            run_max_tokens: None,
            quota_day_tokens: None,
            quota_month_tokens: None,
            quota_exceeded_reply: None,
            error_reply: None,
            stickers: Vec::new(),
            lorebook: Vec::new(),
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
            serde_json::json!({"debounce_ms":5001}),
        ] {
            assert!(
                serde_json::from_value::<OutputPolicy>(value)
                    .and_then(|policy| policy.validate().map_err(serde::de::Error::custom))
                    .is_err()
            );
        }
    }

    #[test]
    fn platform_policies_isolate_onebot_and_qq_official_while_persona_overrides_rhythm() {
        let mut settings = OutputSettings::default();
        settings.platforms.insert(
            "onebot".into(),
            PlatformDeliveryPolicy {
                mode: OutputMode::Complete,
                private_mode: None,
                quote_reply: QuoteReplyMode::Never,
                private_trigger: PrivateTriggerMode::TriggerOnly,
                markdown_enabled: true, // OneBot 不支持原生 MD，解析时必须保持关闭。
                interval_ms: 800,
                segment_chars: 260,
                debounce_ms: 2000,
            },
        );
        settings.platforms.insert(
            "qq_official".into(),
            PlatformDeliveryPolicy {
                mode: OutputMode::Complete,
                private_mode: Some(OutputMode::Native),
                quote_reply: QuoteReplyMode::Never, // QQ 官方受协议限制始终关联。
                private_trigger: PrivateTriggerMode::Always,
                markdown_enabled: true,
                interval_ms: 600,
                segment_chars: 400,
                debounce_ms: 0,
            },
        );
        settings.validate().unwrap();

        // OneBot 群聊：平台默认完整回复、不引用、不发 MD；角色可覆盖为分段连发与智能自动。
        let mut onebot_group = AgentContext::from_runtime_event(
            1,
            &serde_json::json!({"post_type":"message","message_type":"group","group_id":10,"user_id":2,"message":"hi"}),
        )
        .unwrap();
        onebot_group.platform = "onebot".into();
        let d1 = settings.resolve_delivery(&onebot_group);
        assert_eq!(d1.policy.mode, OutputMode::Complete);
        assert_eq!(d1.policy.interval_ms, 800);
        assert_eq!(d1.policy.debounce_ms, 2000);
        assert_eq!(d1.quote_reply, QuoteReplyMode::Never);
        assert!(!d1.markdown_enabled);

        onebot_group.persona = Some(sample_persona(
            PersonaOutputMode::Segmented,
            PersonaQuoteReply::Auto,
        ));
        let d2 = settings.resolve_delivery(&onebot_group);
        assert_eq!(d2.policy.mode, OutputMode::Segmented);
        assert_eq!(d2.quote_reply, QuoteReplyMode::Auto);
        assert!(!d2.markdown_enabled);

        // QQ 官方私聊：角色跟随平台默认时走原生流式 + MD + 始终关联。
        let mut qq_dm = AgentContext::from_runtime_event(
            1,
            &serde_json::json!({"post_type":"message","message_type":"private","user_id":2,"message":"hi"}),
        )
        .unwrap();
        qq_dm.platform = "qq_official".into();
        qq_dm.persona = Some(sample_persona(
            PersonaOutputMode::FollowGlobal,
            PersonaQuoteReply::Never,
        ));
        let d3 = settings.resolve_delivery(&qq_dm);
        assert_eq!(d3.policy.mode, OutputMode::Native);
        assert_eq!(d3.policy.interval_ms, 600);
        assert_eq!(d3.policy.debounce_ms, 0);
        assert_eq!(d3.quote_reply, QuoteReplyMode::Always);
        assert!(d3.markdown_enabled);

        // QQ 官方群聊：不走私聊原生流式，按群聊模式完整发送 + MD。
        let mut qq_group = onebot_group;
        qq_group.platform = "qq_official".into();
        qq_group.persona = Some(sample_persona(
            PersonaOutputMode::FollowGlobal,
            PersonaQuoteReply::Never,
        ));
        let d4 = settings.resolve_delivery(&qq_group);
        assert_eq!(d4.policy.mode, OutputMode::Complete);
        assert_eq!(d4.quote_reply, QuoteReplyMode::Always);
        assert!(d4.markdown_enabled);
        assert_eq!(
            settings.private_trigger_mode("one_bot"),
            PrivateTriggerMode::TriggerOnly
        );
        assert_eq!(
            settings.private_trigger_mode("qq_official"),
            PrivateTriggerMode::Always
        );
        assert_eq!(
            settings.private_trigger_mode("telegram"),
            PrivateTriggerMode::Always
        );
    }

    #[test]
    fn private_trigger_mode_defaults_to_always_and_roundtrips_json() {
        let parsed: PlatformDeliveryPolicy =
            serde_json::from_str(r#"{"mode":"complete"}"#).unwrap();
        assert_eq!(parsed.private_trigger, PrivateTriggerMode::Always);

        for mode in [
            PrivateTriggerMode::Always,
            PrivateTriggerMode::TriggerOnly,
            PrivateTriggerMode::Off,
        ] {
            let raw = serde_json::to_string(&mode).unwrap();
            let decoded: PrivateTriggerMode = serde_json::from_str(&raw).unwrap();
            assert_eq!(decoded, mode);
        }
    }
}
