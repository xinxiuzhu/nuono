//! 宿主侧模型图片预处理：在发往大模型前把远端 HTTP(S) 图片链接安全下载并转为 `data:` Base64 内联，
//! 彻底解决 QQ `multimedia.nt.qq.com.cn` 等防盗链/海外不可达链接导致模型 HTTP 400，以及历史过期图片毒害整段群聊上下文的问题。

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base64::Engine;
use nuono_ai::{AiError, AiService, ChatRequest, ChatResponse, ChatStreamChunk, MessageRole};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use tokio::sync::mpsc;
use tracing::warn;

use super::web::{WebProxyMode, WebSettings, http as web_http};

const IMAGE_TIMEOUT_SECS: u64 = 8;
const MAX_REDIRECTS: usize = 3;
/// 单张原图最大 4 MiB（Base64 约 5.33 MiB，留足余量低于下游 8 MiB 限制）。
const MAX_SINGLE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// 单次请求累计内联图片总字符预算 12 MiB（低于下游 16 MiB 限制）。
const MAX_TOTAL_INLINE_BYTES: usize = 12 * 1024 * 1024;
const CACHE_CAPACITY: usize = 64;
const CACHE_OK_TTL: Duration = Duration::from_secs(300);
const CACHE_ERR_TTL: Duration = Duration::from_secs(60);
const SKIPPED_IMAGE_NOTICE: &str = "[部分图片链接已过期或无法下载，已跳过]";

#[derive(Clone)]
struct CacheEntry {
    value: Result<String, ()>,
    expires_at: Instant,
}

fn image_cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(url: &str) -> Option<Result<String, ()>> {
    let now = Instant::now();
    let mut guard = image_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.get(url) {
        if entry.expires_at > now {
            return Some(entry.value.clone());
        }
        guard.remove(url);
    }
    None
}

fn cache_put(url: &str, value: Result<String, ()>) {
    let now = Instant::now();
    let ttl = if value.is_ok() {
        CACHE_OK_TTL
    } else {
        CACHE_ERR_TTL
    };
    let mut guard = image_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, entry| entry.expires_at > now);
    if guard.len() >= CACHE_CAPACITY
        && let Some(oldest_key) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.expires_at)
            .map(|(k, _)| k.clone())
    {
        guard.remove(&oldest_key);
    }
    guard.insert(
        url.to_owned(),
        CacheEntry {
            value,
            expires_at: now + ttl,
        },
    );
}

/// 包装真实 `AiService`：发送前在宿主侧下载并内联用户消息中的远端图片 URL，下载失败则安全剥离死链。
pub(crate) struct ImageResolvingAiService<S> {
    inner: S,
}

impl<S> ImageResolvingAiService<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<S: AiService + Send + Sync> AiService for ImageResolvingAiService<S> {
    async fn chat(&self, mut request: ChatRequest) -> Result<ChatResponse, AiError> {
        prepare_request_images(&mut request, fetch_and_inline_image).await;
        self.inner.chat(request).await
    }

    async fn chat_stream(
        &self,
        mut request: ChatRequest,
    ) -> Result<mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        prepare_request_images(&mut request, fetch_and_inline_image).await;
        self.inner.chat_stream(request).await
    }

    fn count_tokens(&self, text: &str) -> usize {
        self.inner.count_tokens(text)
    }

    fn service_name(&self) -> &str {
        self.inner.service_name()
    }
}

/// 按最新消息优先的顺序处理用户消息图片，确保最新提问里的图片优先占用内联预算；
/// 已过期或无法下载的远端图片链接会被移除，绝不把死链发往模型触发 HTTP 400。
async fn prepare_request_images<F, Fut>(request: &mut ChatRequest, fetcher: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let mut total_bytes: usize = request
        .messages
        .iter()
        .filter(|m| m.role != MessageRole::User)
        .flat_map(|m| m.images.iter())
        .map(String::len)
        .sum();

    for message in request.messages.iter_mut().rev() {
        if message.role != MessageRole::User || message.images.is_empty() {
            continue;
        }
        let original = std::mem::take(&mut message.images);
        let mut resolved = Vec::with_capacity(original.len());
        let mut skipped = false;

        for source in original {
            if source.starts_with("data:") {
                if total_bytes.saturating_add(source.len()) <= MAX_TOTAL_INLINE_BYTES {
                    total_bytes = total_bytes.saturating_add(source.len());
                    resolved.push(source);
                } else {
                    skipped = true;
                }
                continue;
            }
            if !is_http_url(&source) {
                skipped = true;
                continue;
            }
            match fetcher(source.clone()).await {
                Ok(data_uri) => {
                    if total_bytes.saturating_add(data_uri.len()) <= MAX_TOTAL_INLINE_BYTES {
                        total_bytes = total_bytes.saturating_add(data_uri.len());
                        resolved.push(data_uri);
                    } else {
                        skipped = true;
                    }
                }
                Err(reason) => {
                    warn!(reason = %reason, "跳过无法在宿主侧下载的模型图片链接");
                    skipped = true;
                }
            }
        }

        message.images = resolved;
        if skipped && !message.content.contains(SKIPPED_IMAGE_NOTICE) {
            if !message.content.is_empty() {
                message.content.push('\n');
            }
            message.content.push_str(SKIPPED_IMAGE_NOTICE);
        }
    }
}

fn is_http_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// 优先根据二进制魔数识别图片类型，防止站点返回 200 OK 的 HTML 过期提示页被误当图片发给模型。
fn detect_image_mime(bytes: &[u8], content_type: Option<&str>) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    // 魔数未命中时，仅在头部未明显是文本/HTML 且 Content-Type 明确为支持的图片类型时放行。
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(16)
        .collect::<Vec<_>>();
    if trimmed.starts_with(b"<") || trimmed.starts_with(b"{") {
        return None;
    }
    let ct = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    match ct.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

/// 从内联 `data:` URI 或已验证的公网 HTTP(S) 图片链接安全读取图片字节，供图生图参考图复用。
pub(crate) async fn fetch_image_bytes(source: &str) -> Result<(String, Vec<u8>), String> {
    let data_uri = if source.starts_with("data:") {
        source.to_string()
    } else if is_http_url(source) {
        fetch_and_inline_image(source.to_string()).await?
    } else {
        return Err("不支持的参考图来源格式".into());
    };
    let rest = data_uri
        .strip_prefix("data:")
        .ok_or_else(|| "参考图数据格式无效".to_string())?;
    let (meta, b64) = rest
        .split_once(";base64,")
        .ok_or_else(|| "参考图缺少 Base64 数据".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| "参考图 Base64 解码失败".to_string())?;
    let mime = nuono_ai::image_gen::detect_image_format(&bytes)
        .map(|(m, _)| m.to_string())
        .or_else(|| (!meta.trim().is_empty()).then(|| meta.trim().to_string()))
        .ok_or_else(|| "参考图不是受支持的 PNG/JPEG/WebP 图片".to_string())?;
    Ok((mime, bytes))
}

async fn fetch_and_inline_image(raw_url: String) -> Result<String, String> {
    if let Some(cached) = cache_get(&raw_url) {
        return cached.map_err(|()| "图片近期下载失败（缓存跳过）".into());
    }
    let result = download_public_image(&raw_url).await;
    match &result {
        Ok(uri) => cache_put(&raw_url, Ok(uri.clone())),
        Err(_) => cache_put(&raw_url, Err(())),
    }
    result
}

async fn download_public_image(raw_url: &str) -> Result<String, String> {
    let settings = WebSettings {
        proxy_mode: WebProxyMode::Direct,
        timeout_secs: IMAGE_TIMEOUT_SECS,
        ..WebSettings::default()
    };
    let mut current =
        web_http::public_url(raw_url).map_err(|_| "图片地址非安全公网 URL".to_owned())?;

    for hop in 0..=MAX_REDIRECTS {
        let client = web_http::pinned_client(&current, &settings)
            .await
            .map_err(|e| format!("图片目标域名解析或连接校验失败: {e}"))?;
        let response = client
            .get(current.clone())
            .header(
                ACCEPT,
                "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.8",
            )
            .send()
            .await
            .map_err(|e| format!("下载图片网络失败: {e}"))?;

        if response.status().is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err("图片重定向次数过多".into());
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "图片重定向缺少目标地址".to_owned())?;
            current = web_http::redirect_target(&current, location)
                .map_err(|_| "图片重定向目标不安全".to_owned())?;
            continue;
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = web_http::response_bytes(response, MAX_SINGLE_IMAGE_BYTES)
            .await
            .map_err(|e| format!("读取图片响应失败: {e}"))?;
        let mime = detect_image_mime(&bytes, content_type.as_deref())
            .ok_or_else(|| "响应内容不是受支持的 PNG/JPEG/WebP/GIF 图片".to_owned())?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok(format!("data:{mime};base64,{encoded}"));
    }

    Err("图片下载未完成".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_ai::ChatMessage;

    #[test]
    fn detect_image_mime_recognizes_magic_bytes_and_rejects_html_error_pages() {
        assert_eq!(
            detect_image_mime(b"\x89PNG\r\n\x1a\nxxxx", Some("application/octet-stream")),
            Some("image/png")
        );
        assert_eq!(
            detect_image_mime(b"\xFF\xD8\xFF\xE0xxxx", None),
            Some("image/jpeg")
        );
        assert_eq!(detect_image_mime(b"GIF89axxxx", None), Some("image/gif"));
        assert_eq!(
            detect_image_mime(b"RIFF\x00\x00\x00\x00WEBP", None),
            Some("image/webp")
        );
        // 哪怕服务端错误标成 image/png，HTML 报错页也必须被拦下
        assert_eq!(
            detect_image_mime(b"<html><body>expired</body></html>", Some("image/png")),
            None
        );
    }

    #[tokio::test]
    async fn prepare_request_images_inlines_ok_urls_and_strips_expired_ones() {
        let existing_data = "data:image/png;base64,iVBORw0KGgo=".to_owned();
        let mut req = ChatRequest::new(vec![
            ChatMessage::user("更早一条带过期图的消息")
                .with_images(vec!["https://multimedia.nt.qq.com.cn/expired".into()]),
            ChatMessage::user("最新带正常图和已内联图").with_images(vec![
                "https://multimedia.nt.qq.com.cn/fresh".into(),
                existing_data.clone(),
            ]),
        ]);

        prepare_request_images(&mut req, |url| async move {
            if url.ends_with("/fresh") {
                Ok("data:image/jpeg;base64,/9j/".into())
            } else {
                Err("HTTP 403".into())
            }
        })
        .await;

        // 过期链接被彻底移除并附上提示，不会毒害整段群聊历史
        assert!(req.messages[0].images.is_empty());
        assert!(req.messages[0].content.contains(SKIPPED_IMAGE_NOTICE));
        // 新图被成功内联为 data URI，原 data URI 保留
        assert_eq!(
            req.messages[1].images,
            vec!["data:image/jpeg;base64,/9j/".to_owned(), existing_data]
        );
        assert!(!req.messages[1].content.contains(SKIPPED_IMAGE_NOTICE));
    }
}
