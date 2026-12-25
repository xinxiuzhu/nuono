//! 语音合成（TTS）HTTP 协议适配层。
//!
//! 支持：
//! 1. OpenAI 兼容 `/v1/audio/speech`（兼容 OpenAI、硅基流动及各类本地 OpenAI 包装服务）；
//! 2. Fish Audio 原生 `POST /v1/tts`（`Authorization: Bearer` + `model` 请求头 + `reference_id`）；
//! 3. ElevenLabs 原生 `POST /v1/text-to-speech/{voice_id}`（`xi-api-key` 请求头 + `model_id`）。

use nuono_ai::{
    AiError,
    tts::{
        DEFAULT_TTS_VOICE, GeneratedAudio, MAX_GENERATED_AUDIO_BYTES, TtsRequest,
        detect_audio_format,
    },
    usage::{UsageOperation, UsageOutcome},
};
use serde_json::{Map, Value, json};
use std::time::Duration;

const TTS_TIMEOUT: Duration = Duration::from_secs(60);
/// ElevenLabs 官方免费预置默认音色（George），当角色未填写自定义 voice_id 时用于兜底和测试连接。
const DEFAULT_ELEVENLABS_VOICE_ID: &str = "JBFqnCBsd6RMkjVDRZzb";

fn invalid(msg: impl Into<String>) -> AiError {
    AiError::RequestFailed(msg.into())
}

fn validate_url(raw: &str) -> Result<reqwest::Url, AiError> {
    let url = reqwest::Url::parse(raw).map_err(|_| invalid("语音合成服务地址无效"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("语音合成服务地址不合法"));
    }
    Ok(url)
}

/// 规范化 OpenAI 兼容语音合成接口地址（`/audio/speech`）。
pub fn openai_speech_endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(invalid("语音服务 Base URL 不能为空"));
    }
    let path = if base.ends_with("/audio/speech") {
        base.to_owned()
    } else if base.ends_with("/v1")
        || base.ends_with("/v2")
        || base.ends_with("/v3")
        || base.ends_with("/v4")
    {
        format!("{base}/audio/speech")
    } else {
        format!("{base}/v1/audio/speech")
    };
    validate_url(&path)
}

/// 规范化 Fish Audio 语音合成接口地址（`/v1/tts`）。
pub fn fish_audio_tts_endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(invalid("Fish Audio 服务 Base URL 不能为空"));
    }
    let path = if base.ends_with("/tts") {
        base.to_owned()
    } else if base.ends_with("/v1")
        || base.ends_with("/v2")
        || base.ends_with("/v3")
        || base.ends_with("/v4")
    {
        format!("{base}/tts")
    } else {
        format!("{base}/v1/tts")
    };
    validate_url(&path)
}

/// 规范化 ElevenLabs 语音合成接口地址（`/v1/text-to-speech/{voice_id}?output_format=...`）。
pub fn elevenlabs_tts_endpoint(
    base: &str,
    voice_id: &str,
    output_format: &str,
) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(invalid("ElevenLabs 服务 Base URL 不能为空"));
    }
    let voice_id = voice_id.trim();
    if voice_id.is_empty()
        || voice_id.len() > 96
        || !voice_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("ElevenLabs 音色标识（voice_id）包含非法字符"));
    }
    let path = if base.ends_with("/text-to-speech") {
        format!("{base}/{voice_id}")
    } else if base.ends_with("/v1")
        || base.ends_with("/v2")
        || base.ends_with("/v3")
        || base.ends_with("/v4")
    {
        format!("{base}/text-to-speech/{voice_id}")
    } else {
        format!("{base}/v1/text-to-speech/{voice_id}")
    };
    let mut url = validate_url(&path)?;
    url.query_pairs_mut()
        .append_pair("output_format", output_format);
    Ok(url)
}

/// 按渠道接口协议发起语音合成请求并上报用量事件。
#[allow(clippy::too_many_arguments)]
pub async fn synthesize_for_protocol_with_usage(
    client: &reqwest::Client,
    base_url: &str,
    protocol: &str,
    model_id: &str,
    api_key: &str,
    request: &TtsRequest,
    tracking: Option<crate::usage::UsageTracking>,
) -> Result<GeneratedAudio, AiError> {
    let mut attempt = crate::usage::Attempt::new(tracking, model_id, UsageOperation::Tts);
    let result = match protocol.trim() {
        "openai_compatible" | "responses" => {
            synthesize_openai_speech(client, base_url, model_id, api_key, request).await
        }
        "fish_audio" => synthesize_fish_audio(client, base_url, model_id, api_key, request).await,
        "elevenlabs" => synthesize_elevenlabs(client, base_url, model_id, api_key, request).await,
        other => Err(invalid(format!(
            "当前语音合成仅支持 OpenAI 兼容、Fish Audio 或 ElevenLabs 协议渠道（收到协议：{other}）"
        ))),
    };
    attempt.finish(if result.is_ok() {
        UsageOutcome::Succeeded
    } else {
        UsageOutcome::Failed
    });
    result
}

async fn decode_audio_response(
    mut response: reqwest::Response,
    fallback_format: Option<&str>,
) -> Result<GeneratedAudio, AiError> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    if response
        .content_length()
        .is_some_and(|len| len > MAX_GENERATED_AUDIO_BYTES as u64)
    {
        return Err(invalid("语音合成结果超过 10 MiB 上限"));
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| invalid(format!("读取语音响应流失败：{error}")))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_GENERATED_AUDIO_BYTES {
            return Err(invalid("语音合成结果超过 10 MiB 上限"));
        }
        bytes.extend_from_slice(&chunk);
    }

    if !status.is_success() {
        let preview = String::from_utf8_lossy(&bytes);
        let snippet: String = preview.trim().chars().take(240).collect();
        return Err(invalid(format!(
            "语音合成接口返回 HTTP {}：{}",
            status.as_u16(),
            if snippet.is_empty() {
                "上游未返回错误详情".to_string()
            } else {
                snippet
            }
        )));
    }

    let Some((mime_type, extension)) =
        detect_audio_format(&bytes, content_type.as_deref(), fallback_format)
    else {
        return Err(invalid(
            "语音合成接口未返回有效的 MP3 / WAV / OGG / FLAC 音频数据",
        ));
    };

    Ok(GeneratedAudio {
        mime_type: mime_type.to_owned(),
        extension,
        bytes,
    })
}

async fn synthesize_openai_speech(
    client: &reqwest::Client,
    base_url: &str,
    model_id: &str,
    api_key: &str,
    request: &TtsRequest,
) -> Result<GeneratedAudio, AiError> {
    let endpoint = openai_speech_endpoint(base_url)?;
    let voice = request
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TTS_VOICE);
    let requested_format = request
        .response_format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "mp3".to_string());

    let mut payload = Map::new();
    payload.insert("model".into(), json!(model_id));
    payload.insert("input".into(), json!(request.input.trim()));
    payload.insert("voice".into(), json!(voice));
    payload.insert("response_format".into(), json!(requested_format));
    if let Some(speed) = request.speed {
        payload.insert("speed".into(), json!(speed));
    }
    if let Some(instructions) = request
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert("instructions".into(), json!(instructions));
    }

    let response = crate::with_optional_bearer(client.post(endpoint), api_key)
        .json(&Value::Object(payload))
        .timeout(TTS_TIMEOUT)
        .send()
        .await
        .map_err(|error| invalid(format!("语音合成请求失败：{error}")))?;

    decode_audio_response(response, Some(&requested_format)).await
}

async fn synthesize_fish_audio(
    client: &reqwest::Client,
    base_url: &str,
    model_id: &str,
    api_key: &str,
    request: &TtsRequest,
) -> Result<GeneratedAudio, AiError> {
    let endpoint = fish_audio_tts_endpoint(base_url)?;
    let fish_format = match request
        .response_format
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("wav") => "wav",
        Some("ogg") | Some("opus") => "opus",
        _ => "mp3",
    };

    let mut payload = Map::new();
    payload.insert("text".into(), json!(request.input.trim()));
    payload.insert("format".into(), json!(fish_format));
    if let Some(reference_id) = request
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert("reference_id".into(), json!(reference_id));
    }
    if let Some(speed) = request.speed {
        payload.insert("prosody".into(), json!({ "speed": speed.clamp(0.5, 2.0) }));
    }

    let mut req = crate::with_optional_bearer(client.post(endpoint), api_key)
        .json(&Value::Object(payload))
        .timeout(TTS_TIMEOUT);
    let model_header = model_id.trim();
    if !model_header.is_empty() {
        req = req.header("model", model_header);
    }

    let response = req
        .send()
        .await
        .map_err(|error| invalid(format!("Fish Audio 语音合成请求失败：{error}")))?;

    let fallback = if fish_format == "opus" {
        "ogg"
    } else {
        fish_format
    };
    decode_audio_response(response, Some(fallback)).await
}

async fn synthesize_elevenlabs(
    client: &reqwest::Client,
    base_url: &str,
    model_id: &str,
    api_key: &str,
    request: &TtsRequest,
) -> Result<GeneratedAudio, AiError> {
    let voice_id = request
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ELEVENLABS_VOICE_ID);
    // 免费层与浏览器 / QQ 通用最稳妥的输出格式为 mp3_44100_128。
    let endpoint = elevenlabs_tts_endpoint(base_url, voice_id, "mp3_44100_128")?;

    let mut payload = Map::new();
    payload.insert("text".into(), json!(request.input.trim()));
    if !model_id.trim().is_empty() {
        payload.insert("model_id".into(), json!(model_id.trim()));
    }
    if let Some(speed) = request.speed {
        payload.insert(
            "voice_settings".into(),
            json!({ "speed": speed.clamp(0.7, 1.2) }),
        );
    }

    let response = crate::with_optional_auth_header(client.post(endpoint), "xi-api-key", api_key)
        .header(reqwest::header::ACCEPT, "audio/mpeg")
        .json(&Value::Object(payload))
        .timeout(TTS_TIMEOUT)
        .send()
        .await
        .map_err(|error| invalid(format!("ElevenLabs 语音合成请求失败：{error}")))?;

    decode_audio_response(response, Some("mp3")).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn openai_speech_sends_expected_payload_and_decodes_mp3() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("POST /v1/audio/speech HTTP/1.1"));
            assert!(
                req.contains("authorization: Bearer sk-tts-test")
                    || req.contains("Authorization: Bearer sk-tts-test")
            );
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or_default();
            let body: Value = serde_json::from_str(body_str).unwrap();
            assert_eq!(body["model"], "gpt-4o-mini-tts");
            assert_eq!(body["input"], "你好呀");
            assert_eq!(body["voice"], "nova");
            assert_eq!(body["response_format"], "mp3");
            assert_eq!(body["instructions"], "温柔自然");

            let fake_mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00hello-audio";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                fake_mp3.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(fake_mp3).await.unwrap();
        });

        let client = reqwest::Client::new();
        let audio = synthesize_for_protocol_with_usage(
            &client,
            &format!("http://{addr}/v1"),
            "openai_compatible",
            "gpt-4o-mini-tts",
            "sk-tts-test",
            &TtsRequest {
                input: "你好呀".into(),
                voice: Some("nova".into()),
                response_format: Some("mp3".into()),
                speed: None,
                instructions: Some("温柔自然".into()),
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(audio.mime_type, "audio/mpeg");
        assert_eq!(audio.extension, "mp3");
        assert!(audio.bytes.starts_with(b"ID3"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_unsupported_protocol() {
        let client = reqwest::Client::new();
        let err = synthesize_for_protocol_with_usage(
            &client,
            "https://example.invalid/v1",
            "anthropic",
            "demo",
            "sk-test",
            &TtsRequest {
                input: "你好".into(),
                voice: None,
                response_format: None,
                speed: None,
                instructions: None,
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("OpenAI 兼容"));
    }

    #[tokio::test]
    async fn fish_audio_sends_model_header_and_reference_id() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("POST /v1/tts HTTP/1.1"));
            let lower = req.to_ascii_lowercase();
            assert!(lower.contains("authorization: bearer fish-key"));
            assert!(lower.contains("model: s3-pro-free"));
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or_default();
            let body: Value = serde_json::from_str(body_str).unwrap();
            assert_eq!(body["text"], "你好 Fish Audio");
            assert_eq!(body["format"], "mp3");
            assert_eq!(body["reference_id"], "933563129e564b19a115bedd57b7406a");

            let fake_mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00fish-audio";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                fake_mp3.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(fake_mp3).await.unwrap();
        });

        let client = reqwest::Client::new();
        let audio = synthesize_for_protocol_with_usage(
            &client,
            &format!("http://{addr}/v1"),
            "fish_audio",
            "s3-pro-free",
            "fish-key",
            &TtsRequest {
                input: "你好 Fish Audio".into(),
                voice: Some("933563129e564b19a115bedd57b7406a".into()),
                response_format: Some("mp3".into()),
                speed: None,
                instructions: None,
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(audio.mime_type, "audio/mpeg");
        assert_eq!(audio.extension, "mp3");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn elevenlabs_sends_xi_api_key_and_voice_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with(
                "POST /v1/text-to-speech/JBFqnCBsd6RMkjVDRZzb?output_format=mp3_44100_128 HTTP/1.1"
            ));
            let lower = req.to_ascii_lowercase();
            assert!(lower.contains("xi-api-key: xi-secret"));
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or_default();
            let body: Value = serde_json::from_str(body_str).unwrap();
            assert_eq!(body["text"], "Hello ElevenLabs");
            assert_eq!(body["model_id"], "eleven_multilingual_v2");

            let fake_mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00eleven-audio";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                fake_mp3.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(fake_mp3).await.unwrap();
        });

        let client = reqwest::Client::new();
        let audio = synthesize_for_protocol_with_usage(
            &client,
            &format!("http://{addr}/v1"),
            "elevenlabs",
            "eleven_multilingual_v2",
            "xi-secret",
            &TtsRequest {
                input: "Hello ElevenLabs".into(),
                voice: None,
                response_format: Some("mp3".into()),
                speed: None,
                instructions: None,
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(audio.mime_type, "audio/mpeg");
        assert_eq!(audio.extension, "mp3");
        server.await.unwrap();

        assert!(
            elevenlabs_tts_endpoint("https://api.elevenlabs.io/v1", "../bad", "mp3_44100_128")
                .is_err()
        );
    }
}
