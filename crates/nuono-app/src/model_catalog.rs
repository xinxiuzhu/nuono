//! AI 模型渠道与模型目录变更指令，以及配置引用完整性校验（与数据库及 HTTP 层解耦）。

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
}

impl ModelCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Rerank => "rerank",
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
}

#[derive(Default)]
pub struct UpdateAiProvider<'a> {
    pub name: Option<&'a str>,
    pub vendor: Option<&'a str>,
    pub protocol: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub enabled: Option<bool>,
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

pub struct CreateAiModel<'a> {
    pub provider_id: i64,
    pub name: &'a str,
    pub model_id: &'a str,
    pub capability: ModelCapability,
}

#[derive(Default)]
pub struct UpdateAiModel<'a> {
    pub provider_id: Option<i64>,
    pub name: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub capability: Option<ModelCapability>,
    pub enabled: Option<bool>,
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
    pub protocol: String,
    pub base_url: String,
    pub api_key: Option<String>,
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
        self.is_effective_enabled()
            && self.capability == capability
            && matches!(self.protocol.as_str(), "openai_compatible" | "responses")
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
    };
    Err(NuonoError::ConfigValidation(format!(
        "模型 #{id} 不存在、未启用、所属渠道不可用、缺少密钥或不属于{label}用途；请先更换或移除相关绑定"
    )))
}
