//! 跨平台按消息 ID 反查历史消息详情。
//!
//! 适配器支持反查（如 `OneBot` `get_msg`）时返回规范化的 [`FetchedMessage`]；
//! 明确不支持反查的平台（如 QQ 官方）返回 [`MessageLookup::Unsupported`]。

use crate::api::Bot;
use crate::core::RuntimeBotRoute;
use crate::error::{NuonoError, Result};
use nuono_domain::{FileSource, MessageSegment};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const MESSAGE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);

/// 跨平台消息反查结果。
///
/// 显式区分“反查成功（`Available`）”与“目标平台不支持消息反查（`Unsupported`）”；
/// 路由未连接、参数非法、超时或底层网络异常仍以 `Err` 返回。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MessageLookup {
    Available(FetchedMessage),
    Unsupported,
}

/// 跨平台反查得到的消息详情。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FetchedMessage {
    pub message_id: String,
    /// 提取出的纯文本内容（无文本时为空字符串，例如纯图片消息）。
    pub text: String,
    /// 发送者原生字符串 ID（若平台返回）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// 发送者昵称或名片（若平台返回）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// 规范化后的消息段列表（若平台返回结构化消息段）。
    #[serde(default)]
    pub segments: Vec<MessageSegment>,
    /// 平台原始响应负载，供需要读取平台特有字段的调用方使用。
    #[serde(default)]
    pub raw: Value,
}

impl Bot {
    /// 按精确的机器人路由与原生字符串消息 ID 反查历史消息（例如补齐引用消息正文）。
    ///
    /// `OneBot` 平台内部自动映射到标准 `get_msg`；不支持消息反查的平台（如 QQ 官方）
    /// 返回 `Ok(MessageLookup::Unsupported)`。
    ///
    /// # Errors
    /// 若 `route` 缺少完整字段、`message_id` 为空、请求超时、目标路由未连接或适配器返回异常，则返回错误。
    pub async fn get_message(
        &self,
        route: &RuntimeBotRoute,
        message_id: &str,
    ) -> Result<MessageLookup> {
        if route.platform.trim().is_empty()
            || route.instance_id.trim().is_empty()
            || route.bot_self_id.trim().is_empty()
        {
            return Err(NuonoError::Validation(
                "反查消息缺少完整的机器人路由".into(),
            ));
        }
        let message_id = message_id.trim();
        if message_id.is_empty() {
            return Err(NuonoError::Validation(
                "反查消息的 message_id 不能为空".into(),
            ));
        }

        let response = tokio::time::timeout(
            MESSAGE_LOOKUP_TIMEOUT,
            self.call_routed(
                route,
                json!({
                    "action": "get_message",
                    "params": { "message_id": message_id }
                }),
            ),
        )
        .await
        .map_err(|_| NuonoError::Timeout("反查消息超时".into()))?;

        let value = match response {
            Ok(value) => value,
            Err(NuonoError::NotImplemented(_)) => return Ok(MessageLookup::Unsupported),
            Err(error) => return Err(error),
        };

        if value
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("unsupported"))
        {
            return Ok(MessageLookup::Unsupported);
        }

        Ok(MessageLookup::Available(parse_fetched_message(
            message_id, value,
        )))
    }
}

fn parse_fetched_message(requested_id: &str, value: Value) -> FetchedMessage {
    // 兼容两种返回外形：
    // 1. 平台适配器已按统一格式包装为 `{ "status": "available", "message": { ... } }` 或直接字段；
    // 2. OneBot `get_msg` 原生响应 `{ "message_id": ..., "raw_message": ..., "message": [...], "sender": {...} }`。
    let payload = if value.get("status").and_then(Value::as_str) == Some("available") {
        value.get("data").unwrap_or(&value)
    } else {
        &value
    };

    let message_id = exact_string(payload.get("message_id"))
        .or_else(|| exact_string(payload.get("id")))
        .unwrap_or_else(|| requested_id.to_owned());

    let segments = payload
        .get("segments")
        .or_else(|| payload.get("message"))
        .and_then(Value::as_array)
        .map_or_default(|items| items.iter().filter_map(parse_segment).collect::<Vec<_>>());

    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            if !segments.is_empty() {
                let extracted = segments_plain_text(&segments);
                if !extracted.is_empty() {
                    return Some(extracted);
                }
            }
            payload
                .get("raw_message")
                .or_else(|| payload.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let sender = payload.get("sender");
    let sender_id = exact_string(payload.get("sender_id"))
        .or_else(|| exact_string(sender.and_then(|s| s.get("user_id"))))
        .or_else(|| exact_string(payload.get("user_id")));
    let sender_name = payload
        .get("sender_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            sender
                .and_then(|s| s.get("card").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            sender
                .and_then(|s| s.get("nickname").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        });

    let raw = payload.get("raw").cloned().unwrap_or(value);
    FetchedMessage {
        message_id,
        text,
        sender_id,
        sender_name,
        segments,
        raw,
    }
}

fn parse_segment(value: &Value) -> Option<MessageSegment> {
    let kind = value.get("type").and_then(Value::as_str)?;
    let data = value.get("data").unwrap_or(&Value::Null);
    Some(match kind {
        "text" => MessageSegment::Text {
            text: data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        "at" | "mention" => {
            let user_id = exact_string(data.get("qq").or_else(|| data.get("user_id")))?;
            MessageSegment::At { user_id }
        }
        "image" => {
            let source = data
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| data.get("file").and_then(Value::as_str))
                .unwrap_or_default();
            MessageSegment::Image {
                source: FileSource::from_wire(source),
                id: exact_string(data.get("file_id")),
            }
        }
        "reply" => MessageSegment::Reply {
            message_id: exact_string(data.get("id").or_else(|| data.get("message_id")))?,
            text: data.get("text").and_then(Value::as_str).map(str::to_owned),
            sender_id: exact_string(data.get("sender_id")),
            images: data
                .get("images")
                .and_then(Value::as_array)
                .map_or_default(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(FileSource::from_wire)
                        .collect()
                }),
        },
        "file" => MessageSegment::File {
            name: data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            source: FileSource::from_wire(
                data.get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
        },
        "record" | "voice" => MessageSegment::Record {
            source: FileSource::from_wire(
                data.get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
        },
        "video" => MessageSegment::Video {
            source: FileSource::from_wire(
                data.get("url")
                    .or_else(|| data.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
        },
        other => MessageSegment::Unknown {
            kind: other.to_owned(),
            data: data.clone(),
        },
    })
}

fn segments_plain_text(segments: &[MessageSegment]) -> String {
    let mut out = String::new();
    for segment in segments {
        if let MessageSegment::Text { text } = segment {
            out.push_str(text);
        }
    }
    out
}

fn exact_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.trim().is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::WaitManager,
        core::{RuntimeActionRouter, event_bus::EventBus, onebot_client::ApiClient},
    };
    use async_trait::async_trait;
    use nuono_app::transport::RuntimeActionSink;
    use std::sync::{Arc, Mutex};

    struct RecordingSink {
        calls: Mutex<Vec<Value>>,
        result: Mutex<Result<Value>>,
    }

    #[async_trait]
    impl RuntimeActionSink for RecordingSink {
        async fn send_action(&self, _: Value) -> Result<()> {
            Ok(())
        }

        async fn call_action(&self, action: Value) -> Result<Value> {
            self.calls.lock().unwrap().push(action);
            match &*self.result.lock().unwrap() {
                Ok(value) => Ok(value.clone()),
                Err(NuonoError::NotImplemented(msg)) => {
                    Err(NuonoError::NotImplemented(msg.clone()))
                }
                Err(other) => Err(NuonoError::Platform(other.to_string())),
            }
        }
    }

    fn fixture(
        platform: &str,
        response: Result<Value>,
    ) -> (Bot, RuntimeBotRoute, Arc<RecordingSink>) {
        let route = RuntimeBotRoute::new(platform, "inst-1", "10001");
        let sink = Arc::new(RecordingSink {
            calls: Mutex::default(),
            result: Mutex::new(response),
        });
        let router = Arc::new(RuntimeActionRouter::new());
        router.register(route.clone(), sink.clone());
        let bot = Bot::new(
            10001,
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
    async fn parses_onebot_message_lookup_response_with_segments_and_sender() {
        let (bot, route, sink) = fixture(
            "onebot",
            Ok(json!({
                "message_id": 998877,
                "raw_message": "[CQ:image,file=a.png] 被引用的原文",
                "message": [
                    {"type": "image", "data": {"url": "https://example.com/a.png"}},
                    {"type": "text", "data": {"text": "被引用的原文"}}
                ],
                "sender": {"user_id": 42, "nickname": "小诺"}
            })),
        );

        let MessageLookup::Available(msg) = bot.get_message(&route, "998877").await.unwrap() else {
            panic!("OneBot 应返回 Available");
        };
        assert_eq!(msg.message_id, "998877");
        assert_eq!(msg.text, "被引用的原文");
        assert_eq!(msg.sender_id.as_deref(), Some("42"));
        assert_eq!(msg.sender_name.as_deref(), Some("小诺"));
        assert_eq!(msg.segments.len(), 2);
        assert_eq!(
            sink.calls.lock().unwrap()[0],
            json!({"action": "get_message", "params": {"message_id": "998877"}})
        );
    }

    #[tokio::test]
    async fn returns_unsupported_for_qq_official_status_or_not_implemented() {
        let (bot, route, _) = fixture("qq_official", Ok(json!({"status": "unsupported"})));
        assert!(matches!(
            bot.get_message(&route, "msg-opaque-1").await.unwrap(),
            MessageLookup::Unsupported
        ));

        let (bot2, route2, _) = fixture(
            "qq_official",
            Err(NuonoError::NotImplemented("不支持反查".into())),
        );
        assert!(matches!(
            bot2.get_message(&route2, "msg-opaque-2").await.unwrap(),
            MessageLookup::Unsupported
        ));
    }

    #[tokio::test]
    async fn rejects_empty_route_or_message_id_without_calling_sink() {
        let (bot, route, sink) = fixture("onebot", Ok(json!({})));
        assert!(bot.get_message(&route, "   ").await.is_err());
        let bad_route = RuntimeBotRoute::new("onebot", "", "10001");
        assert!(bot.get_message(&bad_route, "123").await.is_err());
        assert!(sink.calls.lock().unwrap().is_empty());
    }
}
