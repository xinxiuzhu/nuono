//! 文生图（Image Generation）HTTP 传输层实现。
//!
//! 同时支持：
//! 1. OpenAI 兼容协议（`POST /v1/images/generations`，兼容 `gpt-image-1`、`dall-e-3`、FLUX、Kolors、豆包、中转站等）；
//! 2. Google Gemini 原生协议（Imagen `:predict` 与 Gemini 原生出图 `:generateContent`）。

use base64::Engine as _;
use nuono_ai::AiError;
use nuono_ai::image_gen::{
    GeneratedImage, ImageGenRequest, MAX_GENERATED_IMAGE_BYTES, detect_image_format,
};
use serde_json::{Value, json};
use std::time::Duration;

const JSON_RESPONSE_LIMIT: usize = 20 * 1024 * 1024;

fn invalid(msg: impl Into<String>) -> AiError {
    AiError::RequestFailed(msg.into())
}

fn validate_url(raw: &str) -> Result<reqwest::Url, AiError> {
    let url = reqwest::Url::parse(raw).map_err(|_| invalid("文生图服务地址无效"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("文生图服务地址不合法"));
    }
    Ok(url)
}

/// 规范化 OpenAI 兼容文生图接口地址（`/images/generations`）。
pub fn openai_images_endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    openai_image_path(base, "generations")
}

/// 规范化 OpenAI 兼容图生图 / 编辑接口地址（`/images/edits`）。
pub fn openai_edits_endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    openai_image_path(base, "edits")
}

fn openai_image_path(base: &str, action: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    let suffix = format!("/images/{action}");
    let path = if base.ends_with(&suffix) {
        base.to_owned()
    } else if let Some(prefix) = base.strip_suffix("/images/generations") {
        format!("{prefix}{suffix}")
    } else if let Some(prefix) = base.strip_suffix("/images/edits") {
        format!("{prefix}{suffix}")
    } else if base.ends_with("/v1")
        || base.ends_with("/v2")
        || base.ends_with("/v3")
        || base.ends_with("/v4")
    {
        format!("{base}{suffix}")
    } else {
        format!("{base}/v1{suffix}")
    };
    validate_url(&path)
}

/// 规范化 Google Gemini 原生文生图接口地址（Imagen 走 `:predict`，Gemini 出图模型走 `:generateContent`）。
pub fn gemini_image_endpoint(base: &str, model: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    let base = base.strip_suffix("/openai").unwrap_or(base);
    let model_path = model.trim().strip_prefix("models/").unwrap_or(model.trim());
    let suffix = if is_imagen_model(model_path) {
        "predict"
    } else {
        "generateContent"
    };
    let path = if base.contains("/v1beta") || base.contains("/v1") {
        format!("{base}/models/{model_path}:{suffix}")
    } else {
        format!("{base}/v1beta/models/{model_path}:{suffix}")
    };
    validate_url(&path)
}

fn is_imagen_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("imagen")
}

/// 按协议调用文生图服务并上报用量统计。
#[allow(clippy::too_many_arguments)]
pub async fn generate_for_protocol_with_usage(
    client: &reqwest::Client,
    base: &str,
    protocol: &str,
    model: &str,
    api_key: &str,
    request: &ImageGenRequest,
    tracking: Option<crate::usage::UsageTracking>,
) -> Result<GeneratedImage, AiError> {
    let mut attempt = crate::usage::Attempt::new(
        tracking,
        model,
        nuono_ai::usage::UsageOperation::ImageGeneration,
    );
    let result = match protocol {
        "openai_compatible" | "responses" => {
            generate_openai(client, base, model, api_key, request, &mut attempt).await
        }
        "gemini" => generate_gemini(client, base, model, api_key, request, &mut attempt).await,
        _ => Err(invalid(
            "当前协议不支持文生图，请使用 OpenAI 兼容或 Google Gemini 原生渠道",
        )),
    };
    attempt.finish(if result.is_ok() {
        nuono_ai::usage::UsageOutcome::Succeeded
    } else {
        nuono_ai::usage::UsageOutcome::Failed
    });
    result
}

async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, AiError> {
    if response
        .content_length()
        .is_some_and(|bytes| bytes > limit as u64)
    {
        return Err(invalid("文生图响应体超过大小限制"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| invalid("读取文生图响应流失败"))?
    {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(invalid("文生图响应体超过大小限制"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn build_image(bytes: Vec<u8>, revised_prompt: Option<String>) -> Result<GeneratedImage, AiError> {
    let (mime_type, extension) = detect_image_format(&bytes)
        .ok_or_else(|| invalid("返回的图片数据格式不受支持或超过 10 MiB 上限"))?;
    Ok(GeneratedImage {
        mime_type: mime_type.to_string(),
        extension,
        bytes,
        revised_prompt,
    })
}

fn append_multipart_text(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .as_bytes(),
    );
}

/// 按 RFC 7578 组装 OpenAI `/v1/images/edits` 所需的 `multipart/form-data` 请求体。
fn build_openai_edit_multipart(
    boundary: &str,
    model: &str,
    request: &ImageGenRequest,
) -> Result<Vec<u8>, AiError> {
    let mut body = Vec::new();
    append_multipart_text(&mut body, boundary, "model", model);
    append_multipart_text(&mut body, boundary, "prompt", request.prompt.trim());
    append_multipart_text(&mut body, boundary, "n", "1");
    if let Some(size) = request
        .size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        append_multipart_text(&mut body, boundary, "size", size);
    }
    if let Some(quality) = request
        .quality
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        append_multipart_text(&mut body, boundary, "quality", quality);
    }
    let field_name = if request.reference_images.len() > 1 {
        "image[]"
    } else {
        "image"
    };
    for (idx, reference) in request.reference_images.iter().enumerate() {
        let (mime, ext) = detect_image_format(&reference.bytes)
            .ok_or_else(|| invalid("参考图格式不受支持或超过 10 MiB 上限"))?;
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"reference_{idx}.{ext}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&reference.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok(body)
}

async fn generate_openai(
    client: &reqwest::Client,
    base: &str,
    model: &str,
    api_key: &str,
    request: &ImageGenRequest,
    attempt: &mut crate::usage::Attempt,
) -> Result<GeneratedImage, AiError> {
    let response = if request.reference_images.is_empty() {
        let url = openai_images_endpoint(base)?;
        let mut payload = serde_json::Map::new();
        payload.insert("model".into(), json!(model));
        payload.insert("prompt".into(), json!(request.prompt.trim()));
        payload.insert("n".into(), json!(1));
        if let Some(size) = request
            .size
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload.insert("size".into(), json!(size));
        }
        if let Some(quality) = request
            .quality
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload.insert("quality".into(), json!(quality));
        }
        client
            .post(url)
            .bearer_auth(api_key)
            .json(&Value::Object(payload))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|_| invalid("请求图像生成接口失败或超时"))?
    } else {
        let url = openai_edits_endpoint(base)?;
        let boundary = format!("----NuonoImageEdit{}", uuid::Uuid::new_v4().simple());
        let multipart = build_openai_edit_multipart(&boundary, model, request)?;
        client
            .post(url)
            .bearer_auth(api_key)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(multipart)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|_| invalid("请求图生图编辑接口失败或超时"))?
    };
    let status = response.status();
    let raw = read_bounded(response, JSON_RESPONSE_LIMIT).await?;
    if !status.is_success() {
        return Err(invalid(format!("图像生成接口返回异常状态码 HTTP {status}")));
    }
    let body: Value =
        serde_json::from_slice(&raw).map_err(|_| invalid("图像生成接口返回了无效 JSON"))?;
    attempt.report(crate::usage::chat_usage(&body));
    let (source, revised) = parse_openai_image_response(&body)?;
    let bytes = match source {
        ImagePayload::Inline(bytes) => bytes,
        ImagePayload::RemoteUrl(remote) => {
            let download_url = validate_url(&remote)?;
            let resp = client
                .get(download_url)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|_| invalid("下载生成图片失败"))?;
            if !resp.status().is_success() {
                return Err(invalid(format!(
                    "下载生成图片失败（HTTP {}）",
                    resp.status()
                )));
            }
            read_bounded(resp, MAX_GENERATED_IMAGE_BYTES).await?
        }
    };
    build_image(bytes, revised)
}

fn build_gemini_image_payload(model: &str, request: &ImageGenRequest) -> Result<Value, AiError> {
    if is_imagen_model(model) {
        if !request.reference_images.is_empty() {
            return Err(invalid(
                "当前 Imagen 接口仅支持文生图；如需图生图或改图，请改用 Gemini 原生图像模型（如 gemini-2.5-flash-image）或 OpenAI 兼容图像模型",
            ));
        }
        let mut params = serde_json::Map::new();
        params.insert("sampleCount".into(), json!(1));
        if let Some(ratio) = request
            .aspect_ratio
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            params.insert("aspectRatio".into(), json!(ratio));
        }
        Ok(json!({
            "instances": [{ "prompt": request.prompt.trim() }],
            "parameters": Value::Object(params),
        }))
    } else {
        let mut parts = Vec::with_capacity(request.reference_images.len() + 1);
        for reference in &request.reference_images {
            let (mime, _) = detect_image_format(&reference.bytes)
                .ok_or_else(|| invalid("参考图格式不受支持或超过 10 MiB 上限"))?;
            parts.push(json!({
                "inlineData": {
                    "mimeType": mime,
                    "data": base64::engine::general_purpose::STANDARD.encode(&reference.bytes)
                }
            }));
        }
        parts.push(json!({ "text": request.prompt.trim() }));
        Ok(json!({
            "contents": [{ "parts": parts }],
            "generationConfig": {
                "responseModalities": ["IMAGE", "TEXT"]
            }
        }))
    }
}

async fn generate_gemini(
    client: &reqwest::Client,
    base: &str,
    model: &str,
    api_key: &str,
    request: &ImageGenRequest,
    attempt: &mut crate::usage::Attempt,
) -> Result<GeneratedImage, AiError> {
    let url = gemini_image_endpoint(base, model)?;
    let payload = build_gemini_image_payload(model, request)?;
    let response = client
        .post(url)
        .header("x-goog-api-key", api_key)
        .json(&payload)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|_| invalid("请求 Gemini 图像生成接口失败或超时"))?;
    let status = response.status();
    let raw = read_bounded(response, JSON_RESPONSE_LIMIT).await?;
    if !status.is_success() {
        return Err(invalid(format!(
            "Gemini 图像生成接口返回异常状态码 HTTP {status}"
        )));
    }
    let body: Value =
        serde_json::from_slice(&raw).map_err(|_| invalid("Gemini 图像生成返回了无效 JSON"))?;
    attempt.report(crate::usage::chat_usage(&body));
    let (bytes, revised) = parse_gemini_image_response(&body)?;
    build_image(bytes, revised)
}

enum ImagePayload {
    Inline(Vec<u8>),
    RemoteUrl(String),
}

fn decode_b64(raw: &str) -> Result<Vec<u8>, AiError> {
    let cleaned = raw
        .trim()
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,").map(|(_, data)| data))
        .unwrap_or(raw.trim());
    base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|_| invalid("解析 Base64 图片数据失败"))
}

fn parse_openai_image_response(body: &Value) -> Result<(ImagePayload, Option<String>), AiError> {
    let first = body
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| invalid("文生图响应缺少图片数据"))?;
    let revised = first
        .get("revised_prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(b64) = first
        .get("b64_json")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Ok((ImagePayload::Inline(decode_b64(b64)?), revised));
    }
    if let Some(url) = first
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((ImagePayload::RemoteUrl(url.to_string()), revised));
    }
    Err(invalid("文生图响应既无 b64_json 也无图片链接"))
}

fn parse_gemini_image_response(body: &Value) -> Result<(Vec<u8>, Option<String>), AiError> {
    // 1. Imagen `:predict` 响应形态：`predictions[0].bytesBase64Encoded`
    if let Some(b64) = body
        .get("predictions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("bytesBase64Encoded"))
        .and_then(Value::as_str)
    {
        return Ok((decode_b64(b64)?, None));
    }
    // 2. Gemini `:generateContent` 响应形态：`candidates[0].content.parts[*].inlineData.data`
    let parts = body
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|cand| cand.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Gemini 文生图响应缺少候选图片"))?;
    let mut text_note = None;
    let mut image_bytes = None;
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() && text_note.is_none() {
                text_note = Some(trimmed.to_string());
            }
        }
        let inline = part.get("inlineData").or_else(|| part.get("inline_data"));
        if let Some(b64) = inline.and_then(|d| d.get("data")).and_then(Value::as_str) {
            image_bytes = Some(decode_b64(b64)?);
            break;
        }
    }
    let bytes = image_bytes.ok_or_else(|| invalid("Gemini 响应未包含生成的图片数据"))?;
    Ok((bytes, text_note))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_openai_and_gemini_image_endpoints() {
        assert_eq!(
            openai_images_endpoint("https://api.openai.com/v1")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/images/generations"
        );
        assert_eq!(
            openai_images_endpoint("https://api.siliconflow.cn")
                .unwrap()
                .as_str(),
            "https://api.siliconflow.cn/v1/images/generations"
        );
        assert_eq!(
            openai_edits_endpoint("https://api.openai.com/v1")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/images/edits"
        );
        assert_eq!(
            openai_edits_endpoint("https://api.openai.com/v1/images/generations")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/images/edits"
        );
        assert_eq!(
            gemini_image_endpoint(
                "https://generativelanguage.googleapis.com/v1beta",
                "imagen-3.0-generate-002"
            )
            .unwrap()
            .as_str(),
            "https://generativelanguage.googleapis.com/v1beta/models/imagen-3.0-generate-002:predict"
        );
        assert_eq!(
            gemini_image_endpoint(
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "gemini-2.5-flash-image"
            )
            .unwrap()
            .as_str(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image:generateContent"
        );
    }

    #[test]
    fn parses_openai_b64_and_gemini_inline_image_payloads() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);

        let openai_body = json!({
            "data": [{ "b64_json": encoded, "revised_prompt": "a blue cat" }]
        });
        let (payload, revised) = parse_openai_image_response(&openai_body).unwrap();
        assert_eq!(revised.as_deref(), Some("a blue cat"));
        let ImagePayload::Inline(bytes) = payload else {
            panic!("expected inline payload");
        };
        assert_eq!(bytes, png);

        let gemini_body = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "text": "Here is your image" },
                        { "inlineData": { "mimeType": "image/png", "data": encoded } }
                    ]
                }
            }]
        });
        let (g_bytes, g_note) = parse_gemini_image_response(&gemini_body).unwrap();
        assert_eq!(g_bytes, png);
        assert_eq!(g_note.as_deref(), Some("Here is your image"));
    }

    #[test]
    fn builds_openai_edit_multipart_and_gemini_reference_image_payload() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        let req = ImageGenRequest {
            prompt: "turn into watercolor".into(),
            size: Some("1024x1024".into()),
            aspect_ratio: None,
            quality: None,
            reference_images: vec![nuono_ai::image_gen::ReferenceImage {
                mime_type: "image/png".into(),
                bytes: png,
            }],
        };
        let multipart = build_openai_edit_multipart("BOUNDARY", "gpt-image-1", &req).unwrap();
        let text = String::from_utf8_lossy(&multipart);
        assert!(text.contains("name=\"model\"\r\n\r\ngpt-image-1"));
        assert!(text.contains("name=\"image\"; filename=\"reference_0.png\""));
        assert!(text.contains("Content-Type: image/png"));

        let gemini_payload = build_gemini_image_payload("gemini-2.5-flash-image", &req).unwrap();
        let parts = gemini_payload["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["text"], "turn into watercolor");

        assert!(build_gemini_image_payload("imagen-3.0-generate-002", &req).is_err());
    }
}
