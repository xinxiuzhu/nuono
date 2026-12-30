//! 读取收到的图片，且不向插件暴露平台凭据。
use anyhow::{Result, anyhow, ensure};
use serde_json::json;

use crate::{Bot, Event, PluginHttpClient, core::RuntimeBotRoute, media};

/// 跨平台入站图片附件引用，已绑定来源标识与原消息路由上下文。
///
/// 通过 [`Event::inbound_images`] 或 [`Event::reply_images`] 获取，
/// 调用 [`Self::read`] 即可跨平台按字节上限安全读取图片内容，无需手动拼接路由或消息 ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundImage {
    source: String,
    id: Option<String>,
    route: Option<RuntimeBotRoute>,
    message_id: Option<String>,
}

impl InboundImage {
    pub(crate) fn new(
        source: String,
        id: Option<String>,
        route: Option<RuntimeBotRoute>,
        message_id: Option<String>,
    ) -> Self {
        Self {
            source,
            id,
            route,
            message_id,
        }
    }

    /// 原始图片来源标识（HTTP(S) 链接、`base64://` 数据或平台私有资源句柄）。
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// 平台附带的文件/图片标识（若存在）。
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// 接收该图片消息的机器人路由（若事件携带）。
    #[must_use]
    pub fn route(&self) -> Option<&RuntimeBotRoute> {
        self.route.as_ref()
    }

    /// 承载该图片的原消息 ID（飞书等按消息隔离资源的平台需要）。
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        self.message_id.as_deref()
    }

    /// 按字节上限读取该入站图片内容。
    ///
    /// HTTP(S) 与 `base64://` 来源可直接读取；平台私有资源句柄自动通过绑定路由交由适配器安全下载。
    ///
    /// # Errors
    /// 超出大小上限、非合法图片格式、缺少平台路由或网络/适配器调用失败时返回错误。
    pub async fn read(
        &self,
        bot: &Bot,
        http: &PluginHttpClient,
        max_bytes: usize,
    ) -> Result<media::ImageUpload> {
        ensure!(
            max_bytes > 0 && max_bytes <= media::MAX_IMAGE_BYTES,
            "入站图片大小上限无效"
        );
        let source = self.source.trim();
        ensure!(!source.is_empty(), "入站图片来源为空");
        if direct_source(source) {
            return media::resolve_image(source, http.raw(), max_bytes).await;
        }
        let route = self
            .route
            .as_ref()
            .ok_or_else(|| anyhow!("读取平台私有图片缺少机器人路由"))?;
        bot.read_inbound_image(route, source, self.message_id.as_deref(), http, max_bytes)
            .await
    }
}

impl Event<'_> {
    /// 提取当前消息顶层携带的所有入站图片附件（不包含被引用消息里的图片）。
    #[must_use]
    pub fn inbound_images(&self) -> Vec<InboundImage> {
        let route = self.route();
        let message_id = self.message_id_str();
        self.message_segments()
            .into_iter()
            .filter_map(|segment| match segment {
                nuono_domain::MessageSegment::Image { source, id } => {
                    let raw = source.as_str().trim();
                    (!raw.is_empty()).then(|| {
                        InboundImage::new(raw.to_owned(), id, route.clone(), message_id.clone())
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// 提取被引用（回复）消息中携带的所有图片附件，自动绑定被引用消息的原消息 ID。
    #[must_use]
    pub fn reply_images(&self) -> Vec<InboundImage> {
        let Some(snapshot) = self.reply_snapshot() else {
            return Vec::new();
        };
        let route = self.route();
        let quoted_id = (!snapshot.message_id.trim().is_empty()).then_some(snapshot.message_id);
        snapshot
            .images
            .into_iter()
            .filter_map(|source| {
                let raw = source.as_str().trim();
                (!raw.is_empty()).then(|| {
                    InboundImage::new(raw.to_owned(), None, route.clone(), quoted_id.clone())
                })
            })
            .collect()
    }

    /// 按「当前消息图片优先、被引用消息图片其次」顺序返回全部可见入站图片附件。
    #[must_use]
    pub fn all_inbound_images(&self) -> Vec<InboundImage> {
        let mut images = self.inbound_images();
        images.extend(self.reply_images());
        images
    }
}

impl Bot {
    /// 读取入站图片或文件消息段中的图片内容。
    ///
    /// HTTP(S) 与 `base64://` 来源直接按字节上限读取；平台私有的资源标识则通过接收该消息的
    /// 具体适配器解析并返回图片字节流（绝不向插件暴露带平台凭据的下载链接）。
    /// 若有原始消息 ID 请一并传入（飞书等资源归属于特定消息的平台必需）。
    /// 出于安全考量，本接口拒绝读取任意本机文件路径；调用方在解码处理图片前还应自行限制图片像素尺寸。
    pub async fn read_inbound_image(
        &self,
        route: &RuntimeBotRoute,
        source: &str,
        message_id: Option<&str>,
        http: &PluginHttpClient,
        max_bytes: usize,
    ) -> Result<media::ImageUpload> {
        ensure!(
            max_bytes > 0 && max_bytes <= media::MAX_IMAGE_BYTES,
            "入站图片大小上限无效"
        );
        ensure!(
            !route.platform.trim().is_empty()
                && !route.instance_id.trim().is_empty()
                && !route.bot_self_id.trim().is_empty(),
            "入站图片缺少机器人路由"
        );
        let source = source.trim();
        ensure!(!source.is_empty(), "入站图片来源为空");
        if direct_source(source) {
            return media::resolve_image(source, http.raw(), max_bytes).await;
        }
        ensure!(
            !source.starts_with("file:")
                && !source.starts_with('/')
                && !source.starts_with('\\')
                && !source.starts_with("./")
                && !source.starts_with("../")
                && !(source.as_bytes().get(1) == Some(&b':')
                    && source.as_bytes()[0].is_ascii_alphabetic()),
            "入站图片不接受本机文件路径"
        );
        let onebot = route.platform == "onebot";
        let action = if onebot {
            json!({"action":"get_image", "params":{"file":source}})
        } else {
            json!({"action":"read_inbound_media", "params":{
                "source":source, "message_id":message_id, "max_bytes":max_bytes
            }})
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            self.call_routed(route, action),
        )
        .await
        .map_err(|_| anyhow!("读取入站图片超时"))??;

        if onebot {
            let data = result.get("data").unwrap_or(&result);
            let source = ["url", "file", "base64"]
                .into_iter()
                .filter_map(|key| data.get(key).and_then(|value| value.as_str()))
                .find(|value| direct_source(value))
                .ok_or_else(|| anyhow!("OneBot 未返回可下载的图片内容"))?;
            return media::resolve_image(source, http.raw(), max_bytes).await;
        }

        let encoded = result
            .get("base64")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow!("平台未返回入站图片内容"))?;
        ensure!(
            encoded.len() <= max_bytes.div_ceil(3).saturating_mul(4),
            "图片超过大小上限"
        );
        media::resolve_image(&format!("base64://{encoded}"), http.raw(), max_bytes).await
    }
}

fn direct_source(source: &str) -> bool {
    source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("base64://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::waiter::WaitManager;
    use crate::core::{RuntimeActionRouter, event_bus::EventBus, onebot_client::ApiClient};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use nuono_app::transport::RuntimeActionSink;
    use std::sync::{Arc, Mutex};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";
    struct Sink {
        calls: Mutex<Vec<serde_json::Value>>,
        response: serde_json::Value,
    }
    #[async_trait::async_trait]
    impl RuntimeActionSink for Sink {
        async fn send_action(&self, _: serde_json::Value) -> crate::NuonoResult<()> {
            Ok(())
        }
        async fn call_action(
            &self,
            action: serde_json::Value,
        ) -> crate::NuonoResult<serde_json::Value> {
            self.calls.lock().unwrap().push(action);
            Ok(self.response.clone())
        }
    }
    fn fixture(platform: &str, response: serde_json::Value) -> (Bot, RuntimeBotRoute, Arc<Sink>) {
        let route = RuntimeBotRoute::new(platform, "exact-instance", "exact-bot");
        let sink = Arc::new(Sink {
            calls: Mutex::new(Vec::new()),
            response,
        });
        let router = Arc::new(RuntimeActionRouter::new());
        router.register(route.clone(), sink.clone());
        let bot = Bot::new(
            0,
            Arc::new(EventBus::new()),
            Arc::new(WaitManager::new()),
            Arc::new(ApiClient::new()),
            None,
            None,
        )
        .with_action_router(router);
        (bot, route, sink)
    }

    #[tokio::test]
    async fn handles_use_exact_route_and_pass_original_message_context() {
        let (bot, route, sink) = fixture("feishu", json!({"base64":STANDARD.encode(PNG)}));
        let image = bot
            .read_inbound_image(
                &route,
                "image_key:img_fixture",
                Some("om_original"),
                &PluginHttpClient::new(),
                1024,
            )
            .await
            .unwrap();
        assert_eq!(image.bytes, PNG);
        assert_eq!(image.content_type, "image/png");
        assert_eq!(
            sink.calls.lock().unwrap()[0],
            json!({"action":"read_inbound_media","params":{
                "source":"image_key:img_fixture","message_id":"om_original","max_bytes":1024
            }})
        );
    }

    #[tokio::test]
    async fn rejects_local_sources_and_invalid_or_oversize_adapter_content() {
        let (bot, route, sink) = fixture("telegram", json!({"base64":STANDARD.encode(PNG)}));
        let http = PluginHttpClient::new();
        for source in [
            "file:///etc/passwd",
            "/etc/passwd",
            "../private",
            "C:\\private",
        ] {
            assert!(
                bot.read_inbound_image(&route, source, None, &http, 1024)
                    .await
                    .is_err()
            );
        }
        assert!(sink.calls.lock().unwrap().is_empty());
        assert!(
            bot.read_inbound_image(&route, "file_id:fixture", None, &http, 4)
                .await
                .is_err()
        );
        let (bot, route, _) = fixture(
            "telegram",
            json!({"base64":STANDARD.encode(b"not an image")}),
        );
        assert!(
            bot.read_inbound_image(&route, "file_id:fixture", None, &http, 1024)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn base64_bypasses_adapter_and_onebot_only_accepts_downloadable_result() {
        let (bot, route, sink) = fixture("onebot", json!({"data":{"file":"/remote/private"}}));
        let http = PluginHttpClient::new();
        let source = format!("base64://{}", STANDARD.encode(PNG));
        assert_eq!(
            bot.read_inbound_image(&route, &source, None, &http, 1024)
                .await
                .unwrap()
                .bytes,
            PNG
        );
        assert!(sink.calls.lock().unwrap().is_empty());
        assert!(
            bot.read_inbound_image(&route, "opaque-file", None, &http, 1024)
                .await
                .is_err()
        );
        assert_eq!(sink.calls.lock().unwrap()[0]["action"], "get_image");
    }

    #[tokio::test]
    async fn public_http_images_use_bounded_status_checked_reads() {
        let app = axum::Router::new()
            .route("/image", axum::routing::get(|| async { PNG }))
            .route(
                "/missing",
                axum::routing::get(|| async { (axum::http::StatusCode::NOT_FOUND, PNG) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (bot, route, sink) = fixture("discord", json!({}));
        let http = PluginHttpClient::new();
        let image = bot
            .read_inbound_image(&route, &format!("{base}/image"), None, &http, 1024)
            .await
            .unwrap();
        assert_eq!(image.bytes, PNG);
        assert!(
            bot.read_inbound_image(&route, &format!("{base}/image"), None, &http, 4)
                .await
                .is_err()
        );
        assert!(
            bot.read_inbound_image(&route, &format!("{base}/missing"), None, &http, 1024)
                .await
                .is_err()
        );
        assert!(sink.calls.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn event_inbound_images_and_reply_images_read_with_bound_context() {
        let (bot, route, sink) = fixture("feishu", json!({"base64": STANDARD.encode(PNG)}));
        let http = PluginHttpClient::new();
        let raw = json!({
            "post_type": "message",
            "message_type": "group",
            "message_id": "om_current",
            "route": {
                "platform": route.platform,
                "instance_id": route.instance_id,
                "bot_self_id": route.bot_self_id
            },
            "message": [
                {
                    "type": "reply",
                    "data": {
                        "id": "om_quoted",
                        "text": "原图",
                        "images": ["image_key:quoted_img"]
                    }
                },
                {
                    "type": "image",
                    "data": {
                        "file": format!("base64://{}", STANDARD.encode(PNG))
                    }
                }
            ]
        });
        let event = Event::new(&raw);

        let top = event.inbound_images();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].message_id(), Some("om_current"));
        assert_eq!(top[0].read(&bot, &http, 1024).await.unwrap().bytes, PNG);
        assert!(sink.calls.lock().unwrap().is_empty());

        let quoted = event.reply_images();
        assert_eq!(quoted.len(), 1);
        assert_eq!(quoted[0].source(), "image_key:quoted_img");
        assert_eq!(quoted[0].message_id(), Some("om_quoted"));
        assert_eq!(quoted[0].read(&bot, &http, 1024).await.unwrap().bytes, PNG);
        assert_eq!(
            sink.calls.lock().unwrap()[0]["params"]["message_id"],
            "om_quoted"
        );
        assert_eq!(event.all_inbound_images().len(), 2);
    }
}
