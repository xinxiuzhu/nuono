//! 群角色（Persona）与个人助手角色卡共用的媒体文件（头像、立绘、参考音频）上传校验与转码逻辑。
use super::ApiResponse;
use axum::{
    extract::Multipart,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use nuono_app::persona::PersonaAssetKind;
use nuono_canvas::{DecodeLimits, FitMode, Image, ImageFormat, ResizeFilter, detect_format};
use nuono_runtime::NuonoError;
use tokio::io::AsyncWriteExt;

pub(super) const MAX_REQUEST_BYTES: usize = 21 * 1024 * 1024;
pub(super) const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct HttpError(pub StatusCode, pub String);

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        crate::api::ApiReply::<()>::error(self.0, self.1).into_response()
    }
}

impl From<NuonoError> for HttpError {
    fn from(error: NuonoError) -> Self {
        let reply = ApiResponse::<()>::from_err(&error);
        Self(reply.status, reply.body.0.error.unwrap_or_default())
    }
}

pub(super) async fn read_upload(
    mut multipart: Multipart,
    kind: PersonaAssetKind,
) -> Result<(Vec<u8>, String, i64), HttpError> {
    let mut upload = None;
    let mut revision = None;
    let max = if kind == PersonaAssetKind::ReferenceAudio {
        MAX_AUDIO_BYTES
    } else {
        MAX_IMAGE_BYTES
    };
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| HttpError(error.status(), "上传表单损坏或超过请求大小限制".into()))?
    {
        match field.name() {
            Some("file") => {
                if upload.is_some() {
                    return Err(HttpError(
                        StatusCode::BAD_REQUEST,
                        "每次只能上传一个文件".into(),
                    ));
                }
                let mime = field.content_type().unwrap_or_default().to_string();
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|error| {
                    HttpError(error.status(), "读取上传文件失败或超过请求大小限制".into())
                })? {
                    if chunk.len() > max.saturating_sub(bytes.len()) {
                        return Err(HttpError(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("素材不能超过 {} MiB", max / 1024 / 1024),
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.is_empty() {
                    return Err(HttpError(StatusCode::BAD_REQUEST, "上传文件为空".into()));
                }
                upload = Some((bytes, mime));
            }
            Some("revision") => {
                if revision.is_some() {
                    return Err(HttpError(
                        StatusCode::BAD_REQUEST,
                        "revision 不能重复".into(),
                    ));
                }
                let value = field
                    .text()
                    .await
                    .map_err(|error| HttpError(error.status(), "revision 无效".into()))?;
                revision = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "revision 无效".into()))?,
                );
            }
            _ => {
                return Err(HttpError(
                    StatusCode::BAD_REQUEST,
                    "上传表单包含未知字段".into(),
                ));
            }
        }
    }
    let (bytes, mime) =
        upload.ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "上传表单缺少 file".into()))?;
    let revision = revision.filter(|revision| *revision > 0).ok_or_else(|| {
        HttpError(
            StatusCode::BAD_REQUEST,
            "上传素材必须携带有效 revision".into(),
        )
    })?;
    Ok((bytes, mime, revision))
}

pub(super) async fn read_sticker_upload(
    mut multipart: Multipart,
) -> Result<(Vec<u8>, String, String, String, i64), HttpError> {
    let mut upload = None;
    let mut label = None;
    let mut description = None;
    let mut revision = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| HttpError(error.status(), "上传表单损坏或超过请求大小限制".into()))?
    {
        match field.name() {
            Some("file") => {
                if upload.is_some() {
                    return Err(HttpError(
                        StatusCode::BAD_REQUEST,
                        "每次只能上传一个文件".into(),
                    ));
                }
                let mime = field.content_type().unwrap_or_default().to_string();
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|error| {
                    HttpError(error.status(), "读取上传文件失败或超过请求大小限制".into())
                })? {
                    if chunk.len() > MAX_IMAGE_BYTES.saturating_sub(bytes.len()) {
                        return Err(HttpError(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!("表情包不能超过 {} MiB", MAX_IMAGE_BYTES / 1024 / 1024),
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.is_empty() {
                    return Err(HttpError(StatusCode::BAD_REQUEST, "上传文件为空".into()));
                }
                upload = Some((bytes, mime));
            }
            Some("label") => {
                if label.is_some() {
                    return Err(HttpError(StatusCode::BAD_REQUEST, "label 不能重复".into()));
                }
                let value = field
                    .text()
                    .await
                    .map_err(|error| HttpError(error.status(), "情绪标签无效".into()))?;
                label = Some(value);
            }
            Some("description") => {
                if description.is_some() {
                    return Err(HttpError(
                        StatusCode::BAD_REQUEST,
                        "description 不能重复".into(),
                    ));
                }
                let value = field
                    .text()
                    .await
                    .map_err(|error| HttpError(error.status(), "表情包说明无效".into()))?;
                description = Some(value);
            }
            Some("revision") => {
                if revision.is_some() {
                    return Err(HttpError(
                        StatusCode::BAD_REQUEST,
                        "revision 不能重复".into(),
                    ));
                }
                let value = field
                    .text()
                    .await
                    .map_err(|error| HttpError(error.status(), "revision 无效".into()))?;
                revision = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "revision 无效".into()))?,
                );
            }
            _ => {
                return Err(HttpError(
                    StatusCode::BAD_REQUEST,
                    "上传表单包含未知字段".into(),
                ));
            }
        }
    }
    let (bytes, mime) =
        upload.ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "上传表单缺少 file".into()))?;
    let label = label.unwrap_or_default();
    let description = description.unwrap_or_default();
    let revision = revision.filter(|revision| *revision > 0).ok_or_else(|| {
        HttpError(
            StatusCode::BAD_REQUEST,
            "上传表情包必须携带有效 revision".into(),
        )
    })?;
    Ok((bytes, mime, label, description, revision))
}

pub(super) async fn write_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), HttpError> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "创建角色素材失败".into()))?;
    file.write_all(bytes)
        .await
        .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "写入角色素材失败".into()))?;
    file.sync_all()
        .await
        .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "提交角色素材失败".into()))?;
    Ok(())
}

pub(super) fn normalize_image(
    bytes: &[u8],
    mime: &str,
    kind: PersonaAssetKind,
) -> Result<Vec<u8>, HttpError> {
    let declared = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        _ => {
            return Err(HttpError(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "图片仅支持 PNG、JPEG、WebP".into(),
            ));
        }
    };
    let actual = detect_format(bytes)
        .ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "无法识别图片".into()))?;
    if declared != actual {
        return Err(HttpError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "图片内容与 MIME 类型不符".into(),
        ));
    }
    let limits = DecodeLimits::new()
        .max_bytes(MAX_IMAGE_BYTES)
        .max_dimensions(8192, 8192)
        .max_pixels(25_000_000);
    let info = Image::inspect(bytes, limits).map_err(|err| match err {
        nuono_canvas::CanvasError::DimensionLimitExceeded { .. }
        | nuono_canvas::CanvasError::PixelLimitExceeded { .. } => HttpError(
            StatusCode::BAD_REQUEST,
            "图片不能超过 8192 像素单边或 2500 万总像素".into(),
        ),
        _ => HttpError(StatusCode::BAD_REQUEST, "无法读取图片尺寸".into()),
    })?;
    let image = Image::decode_as(bytes, actual, limits)
        .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "图片已损坏".into()))?;
    let normalized = if kind == PersonaAssetKind::Avatar {
        image
            .resize_fit(512, 512, FitMode::Cover, ResizeFilter::Lanczos3)
            .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "图片缩放失败".into()))?
    } else if info.width > 2048 || info.height > 2048 {
        image
            .resize_fit(2048, 2048, FitMode::Contain, ResizeFilter::Lanczos3)
            .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "图片缩放失败".into()))?
    } else {
        image
    };
    normalized
        .encode_png()
        .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "图片转码失败".into()))
}

/// 校验并规整角色表情包：GIF 保留原始动图字节，静态图（PNG/JPEG/WebP）按比例缩放到 512px 以内并转为 PNG。
pub(super) fn normalize_sticker_image(
    bytes: &[u8],
    mime: &str,
) -> Result<(Vec<u8>, &'static str), HttpError> {
    let declared = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        "image/gif" => ImageFormat::Gif,
        _ => {
            return Err(HttpError(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "表情包仅支持 PNG、JPEG、WebP 或 GIF".into(),
            ));
        }
    };
    let actual = detect_format(bytes)
        .ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "无法识别表情包图片".into()))?;
    if declared != actual {
        return Err(HttpError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "表情包内容与 MIME 类型不符".into(),
        ));
    }
    let limits = DecodeLimits::new()
        .max_bytes(MAX_IMAGE_BYTES)
        .max_dimensions(4096, 4096)
        .max_pixels(16_000_000);
    let info = Image::inspect(bytes, limits).map_err(|err| match err {
        nuono_canvas::CanvasError::DimensionLimitExceeded { .. }
        | nuono_canvas::CanvasError::PixelLimitExceeded { .. } => HttpError(
            StatusCode::BAD_REQUEST,
            "表情包尺寸不能超过 4096 像素单边或 1600 万总像素".into(),
        ),
        _ => HttpError(StatusCode::BAD_REQUEST, "无法读取表情包尺寸".into()),
    })?;
    if actual == ImageFormat::Gif {
        // 校验首帧可正常解码，同时保留原始动画字节以维持动图效果。
        Image::decode_as(bytes, ImageFormat::Gif, limits)
            .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "GIF 图片已损坏".into()))?;
        return Ok((bytes.to_vec(), "gif"));
    }
    let image = Image::decode_as(bytes, actual, limits)
        .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "表情包图片已损坏".into()))?;
    let normalized = if info.width > 512 || info.height > 512 {
        image
            .resize_fit(512, 512, FitMode::Contain, ResizeFilter::Lanczos3)
            .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "表情包缩放失败".into()))?
    } else {
        image
    };
    let output = normalized
        .encode_png()
        .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "表情包转码失败".into()))?;
    Ok((output, "png"))
}

/// 将已保存的表情包字节转为视觉模型兼容的 Data URI：
/// GIF 动图解码首帧并缩放到 512px 以内后转 PNG，静态图直接内联。
pub(super) fn sticker_bytes_to_vision_data_uri(
    bytes: &[u8],
    filename: &str,
) -> Result<String, HttpError> {
    use base64::Engine as _;

    let mime = content_type(filename)
        .ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "表情包格式不支持识别".into()))?;
    if mime == "image/gif" {
        let limits = DecodeLimits::new()
            .max_bytes(MAX_IMAGE_BYTES)
            .max_dimensions(4096, 4096)
            .max_pixels(16_000_000);
        let frame = Image::decode_as(bytes, ImageFormat::Gif, limits)
            .map_err(|_| HttpError(StatusCode::BAD_REQUEST, "读取 GIF 首帧失败".into()))?;
        let resized = if frame.width() > 512 || frame.height() > 512 {
            frame
                .resize_fit(512, 512, FitMode::Contain, ResizeFilter::Lanczos3)
                .map_err(|_| {
                    HttpError(StatusCode::INTERNAL_SERVER_ERROR, "表情包缩放失败".into())
                })?
        } else {
            frame
        };
        let png = resized
            .encode_png()
            .map_err(|_| HttpError(StatusCode::INTERNAL_SERVER_ERROR, "GIF 转码失败".into()))?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        return Ok(format!("data:image/png;base64,{encoded}"));
    }
    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
        return Err(HttpError(
            StatusCode::BAD_REQUEST,
            "表情包格式不支持识别".into(),
        ));
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{encoded}"))
}

pub(super) fn content_type(filename: &str) -> Option<&'static str> {
    match filename.rsplit_once('.')?.1 {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        "ogg" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        _ => None,
    }
}

/// 仅校验音频文件头与基本容器格式；具体时长、编码参数与采样率由下游 TTS 服务负责校验。
pub(super) fn audio_extension(bytes: &[u8], mime: &str) -> Result<&'static str, HttpError> {
    // 部分浏览器上传本地 FLAC/WAV 文件时不会带具体 MIME 类型；
    // 仅在 MIME 为空或通用二进制流时按文件头自动嗅探，若声明的 MIME 与实际容器矛盾则直接拒绝。
    if matches!(mime, "" | "application/octet-stream") {
        for declared in ["audio/wav", "audio/ogg", "audio/flac", "audio/mpeg"] {
            if let Ok(extension) = audio_extension(bytes, declared) {
                return Ok(extension);
            }
        }
        return Err(HttpError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "无法识别参考音频格式".into(),
        ));
    }
    let extension = match mime {
        "audio/wav" | "audio/wave" | "audio/x-wav" | "audio/vnd.wave" if valid_wav(bytes) => "wav",
        "audio/mpeg" | "audio/mp3" if valid_mp3(bytes) => "mp3",
        "audio/ogg" | "application/ogg" if bytes.len() >= 28 && bytes.starts_with(b"OggS\0") => {
            "ogg"
        }
        "audio/flac" | "audio/x-flac" if bytes.len() >= 42 && bytes.starts_with(b"fLaC") => "flac",
        _ => {
            return Err(HttpError(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "参考音频仅支持内容有效的 WAV、MP3、OGG、FLAC".into(),
            ));
        }
    };
    Ok(extension)
}

fn valid_wav(bytes: &[u8]) -> bool {
    if bytes.len() < 44 || !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return false;
    }
    let mut offset = 12usize;
    let mut format = false;
    let mut data = false;
    while let Some(header) = bytes.get(offset..offset.saturating_add(8)) {
        let length = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let Some(end) = offset
            .checked_add(8)
            .and_then(|offset| offset.checked_add(length))
        else {
            return false;
        };
        if end > bytes.len() {
            return false;
        }
        if &header[..4] == b"fmt " {
            format |= length >= 16;
        }
        if &header[..4] == b"data" {
            data |= length > 0;
        }
        offset = end.saturating_add(length % 2);
    }
    format && data
}

fn valid_mp3(bytes: &[u8]) -> bool {
    let offset = if bytes.starts_with(b"ID3") {
        if bytes.len() < 10 || bytes[6..10].iter().any(|byte| byte & 0x80 != 0) {
            return false;
        }
        10 + bytes[6..10]
            .iter()
            .fold(0usize, |size, byte| (size << 7) | usize::from(*byte))
    } else {
        0
    };
    bytes.get(offset..).is_some_and(|audio| {
        audio.windows(4).take(4096).any(|frame| {
            frame[0] == 0xff
                && frame[1] & 0xe0 == 0xe0
                && frame[1] & 0x06 != 0
                && frame[1] & 0x18 != 0x08
                && frame[2] & 0xf0 != 0
                && frame[2] & 0xf0 != 0xf0
                && frame[2] & 0x0c != 0x0c
        })
    })
}

#[cfg(test)]
#[path = "../../tests/unit/api/role_media.rs"]
mod tests;
