//! AI 模型渠道与模型目录变更指令，以及配置引用完整性校验（与数据库及 HTTP 层解耦）。

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use crate::settings::AIConfig;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 模型能力分类：按真实协议与模态划分，并为后续音频与重排序能力预留扩展位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    #[default]
    Chat,
    Embedding,
    Stt,
    Tts,
    Rerank,
    Decision,
    ImageGen,
    VideoGen,
}

impl ModelCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Rerank => "rerank",
            Self::Decision => "decision",
            Self::ImageGen => "image_gen",
            Self::VideoGen => "video_gen",
        }
    }
}

impl fmt::Display for ModelCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModelCapability {
    type Err = NuonoError;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chat" => Ok(Self::Chat),
            "embedding" => Ok(Self::Embedding),
            "stt" => Ok(Self::Stt),
            "tts" => Ok(Self::Tts),
            "rerank" => Ok(Self::Rerank),
            "decision" => Ok(Self::Decision),
            "image_gen" => Ok(Self::ImageGen),
            "video_gen" => Ok(Self::VideoGen),
            other => Err(NuonoError::Validation(format!(
                "不支持的模型能力类型：{other}"
            ))),
        }
    }
}

// 以下渠道与模型结构可能包含 API 密钥，刻意不派生 Debug 与 Serialize 以防凭据外泄。
pub struct CreateAiProvider<'a> {
    pub name: &'a str,
    pub vendor: &'a str,
    pub protocol: &'a str,
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
    pub extra_headers: Option<&'a BTreeMap<String, String>>,
}

#[derive(Default)]
pub struct UpdateAiProvider<'a> {
    pub name: Option<&'a str>,
    pub vendor: Option<&'a str>,
    pub protocol: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub enabled: Option<bool>,
    pub extra_headers: Option<&'a BTreeMap<String, String>>,
}

pub enum ProviderChange<'a> {
    Create {
        input: CreateAiProvider<'a>,
        enabled: bool,
    },
    Update {
        id: i64,
        patch: UpdateAiProvider<'a>,
    },
    Delete {
        id: i64,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct AiProviderRecord {
    pub id: i64,
    pub name: String,
    pub vendor: String,
    pub protocol: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub model_count: i64,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl fmt::Debug for AiProviderRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiProviderRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("vendor", &self.vendor)
            .field("protocol", &self.protocol)
            .field("enabled", &self.enabled)
            .field("model_count", &self.model_count)
            .field("api_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// 模型扩展能力与运行参数档案：协议覆盖、思考等级、多模态/工具支持、并发上限与上下文窗口。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    #[serde(default)]
    pub protocol_override: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default = "default_true")]
    pub supports_vision: bool,
    #[serde(default)]
    pub supports_audio: bool,
    #[serde(default)]
    pub supports_video: bool,
    #[serde(default = "default_true")]
    pub supports_tools: bool,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    #[serde(default)]
    pub context_window: Option<u32>,
}

const fn default_true() -> bool {
    true
}

impl Default for ModelProfile {
    fn default() -> Self {
        Self {
            protocol_override: None,
            reasoning_effort: None,
            supports_vision: true,
            supports_audio: false,
            supports_video: false,
            supports_tools: true,
            max_concurrency: None,
            context_window: None,
        }
    }
}

/// 校验协议标识符（允许 None 表示跟随所属渠道）。
pub fn validate_model_protocol(protocol: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = protocol.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if matches!(
        raw,
        "openai_compatible"
            | "responses"
            | "anthropic"
            | "gemini"
            | "systemone"
            | "fish_audio"
            | "elevenlabs"
    ) {
        Ok(Some(raw.to_owned()))
    } else {
        Err(NuonoError::Validation(
            "接口协议仅支持跟随渠道或选择 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages、Google Gemini、SystemOne 决策协议、Fish Audio TTS 或 ElevenLabs TTS".into(),
        ))
    }
}

/// 校验思考等级（允许 None 表示保持模型默认行为）。
pub fn validate_reasoning_effort(effort: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let norm = raw.to_ascii_lowercase();
    if matches!(norm.as_str(), "none" | "low" | "medium" | "high") {
        Ok(Some(norm))
    } else {
        Err(NuonoError::Validation(
            "思考等级仅支持默认、关闭（none）、低（low）、中（medium）或高（high）".into(),
        ))
    }
}

/// 校验单模型并发上限（1–256，None 表示不限）。
pub fn validate_max_concurrency(value: Option<u32>) -> Result<Option<u32>> {
    if let Some(n) = value
        && !(1..=256).contains(&n)
    {
        return Err(NuonoError::Validation(
            "模型并发上限须在 1 至 256 之间，留空表示不限制".into(),
        ));
    }
    Ok(value)
}

/// 校验上下文窗口长度（1024–10000000 Token，None 表示自动/未指定）。
pub fn validate_context_window(value: Option<u32>) -> Result<Option<u32>> {
    if let Some(n) = value
        && !(1024..=10_000_000).contains(&n)
    {
        return Err(NuonoError::Validation(
            "上下文窗口须在 1024 至 10000000 Token 之间，留空表示自动".into(),
        ));
    }
    Ok(value)
}

const MAX_PROVIDER_EXTRA_HEADERS: usize = 20;
const MAX_PROVIDER_HEADER_NAME_LEN: usize = 128;
const MAX_PROVIDER_HEADER_VALUE_LEN: usize = 512;

/// 校验并规范化服务商自定义 HTTP 请求头映射；拒绝保留传输头/鉴权头与控制字符。
pub fn validate_provider_headers(
    headers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    if headers.len() > MAX_PROVIDER_EXTRA_HEADERS {
        return Err(NuonoError::Validation(format!(
            "自定义请求头最多配置 {MAX_PROVIDER_EXTRA_HEADERS} 项"
        )));
    }
    let mut normalized = BTreeMap::new();
    let mut seen_lower = std::collections::HashSet::new();
    for (raw_name, raw_value) in headers {
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty() {
            return Err(NuonoError::Validation("自定义请求头名称不能为空".into()));
        }
        if name.len() > MAX_PROVIDER_HEADER_NAME_LEN {
            return Err(NuonoError::Validation(format!(
                "请求头名称「{name}」超过 {MAX_PROVIDER_HEADER_NAME_LEN} 字符上限"
            )));
        }
        if !name.bytes().all(is_http_token_byte) {
            return Err(NuonoError::Validation(format!(
                "请求头名称「{name}」包含非法字符，仅允许标准 HTTP Header 字符"
            )));
        }
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | "host"
                | "content-length"
                | "content-type"
                | "transfer-encoding"
                | "connection"
                | "x-api-key"
                | "x-goog-api-key"
                | "anthropic-version"
        ) {
            return Err(NuonoError::Validation(format!(
                "请求头「{name}」属于协议保留或鉴权头，不可在自定义请求头中覆盖"
            )));
        }
        if !seen_lower.insert(lower) {
            return Err(NuonoError::Validation(format!(
                "自定义请求头存在重复项（不区分大小写）：{name}"
            )));
        }
        if value.is_empty() {
            return Err(NuonoError::Validation(format!(
                "请求头「{name}」的值不能为空"
            )));
        }
        if value.len() > MAX_PROVIDER_HEADER_VALUE_LEN {
            return Err(NuonoError::Validation(format!(
                "请求头「{name}」的值超过 {MAX_PROVIDER_HEADER_VALUE_LEN} 字符上限"
            )));
        }
        if !value
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        {
            return Err(NuonoError::Validation(format!(
                "请求头「{name}」的值仅允许可打印 ASCII 字符，不可包含换行符"
            )));
        }
        normalized.insert(name.to_owned(), value.to_owned());
    }
    Ok(normalized)
}

fn is_http_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// 从数据库 JSON 文本反序列化服务商自定义请求头，空值或损坏数据安全回退为空映射。
pub fn parse_provider_headers_json(raw: &str) -> BTreeMap<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return BTreeMap::new();
    }
    serde_json::from_str::<BTreeMap<String, String>>(trimmed).unwrap_or_default()
}

/// 按会话键生成确定性的 RFC 4122 UUID v5，确保同一群聊/私聊跨请求稳定复用缓存且不泄露原始群号或账号。
pub fn stable_session_uuid(session_key: &str) -> String {
    use sha1::{Digest, Sha1};
    // Nuono 固定命名空间（由 DNS 命名空间派生的 16 字节常量）
    const NAMESPACE: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    let mut hasher = Sha1::new();
    hasher.update(NAMESPACE);
    hasher.update(b"nuono:session:");
    hasher.update(session_key.trim().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50; // UUID version 5
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[derive(Default)]
pub struct CreateAiModel<'a> {
    pub provider_id: i64,
    pub name: &'a str,
    pub model_id: &'a str,
    pub capability: ModelCapability,
    pub profile: ModelProfile,
}

#[derive(Default)]
pub struct UpdateAiModel<'a> {
    pub provider_id: Option<i64>,
    pub name: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub capability: Option<ModelCapability>,
    pub enabled: Option<bool>,
    pub protocol_override: Option<Option<&'a str>>,
    pub reasoning_effort: Option<Option<&'a str>>,
    pub supports_vision: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_video: Option<bool>,
    pub supports_tools: Option<bool>,
    pub max_concurrency: Option<Option<u32>>,
    pub context_window: Option<Option<u32>>,
}

pub enum ModelChange<'a> {
    Create {
        input: CreateAiModel<'a>,
        enabled: bool,
    },
    Update {
        id: i64,
        patch: UpdateAiModel<'a>,
    },
    Delete {
        id: i64,
    },
}

/// 关联渠道信息后的完整模型视图；渠道密钥、地址、协议与启停状态改动会实时反映于此。
#[derive(Clone, PartialEq, Eq)]
pub struct AiModelRecord {
    pub id: i64,
    pub provider_id: i64,
    pub provider_name: String,
    pub vendor: String,
    /// 当前生效的接口协议（模型覆盖协议优先，未设置时跟随所属渠道）。
    pub protocol: String,
    /// 所属渠道配置的默认协议。
    pub provider_protocol: String,
    pub protocol_override: Option<String>,
    pub reasoning_effort: Option<String>,
    pub supports_vision: bool,
    pub supports_audio: bool,
    pub supports_video: bool,
    pub supports_tools: bool,
    pub max_concurrency: Option<u32>,
    pub context_window: Option<u32>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub provider_enabled: bool,
    pub name: String,
    pub model_id: String,
    pub capability: ModelCapability,
    pub enabled: bool,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl fmt::Debug for AiModelRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiModelRecord")
            .field("id", &self.id)
            .field("provider_id", &self.provider_id)
            .field("provider_name", &self.provider_name)
            .field("vendor", &self.vendor)
            .field("protocol", &self.protocol)
            .field("provider_enabled", &self.provider_enabled)
            .field("name", &self.name)
            .field("model_id", &self.model_id)
            .field("capability", &self.capability)
            .field("enabled", &self.enabled)
            .field("api_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl AiModelRecord {
    /// 模型本身与所属渠道都处于启用状态时才真正可用。
    pub fn is_effective_enabled(&self) -> bool {
        self.enabled && self.provider_enabled
    }

    /// 判断模型是否满足指定能力槽位的就绪条件。
    pub fn ready_for(&self, capability: ModelCapability) -> bool {
        let protocol_supported = match capability {
            ModelCapability::Embedding => matches!(
                self.protocol.as_str(),
                "openai_compatible" | "responses" | "gemini"
            ),
            ModelCapability::Rerank => {
                matches!(self.protocol.as_str(), "openai_compatible" | "responses")
            }
            ModelCapability::Decision => {
                matches!(self.protocol.as_str(), "systemone" | "openai_compatible")
            }
            ModelCapability::ImageGen | ModelCapability::VideoGen => matches!(
                self.protocol.as_str(),
                "openai_compatible" | "responses" | "gemini"
            ),
            ModelCapability::Tts => matches!(
                self.protocol.as_str(),
                "openai_compatible" | "responses" | "fish_audio" | "elevenlabs"
            ),
            _ => matches!(
                self.protocol.as_str(),
                "openai_compatible" | "responses" | "anthropic" | "gemini"
            ),
        };
        self.is_effective_enabled()
            && self.capability == capability
            && protocol_supported
            && self
                .api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty())
    }
}

/// 校验 AI 设置中引用的对话槽位与嵌入槽位模型在目录中均真实存在、能力匹配且已就绪。
pub fn validate_references(
    settings: &Value,
    models: &[AiModelRecord],
    effective: bool,
) -> Result<()> {
    let Some(value) = settings.get("ai") else {
        return Ok(());
    };
    let ai: AIConfig = serde_json::from_value(value.clone())
        .map_err(|error| NuonoError::ConfigValidation(error.to_string()))?;
    for reference in [&ai.chat_model_alias, &ai.judge_model_alias]
        .into_iter()
        .chain(ai.provider_fallback_chain.iter())
        .chain(ai.judge_fallback_chain.iter())
    {
        if let Some(id) = reference.trim().strip_prefix("id:") {
            let id: i64 = id
                .parse()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| NuonoError::ConfigValidation("模型编号无效".into()))?;
            require_ready(models, id, ModelCapability::Chat)?;
        }
    }
    if let Some(id) = ai.embedding_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("嵌入模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::Embedding)?;
    }
    if let Some(id) = ai.rerank_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("重排序模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::Rerank)?;
    }
    if let Some(id) = ai.decision_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("决策模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::Decision)?;
    }
    if let Some(id) = ai.image_gen_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("图像生成模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::ImageGen)?;
    }
    if let Some(id) = ai.video_gen_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("视频生成模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::VideoGen)?;
    }
    if let Some(id) = ai.tts_model_id {
        if id <= 0 {
            return Err(NuonoError::ConfigValidation("语音合成模型编号无效".into()));
        }
        require_ready(models, id, ModelCapability::Tts)?;
    }
    if effective
        && ai.any_live_channel_active()
        && ai
            .api_key
            .as_deref()
            .is_none_or(|key| key.trim().is_empty())
        && !models
            .iter()
            .any(|model| model.ready_for(ModelCapability::Chat))
    {
        return Err(NuonoError::ConfigValidation(
            "请先添加至少一个已启用且配置了密钥的对话模型".into(),
        ));
    }
    Ok(())
}

fn require_ready(models: &[AiModelRecord], id: i64, capability: ModelCapability) -> Result<()> {
    if models
        .iter()
        .any(|model| model.id == id && model.ready_for(capability))
    {
        return Ok(());
    }
    let label = match capability {
        ModelCapability::Chat => "对话",
        ModelCapability::Embedding => "嵌入",
        ModelCapability::Stt => "语音转文字",
        ModelCapability::Tts => "文字转语音",
        ModelCapability::Rerank => "重排序",
        ModelCapability::Decision => "决策",
        ModelCapability::ImageGen => "图像生成",
        ModelCapability::VideoGen => "视频生成",
    };
    Err(NuonoError::ConfigValidation(format!(
        "模型 #{id} 不存在、未启用、所属渠道不可用、缺少密钥或不属于{label}用途；请先更换或移除相关绑定"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_headers_validation_accepts_templates_and_rejects_reserved_or_crlf() {
        let mut ok = BTreeMap::new();
        ok.insert("CommandCode-Session-Id".into(), "{{session_id}}".into());
        ok.insert("X-Title".into(), "Nuono".into());
        let normalized = validate_provider_headers(&ok).unwrap();
        assert_eq!(normalized.len(), 2);
        assert_eq!(
            normalized.get("CommandCode-Session-Id").map(String::as_str),
            Some("{{session_id}}")
        );

        for (k, v) in [
            ("Authorization", "Bearer bad"),
            ("x-api-key", "bad"),
            ("Host", "evil.com"),
            ("X-Bad", "line1\r\nInjected: 1"),
            ("Bad Header", "value"),
            ("", "value"),
            ("X-Empty", "   "),
        ] {
            let mut bad = BTreeMap::new();
            bad.insert(k.into(), v.into());
            assert!(
                validate_provider_headers(&bad).is_err(),
                "应拒绝非法请求头: {k}={v:?}"
            );
        }

        let mut dup = BTreeMap::new();
        dup.insert("X-Custom".into(), "a".into());
        dup.insert("x-custom".into(), "b".into());
        assert!(validate_provider_headers(&dup).is_err());
    }

    #[test]
    fn stable_session_uuid_is_deterministic_rfc4122_v5_and_isolated_by_session() {
        let g1_a = stable_session_uuid("group:onebot:746981893");
        let g1_b = stable_session_uuid("group:onebot:746981893");
        let g2 = stable_session_uuid("group:onebot:999999999");
        assert_eq!(g1_a, g1_b);
        assert_ne!(g1_a, g2);
        let parsed = uuid::Uuid::parse_str(&g1_a).unwrap();
        assert_eq!(parsed.get_version_num(), 5);
        assert!(!g1_a.contains("746981893"));
    }
}
