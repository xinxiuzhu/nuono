//! 语音合成（TTS）端口契约、请求边界校验与音频容器魔数识别。
//!
//! 抽象层屏蔽不同语音服务商的接口差异：当前优先接入 OpenAI 兼容 `/v1/audio/speech`，
//! 后续扩展 Fish Audio、ElevenLabs 或本地克隆引擎时无需改动上层工具与回复链路。

use async_trait::async_trait;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

/// 单段合成语音的最大字节数（10 MiB）。
pub const MAX_GENERATED_AUDIO_BYTES: usize = 10 * 1024 * 1024;
/// 单次合成输入文本的最大字符数，防止生成过长语音阻塞对话或浪费额度。
pub const MAX_TTS_INPUT_CHARS: usize = 2000;
/// 未配置角色音色且未显式指定时的默认音色标识。
pub const DEFAULT_TTS_VOICE: &str = "alloy";

/// 语音合成请求参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TtsRequest {
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// 通过格式识别后的合成音频产物。
#[derive(Clone)]
pub struct GeneratedAudio {
    pub mime_type: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for GeneratedAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedAudio")
            .field("mime_type", &self.mime_type)
            .field("extension", &self.extension)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// 宿主装配的语音合成抽象端口。
#[async_trait]
pub trait TtsPort: Send + Sync {
    async fn synthesize(&self, model_id: i64, request: &TtsRequest) -> Result<GeneratedAudio>;
}

/// 校验语音合成入参边界。
pub fn validate_request(model_id: i64, request: &TtsRequest) -> Result<()> {
    if model_id <= 0 {
        return Err(NuonoError::Validation("语音合成模型编号无效".into()));
    }
    let text = request.input.trim();
    if text.is_empty() || text.chars().count() > MAX_TTS_INPUT_CHARS || text.contains('\0') {
        return Err(NuonoError::Validation(format!(
            "语音文本不能为空且不能超过 {MAX_TTS_INPUT_CHARS} 字"
        )));
    }
    if let Some(voice) = request
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (voice.len() > 256 || voice.chars().any(char::is_control))
    {
        return Err(NuonoError::Validation("音色标识格式无效".into()));
    }
    if let Some(fmt) = request
        .response_format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !matches!(
            fmt.to_ascii_lowercase().as_str(),
            "mp3" | "wav" | "opus" | "ogg" | "flac"
        )
    {
        return Err(NuonoError::Validation(
            "输出音频格式仅支持 mp3、wav、opus、ogg 或 flac".into(),
        ));
    }
    if let Some(speed) = request.speed
        && (!speed.is_finite() || !(0.25..=4.0).contains(&speed))
    {
        return Err(NuonoError::Validation(
            "语速参数须在 0.25 至 4.0 之间".into(),
        ));
    }
    if let Some(instructions) = request
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (instructions.len() > 1024 || instructions.contains('\0'))
    {
        return Err(NuonoError::Validation(
            "语气说明长度不能超过 1024 字节".into(),
        ));
    }
    Ok(())
}

/// 通过二进制魔数识别音频格式，防止服务商返回 JSON/HTML 错误页被误当音频落盘。
pub fn detect_audio_format(
    bytes: &[u8],
    declared_mime: Option<&str>,
    requested_format: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WAVE" {
        return Some(("audio/wav", "wav"));
    }
    if bytes.starts_with(b"OggS") {
        return Some(("audio/ogg", "ogg"));
    }
    if bytes.starts_with(b"fLaC") {
        return Some(("audio/flac", "flac"));
    }
    if bytes.starts_with(b"ID3")
        || (bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 && (bytes[1] & 0x06) != 0)
    {
        return Some(("audio/mpeg", "mp3"));
    }
    // 魔数未直接命中时，若载荷明显是 HTML/JSON/XML 文本错误页则坚决拒绝。
    let first_non_ws = bytes
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    if matches!(first_non_ws, b'<' | b'{' | b'[') {
        return None;
    }
    if let Some(mime) = declared_mime {
        let normalized = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match normalized.as_str() {
            "audio/mpeg" | "audio/mp3" => return Some(("audio/mpeg", "mp3")),
            "audio/wav" | "audio/x-wav" | "audio/wave" => return Some(("audio/wav", "wav")),
            "audio/ogg" | "audio/opus" => return Some(("audio/ogg", "ogg")),
            "audio/flac" => return Some(("audio/flac", "flac")),
            _ => {}
        }
    }
    match requested_format
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => Some(("audio/mpeg", "mp3")),
        Some("wav") => Some(("audio/wav", "wav")),
        Some("opus" | "ogg") => Some(("audio/ogg", "ogg")),
        Some("flac") => Some(("audio/flac", "flac")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tts_request_bounds() {
        let valid = TtsRequest {
            input: "你好呀，今天天气真不错。".into(),
            voice: Some("alloy".into()),
            response_format: Some("mp3".into()),
            speed: Some(1.0),
            instructions: Some("温和自然".into()),
        };
        assert!(validate_request(1, &valid).is_ok());
        assert!(validate_request(0, &valid).is_err());

        let mut empty = valid.clone();
        empty.input = "   ".into();
        assert!(validate_request(1, &empty).is_err());

        let mut too_fast = valid.clone();
        too_fast.speed = Some(5.0);
        assert!(validate_request(1, &too_fast).is_err());

        let mut bad_fmt = valid;
        bad_fmt.response_format = Some("exe".into());
        assert!(validate_request(1, &bad_fmt).is_err());
    }

    #[test]
    fn detects_audio_magic_and_rejects_error_pages() {
        assert_eq!(
            detect_audio_format(b"ID3\x04\x00\x00\x00", None, None),
            Some(("audio/mpeg", "mp3"))
        );
        assert_eq!(
            detect_audio_format(b"\xff\xfb\x90\x00", None, None),
            Some(("audio/mpeg", "mp3"))
        );
        assert_eq!(
            detect_audio_format(b"RIFF\x24\x00\x00\x00WAVEfmt ", None, None),
            Some(("audio/wav", "wav"))
        );
        assert_eq!(
            detect_audio_format(b"OggS\x00\x02\x00\x00", None, None),
            Some(("audio/ogg", "ogg"))
        );
        assert_eq!(
            detect_audio_format(b"fLaC\x00\x00\x00\x22", None, None),
            Some(("audio/flac", "flac"))
        );
        assert_eq!(
            detect_audio_format(br#"{"error":"bad key"}"#, Some("audio/mpeg"), Some("mp3")),
            None
        );
        assert_eq!(
            detect_audio_format(b"<html>502 Bad Gateway</html>", None, Some("mp3")),
            None
        );
    }
}
