//! 文生图（Image Generation）端口契约、图片格式魔数识别与生成媒体文件名校验。
//!
//! 统一屏蔽 OpenAI `/v1/images/generations` 与 Google Gemini / Imagen 的传输差异，
//! 并对落盘的生成媒体文件名实施严格格式与账号归属校验，杜绝路径穿越与越权读取。

use async_trait::async_trait;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

/// 单张生成或参考图片字节上限（10 MiB）。
pub const MAX_GENERATED_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// 单次图生图最多携带的参考图数量。
pub const MAX_REFERENCE_IMAGES: usize = 4;
/// 单次提示词最大字节数。
const MAX_PROMPT_BYTES: usize = 4096;

/// 图生图 / 图像编辑所需的参考图二进制载荷。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceImage {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for ReferenceImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReferenceImage")
            .field("mime_type", &self.mime_type)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// 图像生成请求参数（无参考图时为文生图，携带参考图时为图生图 / 图像编辑）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageGenRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_images: Vec<ReferenceImage>,
}

/// 已解码并通过魔数校验的生成图片产物。
#[derive(Clone)]
pub struct GeneratedImage {
    pub mime_type: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
    pub revised_prompt: Option<String>,
}

impl std::fmt::Debug for GeneratedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedImage")
            .field("mime_type", &self.mime_type)
            .field("extension", &self.extension)
            .field("bytes", &self.bytes.len())
            .field("revised_prompt", &self.revised_prompt)
            .finish()
    }
}

/// 宿主装配的文生图能力抽象端口。
#[async_trait]
pub trait ImageGenPort: Send + Sync {
    async fn generate(&self, model_id: i64, request: &ImageGenRequest) -> Result<GeneratedImage>;
}

/// 校验文生图入参边界。
pub fn validate_request(model_id: i64, request: &ImageGenRequest) -> Result<()> {
    if model_id <= 0 {
        return Err(NuonoError::Validation("文生图模型编号无效".into()));
    }
    let prompt = request.prompt.trim();
    if prompt.is_empty() || prompt.len() > MAX_PROMPT_BYTES || prompt.contains('\0') {
        return Err(NuonoError::Validation(
            "画图提示词不能为空且长度不能超过 4096 字节".into(),
        ));
    }
    if let Some(size) = request
        .size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (size.len() > 32
            || !size
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'x' | b'X' | b'-' | b'_')))
    {
        return Err(NuonoError::Validation("图片尺寸参数格式无效".into()));
    }
    if let Some(ratio) = request
        .aspect_ratio
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (ratio.len() > 16 || !ratio.bytes().all(|b| b.is_ascii_digit() || b == b':'))
    {
        return Err(NuonoError::Validation(
            "宽高比参数格式无效（示例：16:9）".into(),
        ));
    }
    if request.reference_images.len() > MAX_REFERENCE_IMAGES {
        return Err(NuonoError::Validation(format!(
            "单次图生图最多支持 {MAX_REFERENCE_IMAGES} 张参考图"
        )));
    }
    for reference in &request.reference_images {
        if detect_image_format(&reference.bytes).is_none() {
            return Err(NuonoError::Validation(
                "参考图格式不受支持或超过 10 MiB 上限（仅支持 PNG/JPEG/WebP）".into(),
            ));
        }
    }
    Ok(())
}

/// 按文件头魔数识别受支持的静态图片格式，返回 `(mime_type, extension)`。
pub fn detect_image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.is_empty() || bytes.len() > MAX_GENERATED_IMAGE_BYTES {
        return None;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("image/png", "png"));
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    None
}

/// 校验落盘或 HTTP 访问的生成媒体文件名，仅允许单段受控名称与受支持扩展名。
pub fn is_safe_generated_media_filename(name: &str) -> bool {
    if !(12..=96).contains(&name.len()) || name.contains('/') || name.contains('\\') {
        return false;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "png" | "jpg" | "webp" | "mp3" | "wav" | "ogg" | "flac") {
        return false;
    }
    if stem.is_empty()
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return false;
    }
    stem.starts_with("img_") || stem.starts_with("tts_") || stem.starts_with("u")
}

/// 从账号私有前缀 `u{account_id}_...` 中解析归属账号编号，用于 Web 媒体访问隔离。
pub fn parse_owner_account_id(filename: &str) -> Option<i64> {
    let rest = filename.strip_prefix('u')?;
    let (digits, _) = rest.split_once('_')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i64>().ok().filter(|&id| id > 0)
}

/// 根据文件名扩展名推断响应 `Content-Type`。
pub fn content_type_for_filename(filename: &str) -> Option<&'static str> {
    match filename.rsplit_once('.')?.1 {
        "png" => Some("image/png"),
        "jpg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_png_jpeg_webp_and_rejects_arbitrary_payloads() {
        assert_eq!(
            detect_image_format(b"\x89PNG\r\n\x1a\n\x00\x00"),
            Some(("image/png", "png"))
        );
        assert_eq!(
            detect_image_format(b"\xFF\xD8\xFF\xE0"),
            Some(("image/jpeg", "jpg"))
        );
        assert_eq!(
            detect_image_format(b"RIFF\x10\x00\x00\x00WEBP"),
            Some(("image/webp", "webp"))
        );
        assert_eq!(detect_image_format(b"<svg></svg>"), None);
        assert_eq!(detect_image_format(b""), None);
    }

    #[test]
    fn filename_validation_and_owner_parsing_block_traversal() {
        assert!(is_safe_generated_media_filename(
            "img_0123456789abcdef0123456789abcdef.png"
        ));
        assert!(is_safe_generated_media_filename(
            "u42_0123456789abcdef0123456789abcdef.webp"
        ));
        assert_eq!(
            parse_owner_account_id("u42_0123456789abcdef0123456789abcdef.webp"),
            Some(42)
        );
        assert_eq!(
            parse_owner_account_id("img_0123456789abcdef0123456789abcdef.png"),
            None
        );
        assert!(!is_safe_generated_media_filename("../secret.png"));
        assert!(!is_safe_generated_media_filename("img_1234567890.svg"));
        assert!(!is_safe_generated_media_filename("a/b.png"));
    }
}
