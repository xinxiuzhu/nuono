//! AI 角色卡定义、群/频道会话精确绑定以及 TTS 语音合成抽象接口。
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 角色卡生效范围：控制仅作用于指定群聊，还是作为全局群聊或私聊的兜底角色。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaScope {
    /// 仅对「群组分配」里明确勾选的群聊生效。
    #[default]
    AssignedGroups,
    /// 作为所有未单独绑定角色的群聊兜底角色。
    AllGroups,
    /// 作为所有聊天软件私聊的默认角色。
    AllPrivate,
    /// 同时兜底所有未单独绑定角色的群聊与所有聊天软件私聊。
    Global,
}

impl PersonaScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AssignedGroups => "assigned_groups",
            Self::AllGroups => "all_groups",
            Self::AllPrivate => "all_private",
            Self::Global => "global",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "all_groups" => Self::AllGroups,
            "all_private" => Self::AllPrivate,
            "global" => Self::Global,
            _ => Self::AssignedGroups,
        }
    }

    pub const fn covers_groups(self) -> bool {
        matches!(self, Self::AllGroups | Self::Global)
    }

    pub const fn covers_private(self) -> bool {
        matches!(self, Self::AllPrivate | Self::Global)
    }

    pub const fn without_groups(self) -> Self {
        match self {
            Self::Global => Self::AllPrivate,
            Self::AllGroups => Self::AssignedGroups,
            other => other,
        }
    }

    pub const fn without_private(self) -> Self {
        match self {
            Self::Global => Self::AllGroups,
            Self::AllPrivate => Self::AssignedGroups,
            other => other,
        }
    }
}

/// 首次初始化 AI 模块时自动创建的默认助手角色卡常量。
pub const DEFAULT_ASSISTANT_PERSONA_ID: &str = "00000000-0000-4000-8000-000000000001";
pub const DEFAULT_ASSISTANT_PERSONA_NAME: &str = "默认助手";
pub const DEFAULT_ASSISTANT_PERSONA_DESC: &str = "开箱即用的通用助手，未单独分配角色的会话默认使用";
pub const DEFAULT_ASSISTANT_PERSONA_PROMPT: &str =
    "回答简洁自然、友好真诚，优先给出明确结论；不确定的信息直接说明，不编造事实。";

/// 单角色可配置的工具能力档位（上限始终受全局工具权限约束）。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaCapabilityTier {
    /// 跟随全局工具权限配置。
    #[default]
    FollowGlobal,
    /// 纯聊天模式，不向模型暴露任何工具。
    ChatOnly,
    /// 常用只读与低风险工具（受全局权限上限约束）。
    LowRisk,
}

impl PersonaCapabilityTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowGlobal => "follow_global",
            Self::ChatOnly => "chat_only",
            Self::LowRisk => "low_risk",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "chat_only" => Self::ChatOnly,
            "low_risk" => Self::LowRisk,
            _ => Self::FollowGlobal,
        }
    }
}

/// 单角色回复节奏偏好，优先于所属平台的默认回复方式。
/// 平台原生流式属于平台协议能力，归「对话设置」按平台管理；角色只控制「跟随平台 / 一次性发完 / 分段连发」。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaOutputMode {
    /// 跟随所属平台的默认回复方式（例如 QQ 官机私聊走原生流式、OneBot 走平台默认）。
    #[default]
    FollowGlobal,
    /// 等待答案生成完毕后一次性完整发送。
    Complete,
    /// 将长回复拆分为多条消息逐段发送，贴近日常聊天节奏。
    Segmented,
}

impl PersonaOutputMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowGlobal => "follow_global",
            Self::Complete => "complete",
            Self::Segmented => "segmented",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "complete" => Self::Complete,
            "segmented" => Self::Segmented,
            _ => Self::FollowGlobal,
        }
    }

    pub const fn resolve(
        self,
        platform_default: crate::agent::output::OutputMode,
    ) -> crate::agent::output::OutputMode {
        match self {
            Self::FollowGlobal => platform_default,
            Self::Complete => crate::agent::output::OutputMode::Complete,
            Self::Segmented => crate::agent::output::OutputMode::Segmented,
        }
    }
}

/// 单角色回复时是否引用原消息的偏好，优先于平台默认设置。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaQuoteReply {
    /// 跟随平台默认引用原消息策略。
    #[default]
    FollowGlobal,
    /// 智能自动：按实时语境与回复耗时自动决定是否引用。
    Auto,
    /// 回复时始终附带原消息引用条。
    Always,
    /// 直接发送纯回复（QQ 官机受协议限制仍保留关联）。
    Never,
}

impl PersonaQuoteReply {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowGlobal => "follow_global",
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "auto" => Self::Auto,
            "always" => Self::Always,
            "never" => Self::Never,
            _ => Self::FollowGlobal,
        }
    }

    pub const fn resolve(
        self,
        global: crate::agent::output::QuoteReplyMode,
    ) -> crate::agent::output::QuoteReplyMode {
        use crate::agent::output::QuoteReplyMode;
        match self {
            Self::FollowGlobal => global,
            Self::Auto => QuoteReplyMode::Auto,
            Self::Always => QuoteReplyMode::Always,
            Self::Never => QuoteReplyMode::Never,
        }
    }
}

/// 单角色表达风格档位：控制模型采样发散度（Temperature），优先于全局默认温度。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaExpressionStyle {
    /// 跟随全局回答变化程度（Temperature）。
    #[default]
    FollowGlobal,
    /// 严谨稳定（Temperature = 0.3），适合客服、问答与技术助手。
    Precise,
    /// 自然平衡（Temperature = 0.7），兼顾稳定与自然语气。
    Balanced,
    /// 活泼发散（Temperature = 1.0），适合陪聊与轻松互动角色。
    Lively,
}

impl PersonaExpressionStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowGlobal => "follow_global",
            Self::Precise => "precise",
            Self::Balanced => "balanced",
            Self::Lively => "lively",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "precise" => Self::Precise,
            "balanced" => Self::Balanced,
            "lively" => Self::Lively,
            _ => Self::FollowGlobal,
        }
    }

    pub const fn resolve_temperature(self, global: f32) -> f32 {
        match self {
            Self::FollowGlobal => global,
            Self::Precise => 0.3,
            Self::Balanced => 0.7,
            Self::Lively => 1.0,
        }
    }
}

/// 单个角色最多允许配置的触发关键词数量。
pub const MAX_TRIGGER_KEYWORDS: usize = 20;

/// 角色专属表情包条目：绑定情绪标签、可选语境说明与托管图片文件名。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonaSticker {
    pub id: String,
    /// 简短情绪或梗标签；留空表示待打标（不会进入提示词，也不参与发送匹配）。
    pub label: String,
    /// 可选画面内容或适用语境说明（最多 80 个字符），帮助模型更准确地选图。
    #[serde(default)]
    pub description: String,
    pub filename: String,
}

impl PersonaSticker {
    /// 判断该表情包是否已完成打标（标签非空）。
    pub fn is_tagged(&self) -> bool {
        !self.label.trim().is_empty()
    }
}

/// 校验并规整表情包情绪标签（1～24 个字符，不含方括号与控制字符）。
pub fn validate_sticker_label(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 24
        || trimmed.contains(['\0', '\n', '\r', '[', ']', '【', '】'])
    {
        return Err(NuonoError::Validation(
            "情绪标签不能为空，不超过 24 个字符，且不能包含方括号或换行".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 校验可选表情包情绪标签：留空表示待打标，非空时复用标签规则。
pub fn validate_optional_sticker_label(raw: &str) -> Result<String> {
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    validate_sticker_label(raw)
}

/// 校验并规整表情包语境说明（可留空，最多 80 个字符，不含方括号与控制字符）。
pub fn validate_sticker_description(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().count() > 80 || trimmed.contains(['\0', '\n', '\r', '[', ']', '【', '】'])
    {
        return Err(NuonoError::Validation(
            "表情包说明不能超过 80 个字符，且不能包含方括号或换行".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 从模型回复文本中提取并剥离 `[sticker:标签]`（兼容全角 `【sticker:标签】`），
/// 无论标签是否存在都会彻底清除标记，避免原始标记泄漏给聊天用户。
pub fn extract_persona_sticker(
    text: &str,
    stickers: &[PersonaSticker],
) -> (String, Option<PersonaSticker>) {
    let mut cleaned = String::with_capacity(text.len());
    let mut rest = text;
    let mut matched_label: Option<String> = None;

    while let Some((open_idx, open_len, close_char)) = find_sticker_open(rest) {
        cleaned.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + open_len..];
        let Some(close_idx) = after_open.find(close_char) else {
            // 未闭合的括号保持原样，避免误删普通文本。
            cleaned.push_str(&rest[open_idx..]);
            rest = "";
            break;
        };
        let inner = after_open[..close_idx].trim();
        if let Some(label) = strip_sticker_prefix(inner) {
            if matched_label.is_none() && !label.is_empty() {
                matched_label = Some(label.to_owned());
            }
        } else {
            // 不是 sticker 标记，保留原方括号内容。
            cleaned
                .push_str(&rest[open_idx..open_idx + open_len + close_idx + close_char.len_utf8()]);
        }
        rest = &after_open[close_idx + close_char.len_utf8()..];
    }
    cleaned.push_str(rest);

    let chosen = matched_label.and_then(|label| {
        let lower = label.to_lowercase();
        let candidates: Vec<&PersonaSticker> = stickers
            .iter()
            .filter(|s| s.is_tagged() && s.label.trim().to_lowercase() == lower)
            .collect();
        if candidates.is_empty() {
            None
        } else if candidates.len() == 1 {
            Some(candidates[0].clone())
        } else {
            let idx = (rand::random::<u64>() as usize) % candidates.len();
            Some(candidates[idx].clone())
        }
    });

    (cleaned.trim().to_owned(), chosen)
}

/// 在流式输出阶段实时剥离已闭合的 `[sticker:...]` 标记，并暂缓尾部尚未闭合的标记前缀，
/// 防止中间片段将半截 `[sticker:` 标记推给聊天用户。
pub fn strip_sticker_tags_for_stream(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut rest = text;
    let mut stripped = false;

    while let Some((open_idx, open_len, close_char)) = find_sticker_open(rest) {
        cleaned.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + open_len..];
        let Some(close_idx) = after_open.find(close_char) else {
            if is_potential_sticker_tag_prefix(after_open) {
                stripped = true;
            } else {
                cleaned.push_str(&rest[open_idx..]);
            }
            rest = "";
            break;
        };
        let inner = after_open[..close_idx].trim();
        if strip_sticker_prefix(inner).is_some() {
            stripped = true;
        } else {
            cleaned
                .push_str(&rest[open_idx..open_idx + open_len + close_idx + close_char.len_utf8()]);
        }
        rest = &after_open[close_idx + close_char.len_utf8()..];
    }
    cleaned.push_str(rest);

    if stripped {
        cleaned.trim_end().to_owned()
    } else {
        cleaned
    }
}

fn is_potential_sticker_tag_prefix(after_open: &str) -> bool {
    let trimmed = after_open.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.len() < 7 {
        return trimmed.is_ascii() && "sticker".starts_with(&trimmed.to_ascii_lowercase());
    }
    if !trimmed.is_char_boundary(7) || !trimmed[..7].eq_ignore_ascii_case("sticker") {
        return false;
    }
    let tail = &trimmed[7..];
    tail.is_empty() || tail.starts_with(':') || tail.starts_with('：')
}

fn find_sticker_open(s: &str) -> Option<(usize, usize, char)> {
    let ascii = s.find('[').map(|i| (i, 1, ']'));
    let full = s.find('【').map(|i| (i, '【'.len_utf8(), '】'));
    match (ascii, full) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn strip_sticker_prefix(inner: &str) -> Option<&str> {
    let head = inner.get(..7)?;
    if !head.eq_ignore_ascii_case("sticker") {
        return None;
    }
    let rest = &inner[7..];
    rest.strip_prefix(':')
        .or_else(|| rest.strip_prefix('：'))
        .map(str::trim)
}

/// 规范化并校验触发关键词列表：去首尾空白、过滤空词、忽略大小写去重并限制上限。
pub fn normalize_trigger_keywords(keywords: &[String]) -> Result<Vec<String>> {
    let mut normalized = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in keywords {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > 64 || trimmed.contains('\0') {
            return Err(NuonoError::Validation(
                "触发关键词过长或包含无效字符".into(),
            ));
        }
        if seen.insert(trimmed.to_lowercase()) {
            if normalized.len() >= MAX_TRIGGER_KEYWORDS {
                return Err(NuonoError::Validation(format!(
                    "触发关键词最多配置 {MAX_TRIGGER_KEYWORDS} 个"
                )));
            }
            normalized.push(trimmed.to_owned());
        }
    }
    Ok(normalized)
}

/// 单个角色最多配置的设定词条（Lorebook）数量。
pub const MAX_LOREBOOK_ENTRIES: usize = 64;
/// 单条设定词条最多配置的触发关键词数量。
pub const MAX_LOREBOOK_KEYWORDS_PER_ENTRY: usize = 16;
/// 单条设定词条标题最大字节数。
pub const MAX_LOREBOOK_TITLE_BYTES: usize = 128;
/// 单条设定词条正文最大字节数。
pub const MAX_LOREBOOK_CONTENT_BYTES: usize = 1024;
/// 单轮对话按关键词命中的设定词条注入上限（仅注入到最后一条用户消息尾部，不伤前缀缓存）。
pub const MAX_LOREBOOK_PROMPT_HITS: usize = 3;
/// 单轮对话注入设定词条的总字符上限。
pub const MAX_LOREBOOK_PROMPT_CHARS: usize = 1200;

/// 角色轻量设定词条（Lorebook）：仅当当前消息命中关键词时才按需注入尾部上下文，零额外推理且不破坏前缀缓存。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersonaLoreEntry {
    /// 词条标题（便于后台识别，如「隐海修会」「群内黑话：抽卡歪了」）。
    #[serde(default)]
    pub title: String,
    /// 触发关键词列表（大小写不敏感子串匹配，命中任一即激活）。
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 命中后注入模型的简短世界观设定或群梗说明。
    #[serde(default)]
    pub content: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

/// 规范化并校验角色设定词条列表：裁剪空白、关键词去重、拦截空正文与越界内容。
pub fn normalize_lorebook(entries: &[PersonaLoreEntry]) -> Result<Vec<PersonaLoreEntry>> {
    if entries.len() > MAX_LOREBOOK_ENTRIES {
        return Err(NuonoError::Validation(format!(
            "设定词条最多配置 {MAX_LOREBOOK_ENTRIES} 条"
        )));
    }
    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries {
        let title = entry.title.trim();
        let content = entry.content.trim();
        if title.len() > MAX_LOREBOOK_TITLE_BYTES || title.contains('\0') {
            return Err(NuonoError::Validation(
                "设定词条标题过长或包含无效字符".into(),
            ));
        }
        if content.is_empty()
            || content.len() > MAX_LOREBOOK_CONTENT_BYTES
            || content.contains('\0')
        {
            return Err(NuonoError::Validation(
                "设定词条内容为空、超过 1024 字节或包含无效字符".into(),
            ));
        }
        let mut keywords = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in &entry.keywords {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > 64 || trimmed.contains('\0') {
                return Err(NuonoError::Validation(
                    "设定词条触发词过长或包含无效字符".into(),
                ));
            }
            if seen.insert(trimmed.to_lowercase()) {
                if keywords.len() >= MAX_LOREBOOK_KEYWORDS_PER_ENTRY {
                    return Err(NuonoError::Validation(format!(
                        "单条设定词条最多配置 {MAX_LOREBOOK_KEYWORDS_PER_ENTRY} 个触发词"
                    )));
                }
                keywords.push(trimmed.to_owned());
            }
        }
        if keywords.is_empty() {
            return Err(NuonoError::Validation(
                "每条设定词条至少需要填写 1 个触发词".into(),
            ));
        }
        let effective_title = if title.is_empty() {
            keywords[0].clone()
        } else {
            title.to_owned()
        };
        normalized.push(PersonaLoreEntry {
            title: effective_title,
            keywords,
            content: content.to_owned(),
            enabled: entry.enabled,
        });
    }
    Ok(normalized)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonaRecord {
    pub id: String,
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub enabled: bool,
    pub avatar_filename: Option<String>,
    pub portrait_filename: Option<String>,
    pub reference_audio_filename: Option<String>,
    pub reference_text: String,
    pub language: String,
    pub tts_provider: Option<String>,
    pub voice_id: Option<String>,
    #[serde(default)]
    pub scope: PersonaScope,
    #[serde(default)]
    pub trigger_keywords: Vec<String>,
    #[serde(default)]
    pub capability_tier: PersonaCapabilityTier,
    #[serde(default)]
    pub output_mode: PersonaOutputMode,
    #[serde(default)]
    pub quote_reply: PersonaQuoteReply,
    #[serde(default)]
    pub expression_style: PersonaExpressionStyle,
    /// 角色单次输出 Token 上限（留空时沿用全局配置，且始终受全局上限封顶）。
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// 角色单次任务 Token 预算（留空时沿用全局配置，且始终受全局上限封顶）。
    #[serde(default)]
    pub run_max_tokens: Option<u64>,
    /// 角色每日 Token 配额上限（自然日 0 点重置；留空表示不限）。
    #[serde(default)]
    pub quota_day_tokens: Option<u64>,
    /// 角色每月 Token 配额上限（自然月 1 日重置；留空表示不限）。
    #[serde(default)]
    pub quota_month_tokens: Option<u64>,
    /// 额度用尽时的自定义回复文本（留空或 `None` 表示静默不回复）。
    #[serde(default)]
    pub quota_exceeded_reply: Option<String>,
    /// 模型调用失败或超时时的自定义回复文本（留空或 `None` 表示静默不回复，绝不向群聊泄露原始技术报错）。
    #[serde(default)]
    pub error_reply: Option<String>,
    #[serde(default)]
    pub stickers: Vec<PersonaSticker>,
    #[serde(default)]
    pub lorebook: Vec<PersonaLoreEntry>,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub revision: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersonaInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default)]
    pub reference_text: String,
    #[serde(default = "language_default")]
    pub language: String,
    #[serde(default)]
    pub tts_provider: Option<String>,
    #[serde(default)]
    pub voice_id: Option<String>,
    #[serde(default)]
    pub scope: PersonaScope,
    #[serde(default)]
    pub trigger_keywords: Vec<String>,
    #[serde(default)]
    pub capability_tier: PersonaCapabilityTier,
    #[serde(default)]
    pub output_mode: PersonaOutputMode,
    #[serde(default)]
    pub quote_reply: PersonaQuoteReply,
    #[serde(default)]
    pub expression_style: PersonaExpressionStyle,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub run_max_tokens: Option<u64>,
    #[serde(default)]
    pub quota_day_tokens: Option<u64>,
    #[serde(default)]
    pub quota_month_tokens: Option<u64>,
    #[serde(default)]
    pub quota_exceeded_reply: Option<String>,
    #[serde(default)]
    pub error_reply: Option<String>,
    #[serde(default)]
    pub lorebook: Vec<PersonaLoreEntry>,
}
fn enabled_default() -> bool {
    true
}
fn language_default() -> String {
    "zh".into()
}
impl Default for PersonaInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            system_prompt: String::new(),
            enabled: true,
            reference_text: String::new(),
            language: language_default(),
            tts_provider: None,
            voice_id: None,
            scope: PersonaScope::AssignedGroups,
            trigger_keywords: Vec::new(),
            capability_tier: PersonaCapabilityTier::FollowGlobal,
            output_mode: PersonaOutputMode::FollowGlobal,
            quote_reply: PersonaQuoteReply::FollowGlobal,
            expression_style: PersonaExpressionStyle::FollowGlobal,
            max_output_tokens: None,
            run_max_tokens: None,
            quota_day_tokens: None,
            quota_month_tokens: None,
            quota_exceeded_reply: None,
            error_reply: None,
            lorebook: Vec::new(),
        }
    }
}
impl PersonaInput {
    pub fn validate(&self) -> Result<()> {
        bounded(&self.name, "角色名称", 512, false)?;
        bounded(&self.description, "角色说明", 4096, true)?;
        bounded(&self.system_prompt, "性格设定", 65536, true)?;
        bounded(&self.reference_text, "参考音频文本", 16384, true)?;
        bounded(&self.language, "语言", 32, false)?;
        for (value, label, max) in [
            (&self.tts_provider, "TTS 服务标识", 64),
            (&self.voice_id, "音色标识", 256),
        ] {
            if let Some(value) = value {
                bounded(value, label, max, false)?;
            }
        }
        normalize_trigger_keywords(&self.trigger_keywords)?;
        normalize_lorebook(&self.lorebook)?;
        if let Some(limit) = self.max_output_tokens
            && limit == 0
        {
            return Err(NuonoError::Validation(
                "角色单次输出 Token 上限必须大于 0".into(),
            ));
        }
        if let Some(limit) = self.run_max_tokens
            && !(1_000..=2_000_000).contains(&limit)
        {
            return Err(NuonoError::Validation(
                "角色单次任务 Token 预算须在 1000 至 2000000 之间".into(),
            ));
        }
        const MAX_PERIOD_QUOTA: u64 = 1_000_000_000_000;
        for (label, value) in [
            ("角色每日 Token 配额", self.quota_day_tokens),
            ("角色每月 Token 配额", self.quota_month_tokens),
        ] {
            if let Some(limit) = value
                && (limit == 0 || limit > MAX_PERIOD_QUOTA)
            {
                return Err(NuonoError::Validation(format!(
                    "{label}须在 1 至 {MAX_PERIOD_QUOTA} 之间"
                )));
            }
        }
        for (label, value) in [
            ("额度用完回复", self.quota_exceeded_reply.as_deref()),
            ("异常时回复", self.error_reply.as_deref()),
        ] {
            if let Some(reply) = value {
                let trimmed = reply.trim();
                if trimmed.chars().count() > MAX_QUOTA_EXCEEDED_REPLY_CHARS || reply.contains('\0')
                {
                    return Err(NuonoError::Validation(format!(
                        "{label}不能超过 {MAX_QUOTA_EXCEEDED_REPLY_CHARS} 个字符且不能包含空字符"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 额度用完与异常兜底自定义回复的最大字符数上限。
pub const MAX_QUOTA_EXCEEDED_REPLY_CHARS: usize = 512;

/// 规整角色自定义兜底回复：去除首尾空白，空串视为 `None`（留空静默）。
#[must_use]
pub fn normalize_quota_exceeded_reply(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

/// 规整角色异常时自定义回复：去除首尾空白，空串视为 `None`（留空静默）。
#[must_use]
pub fn normalize_error_reply(raw: Option<&str>) -> Option<String> {
    normalize_quota_exceeded_reply(raw)
}

impl PersonaRecord {
    /// 返回配置好的额度用完回复正文；留空时返回 `None`，表示静默不回复。
    #[must_use]
    pub fn quota_exceeded_reply_text(&self) -> Option<&str> {
        self.quota_exceeded_reply
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    /// 返回配置好的异常兜底回复正文；留空时返回 `None`，表示静默不回复。
    #[must_use]
    pub fn error_reply_text(&self) -> Option<&str> {
        self.error_reply
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    /// 本地匹配当前消息命中的设定词条（按命中触发词数量优先，次序稳定，纯字符串零开销）。
    #[must_use]
    pub fn match_lorebook(&self, text: &str, max_hits: usize) -> Vec<&PersonaLoreEntry> {
        if self.lorebook.is_empty() || max_hits == 0 || text.trim().is_empty() {
            return Vec::new();
        }
        let haystack = text.to_lowercase();
        let mut scored: Vec<(usize, usize, &PersonaLoreEntry)> = Vec::new();
        for (idx, entry) in self.lorebook.iter().enumerate() {
            if !entry.enabled || entry.content.trim().is_empty() {
                continue;
            }
            let hits = entry
                .keywords
                .iter()
                .filter(|kw| {
                    let k = kw.trim();
                    !k.is_empty() && haystack.contains(&k.to_lowercase())
                })
                .count();
            if hits > 0 {
                scored.push((hits, idx, entry));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored
            .into_iter()
            .take(max_hits)
            .map(|(_, _, entry)| entry)
            .collect()
    }

    /// 将命中的设定词条格式化为附在最后一条用户消息尾部的动态背景补充（不写入系统前缀，保住前缀缓存）。
    #[must_use]
    pub fn format_lorebook_prompt(&self, text: &str) -> Option<String> {
        let matched = self.match_lorebook(text, MAX_LOREBOOK_PROMPT_HITS);
        if matched.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(matched.len());
        let mut used_chars = 0usize;
        for entry in matched {
            let title = entry.title.trim();
            let content = entry
                .content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let line = if title.is_empty() {
                format!("- {content}")
            } else {
                format!("- {title}：{content}")
            };
            let line_chars = line.chars().count();
            if !lines.is_empty() && used_chars + line_chars > MAX_LOREBOOK_PROMPT_CHARS {
                break;
            }
            used_chars += line_chars;
            lines.push(line);
        }
        if lines.is_empty() {
            return None;
        }
        Some(format!("[世界观设定补充：\n{}]", lines.join("\n")))
    }
}
fn bounded(value: &str, label: &str, max: usize, empty: bool) -> Result<()> {
    if value.len() > max || (!empty && value.trim().is_empty()) || value.contains('\0') {
        return Err(NuonoError::Validation(format!(
            "{label}为空、过长或包含无效字符"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersonaBindingKey {
    pub platform: String,
    pub bot_id: String,
    pub group_id: String,
    pub namespace: Option<String>,
}
impl PersonaBindingKey {
    /// 判断是否为机器人级默认绑定（`group_id` 为空字符串，作用于该机器人的所有未单独绑定群聊与私聊）。
    #[must_use]
    pub fn is_bot_default(&self) -> bool {
        self.group_id.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        if !matches!(
            self.platform.as_str(),
            "onebot" | "milky" | "telegram" | "discord" | "feishu" | "qq_official"
        ) {
            return Err(NuonoError::Validation("不支持的角色绑定平台".into()));
        }
        bounded(&self.bot_id, "机器人标识", 512, false)?;
        if !self.group_id.is_empty() {
            bounded(&self.group_id, "群或频道标识", 512, false)?;
        }
        if let Some(namespace) = &self.namespace {
            bounded(namespace, "平台命名空间", 512, false)?;
        }
        if matches!(self.platform.as_str(), "feishu" | "qq_official") && self.namespace.is_none() {
            return Err(NuonoError::Validation(
                "此平台的角色绑定需要应用命名空间".into(),
            ));
        }
        Ok(())
    }
    /// 对绑定四元组做 SHA-256 哈希以生成规范唯一键（原始平台 ID 仍保留在数据行中供前端展示）。
    pub fn canonical_key(&self) -> String {
        hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                &self.platform,
                &self.bot_id,
                &self.group_id,
                &self.namespace,
            ))
            .expect("binding tuple serializes"),
        ))
    }
    pub fn from_context(ctx: &crate::agent::AgentContext) -> Option<Self> {
        use nuono_domain::ConversationRef;
        let key = if let Some(native) = &ctx.native {
            let group = match native.conversation.as_ref()? {
                ConversationRef::Group { group } => group,
                ConversationRef::Channel { channel, .. } => channel,
                ConversationRef::Direct { .. } | _ => return None,
            };
            Self {
                platform: native.bot.platform().to_string(),
                bot_id: native.bot.account_id.value().to_string(),
                group_id: group.value().to_string(),
                namespace: group
                    .namespace()
                    .as_ref()
                    .or(native.bot.account_id.namespace().as_ref())
                    .map(ToString::to_string),
            }
        } else {
            Self {
                platform: ctx.platform.clone(),
                bot_id: ctx.bot_id.to_string(),
                group_id: ctx
                    .channel_id
                    .clone()
                    .or_else(|| ctx.group_id.map(|id| id.to_string()))?,
                namespace: None,
            }
        };
        // 自定义平台或缺少命名空间的旧上下文直接返回 None 并回退到全局 AI 提示词；
        // 只有管理员显式创建角色绑定时才会将校验错误直接返回给调用方。
        key.validate().ok()?;
        Some(key)
    }

    /// 构造机器人级默认角色绑定键（`group_id = ""`），同时适用于该机器人的群聊与私聊。
    pub fn bot_default_from_bot(bot: &nuono_domain::BotIdentity) -> Option<Self> {
        let key = Self {
            platform: bot.platform().to_string(),
            bot_id: bot.account_id.value().to_string(),
            group_id: String::new(),
            namespace: bot.account_id.namespace().map(ToString::to_string),
        };
        key.validate().ok()?;
        Some(key)
    }

    /// 从聊天上下文提取当前机器人的默认角色绑定键（`group_id = ""`）。
    pub fn bot_default_from_context(ctx: &crate::agent::AgentContext) -> Option<Self> {
        if let Some(native) = &ctx.native {
            return Self::bot_default_from_bot(&native.bot);
        }
        if ctx.bot_id == 0 {
            return None;
        }
        let key = Self {
            platform: ctx.platform.clone(),
            bot_id: ctx.bot_id.to_string(),
            group_id: String::new(),
            namespace: None,
        };
        key.validate().ok()?;
        Some(key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersonaBinding {
    pub platform: String,
    pub bot_id: String,
    pub group_id: String,
    pub namespace: Option<String>,
    pub persona_id: String,
}
impl PersonaBinding {
    pub fn key(&self) -> PersonaBindingKey {
        PersonaBindingKey {
            platform: self.platform.clone(),
            bot_id: self.bot_id.clone(),
            group_id: self.group_id.clone(),
            namespace: self.namespace.clone(),
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.key().validate()?;
        validate_persona_id(&self.persona_id)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersonaAssetKind {
    Avatar,
    Portrait,
    ReferenceAudio,
    Sticker,
}
pub fn validate_persona_id(id: &str) -> Result<()> {
    let valid = id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        });
    if valid {
        Ok(())
    } else {
        Err(NuonoError::Validation("角色标识必须是小写 UUID".into()))
    }
}
pub fn validate_asset_filename(kind: PersonaAssetKind, filename: &str) -> Result<()> {
    let Some((id, extension)) = filename.rsplit_once('.') else {
        return Err(NuonoError::Validation("角色素材文件名无效".into()));
    };
    validate_persona_id(id)?;
    let valid = match kind {
        PersonaAssetKind::Avatar | PersonaAssetKind::Portrait => {
            matches!(extension, "png" | "jpg" | "jpeg" | "webp")
        }
        PersonaAssetKind::Sticker => {
            matches!(extension, "png" | "jpg" | "jpeg" | "webp" | "gif")
        }
        PersonaAssetKind::ReferenceAudio => {
            matches!(extension, "wav" | "mp3" | "ogg" | "flac" | "m4a")
        }
    };
    if valid {
        Ok(())
    } else {
        Err(NuonoError::Validation("角色素材格式不支持".into()))
    }
}

/// 角色当前自然日/自然月已消耗的计费 Token 统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaQuotaUsage {
    pub day_tokens: u64,
    pub month_tokens: u64,
}

/// 触发角色周期 Token 配额拦截时的超限明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaTokenQuotaExceeded {
    pub persona_id: String,
    pub persona_name: String,
    pub period: crate::entitlement::AiTokenQuotaPeriod,
    pub used: u64,
    pub limit: u64,
}

impl PersonaTokenQuotaExceeded {
    pub fn user_message(&self) -> String {
        format!(
            "角色「{}」{} AI Token 配额已用完（已用 {} / 上限 {}），{}",
            self.persona_name,
            self.period.label(),
            self.used,
            self.limit,
            self.period.retry_hint()
        )
    }
}

/// 任务启动时捕获的角色卡快照（任务执行期间固定使用该版本及其素材，不受后续管理员编辑角色卡的影响）。
pub type PersonaSnapshot = PersonaRecord;

#[async_trait::async_trait]
pub trait PersonaStore: Send + Sync {
    async fn list_ai_personas(&self) -> Result<Vec<PersonaRecord>>;
    async fn get_ai_persona(&self, id: &str) -> Result<Option<PersonaRecord>>;
    async fn create_ai_persona(&self, id: &str, input: PersonaInput) -> Result<PersonaRecord>;
    async fn update_ai_persona(
        &self,
        id: &str,
        expected_revision: i64,
        input: PersonaInput,
    ) -> Result<PersonaRecord>;
    async fn delete_ai_persona(&self, id: &str, expected_revision: i64) -> Result<()>;
    async fn set_persona_asset(
        &self,
        id: &str,
        kind: PersonaAssetKind,
        filename: Option<String>,
        expected_revision: i64,
    ) -> Result<PersonaRecord>;
    async fn add_persona_sticker(
        &self,
        id: &str,
        sticker: PersonaSticker,
        expected_revision: i64,
    ) -> Result<PersonaRecord>;
    async fn update_persona_sticker(
        &self,
        id: &str,
        sticker_id: &str,
        label: &str,
        description: &str,
        expected_revision: i64,
    ) -> Result<PersonaRecord>;
    async fn remove_persona_sticker(
        &self,
        id: &str,
        sticker_id: &str,
        expected_revision: i64,
    ) -> Result<PersonaRecord>;
    async fn list_ai_persona_bindings(&self) -> Result<Vec<PersonaBinding>>;
    async fn upsert_ai_persona_binding(&self, binding: PersonaBinding) -> Result<()>;
    async fn remove_ai_persona_binding(&self, key: &PersonaBindingKey) -> Result<()>;
    async fn resolve_ai_persona(&self, key: &PersonaBindingKey) -> Result<Option<PersonaRecord>>;
    async fn resolve_default_ai_persona(&self, is_group: bool) -> Result<Option<PersonaRecord>>;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonaAssetRef {
    pub persona_id: String,
    pub filename: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsRequest {
    pub text: String,
    pub reference_audio: Option<PersonaAssetRef>,
    pub reference_text: String,
    pub language: String,
    pub voice_id: Option<String>,
}
#[derive(Debug, Clone)]
pub struct TtsAudio {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub extension: String,
}
#[derive(Debug, thiserror::Error)]
pub enum TtsError {
    #[error("尚未配置 TTS 服务")]
    NotConfigured,
    #[error("TTS 请求无效：{0}")]
    InvalidRequest(String),
    #[error("TTS 合成失败：{0}")]
    Provider(String),
}
#[async_trait::async_trait]
pub trait TtsProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    async fn synthesize(&self, request: TtsRequest) -> std::result::Result<TtsAudio, TtsError>;
}
pub struct UnconfiguredTtsProvider;
#[async_trait::async_trait]
impl TtsProvider for UnconfiguredTtsProvider {
    fn provider_name(&self) -> &str {
        "unconfigured"
    }
    async fn synthesize(&self, _: TtsRequest) -> std::result::Result<TtsAudio, TtsError> {
        Err(TtsError::NotConfigured)
    }
}
impl PersonaRecord {
    /// 生成角色专属表情包的使用提示词（无已打标表情包时返回 `None`）。
    ///
    /// 按标签去重归类，并附带最多两条语境说明；对海量表情包控制总字符上限，避免膨胀系统提示词。
    pub fn sticker_prompt_guidance(&self) -> Option<String> {
        const MAX_CATALOG_CHARS: usize = 3000;
        let mut order: Vec<String> = Vec::new();
        let mut groups: std::collections::HashMap<String, (&str, Vec<&str>)> =
            std::collections::HashMap::new();
        for sticker in &self.stickers {
            if !sticker.is_tagged() {
                continue;
            }
            let label = sticker.label.trim();
            let key = label.to_lowercase();
            let entry = groups.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                (label, Vec::new())
            });
            let desc = sticker.description.trim();
            if !desc.is_empty() && entry.1.len() < 2 && !entry.1.contains(&desc) {
                entry.1.push(desc);
            }
        }
        if order.is_empty() {
            return None;
        }
        let first_label = groups[&order[0]].0;
        let mut catalog = String::new();
        let mut truncated = false;
        for (idx, key) in order.iter().enumerate() {
            let (label, descs) = &groups[key];
            let piece = if descs.is_empty() {
                (*label).to_owned()
            } else {
                format!("{label}（{}）", descs.join("；"))
            };
            let sep = if idx == 0 { "" } else { "、" };
            if !catalog.is_empty()
                && catalog.chars().count() + sep.chars().count() + piece.chars().count()
                    > MAX_CATALOG_CHARS
            {
                truncated = true;
                break;
            }
            catalog.push_str(sep);
            catalog.push_str(&piece);
        }
        if truncated {
            catalog.push('等');
        }
        Some(format!(
            "你拥有专属表情包（可用标签：{catalog}）。仅在情绪或语境非常贴合时，可在回复末尾附带最多一个 `[sticker:标签]`（例如 `[sticker:{first_label}]`），若只想单发表情包也可直接只输出标记。平时不必每句都发，尽量避免连续重复使用同一个表情包，也不要编造列表之外的标签。"
        ))
    }

    /// 判断消息正文是否命中当前角色配置的任意触发关键词（忽略大小写）。
    pub fn matches_trigger_keyword(&self, text: &str) -> bool {
        if self.trigger_keywords.is_empty() {
            return false;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_lowercase();
        self.trigger_keywords.iter().any(|keyword| {
            let needle = keyword.trim();
            !needle.is_empty() && lower.contains(&needle.to_lowercase())
        })
    }

    pub fn tts_request(&self, text: impl Into<String>) -> TtsRequest {
        TtsRequest {
            text: text.into(),
            reference_audio: self.reference_audio_filename.as_ref().map(|filename| {
                PersonaAssetRef {
                    persona_id: self.id.clone(),
                    filename: filename.clone(),
                }
            }),
            reference_text: self.reference_text.clone(),
            language: self.language.clone(),
            voice_id: self.voice_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_default_binding_allows_empty_group_id_and_separates_target_key() {
        let bot_key = PersonaBindingKey {
            platform: "onebot".into(),
            bot_id: "10086".into(),
            group_id: String::new(),
            namespace: None,
        };
        let group_key = PersonaBindingKey {
            platform: "onebot".into(),
            bot_id: "10086".into(),
            group_id: "999001".into(),
            namespace: None,
        };
        assert!(bot_key.is_bot_default());
        assert!(!group_key.is_bot_default());
        bot_key.validate().unwrap();
        group_key.validate().unwrap();
        assert_ne!(bot_key.canonical_key(), group_key.canonical_key());

        let whitespace_group = PersonaBindingKey {
            platform: "onebot".into(),
            bot_id: "10086".into(),
            group_id: "   ".into(),
            namespace: None,
        };
        assert!(whitespace_group.validate().is_err());

        let qq_bot = PersonaBindingKey {
            platform: "qq_official".into(),
            bot_id: "bot_open_id".into(),
            group_id: String::new(),
            namespace: Some("app_123".into()),
        };
        qq_bot.validate().unwrap();
    }
}
