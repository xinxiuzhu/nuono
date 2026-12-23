//! 宿主级入站引用消息快照自动补齐。
//!
//! 不同聊天平台的引用（回复）原包形态并不一致：QQ 官方、Telegram、Discord 等平台在入站事件中
//! 直接携带被引用消息的正文或图片，而 OneBot v11 的 `reply` 段仅包含 `{"id": "..."}`。
//! 本模块在消息进入插件、触发器、等待会话与 AI 管线之前，对缺少快照的 `Reply` 段按需调用一次
//! 统一 `get_message` 动作（OneBot 自动映射为 `get_msg`），并将补齐结果同步写回领域事件、
//! 运行时 JSON 与统一事件。所有反查均受超时与数量上限约束且严格 fail-open，绝不阻塞或丢弃正常消息。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use nuono_app::platform::{UnifiedEvent, UnifiedSegment};
use nuono_domain::{DomainEvent, DomainEventKind, FileSource, MessageSegment};
use nuono_plugin::FetchedMessage;
use serde_json::{Value, json};
use tracing::debug;

use super::event_kernel::{RuntimeActionSink, RuntimeEventContext};
use super::{RuntimeActionRouter, RuntimeBotRoute};

/// 单次引用反查的硬超时上限，防止慢协议端拖慢入站消息分发。
const REPLY_ENRICH_TIMEOUT: Duration = Duration::from_secs(2);
/// 单条消息最多自动反查的唯一引用消息数量（常规消息至多 1 条）。
const MAX_ENRICH_REPLIES_PER_EVENT: usize = 3;
/// 单条被引用消息快照最多保留的图片数量。
const MAX_ENRICH_IMAGES_PER_REPLY: usize = 16;
/// 被引用消息本身是合并转发卡片时，展开内容的额外反查次数上限。
const MAX_ENRICH_FORWARD_FETCHES: usize = 4;
/// 合并转发展开的嵌套层数上限（卡片 -> 聊天记录 -> 子转发）。
const MAX_ENRICH_FORWARD_DEPTH: usize = 2;
/// 引用快照从合并转发中提取正文的字符上限。
const MAX_ENRICH_FORWARD_TEXT_CHARS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnrichedReplySnapshot {
    text: Option<String>,
    sender_id: Option<String>,
    images: Vec<FileSource>,
}

impl EnrichedReplySnapshot {
    fn is_populated(&self) -> bool {
        self.text.is_some() || self.sender_id.is_some() || !self.images.is_empty()
    }
}

/// 为当前入站消息上下文补齐缺少快照的 `Reply` 段。
pub(crate) async fn enrich_runtime_context(
    action_router: &RuntimeActionRouter,
    ctx: &mut RuntimeEventContext<'_>,
) {
    if !ctx.is_message {
        return;
    }
    enrich_inbound_message(
        action_router,
        ctx.action_sink.as_ref(),
        ctx.bot_id,
        &mut ctx.event,
        &mut ctx.domain_event,
        ctx.unified_event.as_mut(),
    )
    .await;
}

/// 针对单个入站消息事件执行引用快照补齐（零开销短路非引用消息与已含快照的消息）。
pub(crate) async fn enrich_inbound_message(
    action_router: &RuntimeActionRouter,
    action_sink: Option<&Arc<dyn RuntimeActionSink>>,
    bot_id: i64,
    runtime_event: &mut Value,
    domain_event: &mut Option<DomainEvent>,
    unified_event: Option<&mut UnifiedEvent>,
) {
    let pending_ids = collect_unenriched_reply_ids(
        domain_event.as_ref(),
        runtime_event,
        unified_event.as_deref(),
    );
    if pending_ids.is_empty() {
        return;
    }

    let route = resolve_route(runtime_event, domain_event.as_ref(), bot_id);
    let can_route = action_router.contains(&route);
    if !can_route && action_sink.is_none() {
        return;
    }

    let mut resolved = HashMap::with_capacity(pending_ids.len());
    for reply_id in pending_ids {
        if let Some(snapshot) =
            lookup_reply_snapshot(action_router, action_sink, &route, can_route, &reply_id).await
        {
            resolved.insert(reply_id, snapshot);
        }
    }
    if resolved.is_empty() {
        return;
    }

    let mut domain_updated = false;
    if let Some(domain) = domain_event.as_mut() {
        domain_updated = apply_to_domain_event(domain, &resolved);
    }
    if let Some(unified) = unified_event {
        apply_to_unified_event(unified, &resolved);
    }
    apply_to_runtime_event(runtime_event, domain_event.as_ref(), &resolved);
    if domain_updated
        && runtime_event
            .get("domain_event")
            .is_some_and(|value| !value.is_null())
        && let Some(domain) = domain_event.as_ref()
        && let Ok(serialized) = serde_json::to_value(domain)
    {
        runtime_event["domain_event"] = serialized;
    }
}

fn collect_unenriched_reply_ids(
    domain_event: Option<&DomainEvent>,
    runtime_event: &Value,
    unified_event: Option<&UnifiedEvent>,
) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push_id = |raw_id: &str| {
        let trimmed = raw_id.trim();
        if !trimmed.is_empty()
            && ids.len() < MAX_ENRICH_REPLIES_PER_EVENT
            && !ids.iter().any(|existing: &String| existing == trimmed)
        {
            ids.push(trimmed.to_owned());
        }
    };

    if let Some(domain) = domain_event
        && let DomainEventKind::Message(message) = &domain.kind
    {
        for segment in &message.segments {
            if let MessageSegment::Reply {
                message_id,
                text,
                sender_id,
                images,
            } = segment
                && text.is_none()
                && sender_id.is_none()
                && images.is_empty()
            {
                push_id(message_id);
            }
        }
    }

    if let Some(UnifiedEvent::Message(message)) = unified_event {
        for segment in &message.segments {
            if let UnifiedSegment::Reply {
                message_id,
                text,
                sender_id,
                images,
            } = segment
                && text.is_none()
                && sender_id.is_none()
                && images.is_empty()
            {
                push_id(message_id);
            }
        }
    }

    if domain_event.is_none() && unified_event.is_none() {
        for segment in nuono_plugin::Event::new(runtime_event).message_segments() {
            if let MessageSegment::Reply {
                message_id,
                text,
                sender_id,
                images,
            } = segment
                && text.is_none()
                && sender_id.is_none()
                && images.is_empty()
            {
                push_id(&message_id);
            }
        }
    }

    ids
}

fn resolve_route(
    runtime_event: &Value,
    domain_event: Option<&DomainEvent>,
    bot_id: i64,
) -> RuntimeBotRoute {
    if let Some(route) = runtime_event
        .get("route")
        .cloned()
        .and_then(|value| serde_json::from_value::<RuntimeBotRoute>(value).ok())
    {
        return route;
    }
    if let Some(domain) = domain_event {
        return RuntimeBotRoute::new(
            domain.bot.platform().as_str(),
            domain.bot.instance_id.as_str(),
            domain.bot.account_id.value().as_str(),
        );
    }
    RuntimeBotRoute::new("onebot", bot_id.to_string(), bot_id.to_string())
}

async fn lookup_reply_snapshot(
    action_router: &RuntimeActionRouter,
    action_sink: Option<&Arc<dyn RuntimeActionSink>>,
    route: &RuntimeBotRoute,
    can_route: bool,
    reply_id: &str,
) -> Option<EnrichedReplySnapshot> {
    let payload = json!({
        "action": "get_message",
        "params": { "message_id": reply_id }
    });

    let result = if can_route {
        tokio::time::timeout(REPLY_ENRICH_TIMEOUT, action_router.call(route, payload)).await
    } else {
        let sink = action_sink?;
        tokio::time::timeout(REPLY_ENRICH_TIMEOUT, sink.call_action(payload)).await
    };

    let value = match result {
        Ok(Ok(value)) => value,
        Ok(Err(crate::error::NuonoError::NotImplemented(_))) => return None,
        Ok(Err(error)) => {
            debug!(
                platform = %route.platform,
                reply_id = %reply_id,
                %error,
                "入站引用消息自动反查失败，已保持原样放行"
            );
            return None;
        }
        Err(_) => {
            debug!(
                platform = %route.platform,
                reply_id = %reply_id,
                timeout_ms = REPLY_ENRICH_TIMEOUT.as_millis() as u64,
                "入站引用消息自动反查超时，已保持原样放行"
            );
            return None;
        }
    };

    if value
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("unsupported"))
    {
        return None;
    }

    let fetched = FetchedMessage::from_platform_value(reply_id, value);
    let mut text = {
        let trimmed = fetched.text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let sender_id = fetched
        .sender_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let mut images: Vec<FileSource> = fetched.image_sources();

    // 被引用的消息本身可能就是合并转发卡片：卡片内容里没有顶层图片/正文，
    // 需要沿转发 ID 再反查一次聊天记录，把其中每一张图片都并入引用快照，
    // 这样插件侧（如角色面板图上传）才能从引用里读到全部图片。
    if let Some((forward_text, forward_images)) = expand_reply_forward_content(
        action_router,
        action_sink,
        route,
        can_route,
        &fetched.segments,
    )
    .await
    {
        if text.is_none() && !forward_text.trim().is_empty() {
            text = Some(forward_text.trim().to_owned());
        }
        for image in forward_images {
            if !images.contains(&image) {
                images.push(image);
            }
        }
    }

    let images: Vec<FileSource> = images
        .into_iter()
        .take(MAX_ENRICH_IMAGES_PER_REPLY)
        .collect();

    let snapshot = EnrichedReplySnapshot {
        text,
        sender_id,
        images,
    };
    snapshot.is_populated().then_some(snapshot)
}

/// 展开被引用消息里的合并转发：返回聊天记录中的正文与图片。
///
/// 只处理 forward / node / forward_msg 段，按 get_forward_msg 反查内容；
/// 任何一步失败都 fail-open 返回已收集到的部分，不影响引用快照其它字段。
async fn expand_reply_forward_content(
    action_router: &RuntimeActionRouter,
    action_sink: Option<&Arc<dyn RuntimeActionSink>>,
    route: &RuntimeBotRoute,
    can_route: bool,
    segments: &[MessageSegment],
) -> Option<(String, Vec<FileSource>)> {
    let mut pending: VecDeque<(String, usize)> = segments
        .iter()
        .filter_map(forward_segment_id)
        .map(|id| (id, 0))
        .collect();
    if pending.is_empty() {
        return None;
    }

    let mut text = String::new();
    let mut images: Vec<FileSource> = Vec::new();
    let mut queried: Vec<String> = Vec::new();
    let mut fetches = 0;
    while let Some((id, depth)) = pending.pop_front() {
        if fetches >= MAX_ENRICH_FORWARD_FETCHES {
            break;
        }
        if queried.iter().any(|existing| existing == &id) {
            continue;
        }
        queried.push(id.clone());
        fetches += 1;
        let payload = json!({
            "action": "get_forward_msg",
            "params": { "id": id, "message_id": id }
        });
        let result = if can_route {
            tokio::time::timeout(REPLY_ENRICH_TIMEOUT, action_router.call(route, payload)).await
        } else {
            let sink = action_sink?;
            tokio::time::timeout(REPLY_ENRICH_TIMEOUT, sink.call_action(payload)).await
        };
        let Ok(Ok(value)) = result else {
            debug!(
                platform = %route.platform,
                forward_id = %id,
                "被引用的合并转发自动展开失败，已保留已收集内容"
            );
            continue;
        };
        walk_forward_payload(&value, depth, &mut pending, &mut text, &mut images);
    }

    (!text.trim().is_empty() || !images.is_empty()).then_some((text, images))
}

/// 从 forward / node / forward_msg 段里取转发 ID。
fn forward_segment_id(segment: &MessageSegment) -> Option<String> {
    let MessageSegment::Unknown { kind, data } = segment else {
        return None;
    };
    if !matches!(kind.as_str(), "forward" | "node" | "forward_msg") {
        return None;
    }
    forward_id_of(data)
}

fn forward_id_of(data: &Value) -> Option<String> {
    if let Some(id) = data
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "0")
    {
        return Some(id.to_owned());
    }
    for key in ["id", "message_id", "forward_id", "res_id"] {
        if let Some(id) = exact_id(data.get(key)) {
            let id = id.trim();
            if !id.is_empty() && id != "0" {
                return Some(id.to_owned());
            }
        }
    }
    None
}

/// 递归遍历 get_forward_msg 返回的聊天记录，抽取正文、图片与更深层的转发 ID。
fn walk_forward_payload(
    value: &Value,
    depth: usize,
    pending: &mut VecDeque<(String, usize)>,
    text: &mut String,
    images: &mut Vec<FileSource>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk_forward_payload(item, depth, pending, text, images);
            }
        }
        Value::Object(map) => {
            if let Some(content) = map
                .get("content")
                .or_else(|| map.get("message"))
                .or_else(|| map.get("messages"))
            {
                walk_forward_payload(content, depth, pending, text, images);
                return;
            }
            let Some(kind) = map.get("type").and_then(Value::as_str) else {
                // 协议端原始响应外层通常还包着 status/data。
                if let Some(data) = map.get("data") {
                    walk_forward_payload(data, depth, pending, text, images);
                }
                return;
            };
            let data = map.get("data").unwrap_or(&Value::Null);
            match kind {
                "text" => {
                    let text_value = data
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| data.get("text").and_then(Value::as_str).map(str::to_owned));
                    if let Some(text_value) = text_value {
                        push_forward_text(text, text_value.trim());
                    }
                }
                "image" => {
                    for key in ["url", "file"] {
                        let source =
                            data.get(key)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|source| {
                                    source.starts_with("http://") || source.starts_with("https://")
                                });
                        if let Some(source) = source {
                            let source = FileSource::from_wire(source.to_owned());
                            if !images.contains(&source) {
                                images.push(source);
                            }
                            break;
                        }
                    }
                }
                "forward" | "node" | "forward_msg" => {
                    if let Some(nested) = message_content_of(data) {
                        walk_forward_payload(nested, depth, pending, text, images);
                    } else if depth < MAX_ENRICH_FORWARD_DEPTH
                        && let Some(id) = forward_id_of(data)
                    {
                        pending.push_back((id, depth + 1));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn message_content_of(data: &Value) -> Option<&Value> {
    data.get("content")
        .or_else(|| data.get("message"))
        .or_else(|| data.get("messages"))
}

fn push_forward_text(text: &mut String, value: &str) {
    if value.is_empty() || text.chars().count() >= MAX_ENRICH_FORWARD_TEXT_CHARS {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(value);
    if text.chars().count() > MAX_ENRICH_FORWARD_TEXT_CHARS
        && let Some((cut, _)) = text.char_indices().nth(MAX_ENRICH_FORWARD_TEXT_CHARS)
    {
        text.truncate(cut);
    }
}

fn apply_to_domain_event(
    domain_event: &mut DomainEvent,
    resolved: &HashMap<String, EnrichedReplySnapshot>,
) -> bool {
    let DomainEventKind::Message(message) = &mut domain_event.kind else {
        return false;
    };
    let mut updated = false;
    for segment in &mut message.segments {
        if let MessageSegment::Reply {
            message_id,
            text,
            sender_id,
            images,
        } = segment
            && text.is_none()
            && sender_id.is_none()
            && images.is_empty()
            && let Some(snapshot) = resolved.get(message_id.trim())
        {
            *text = snapshot.text.clone();
            *sender_id = snapshot.sender_id.clone();
            *images = snapshot.images.clone();
            updated = true;
        }
    }
    updated
}

fn apply_to_unified_event(
    unified_event: &mut UnifiedEvent,
    resolved: &HashMap<String, EnrichedReplySnapshot>,
) {
    let UnifiedEvent::Message(message) = unified_event else {
        return;
    };
    for segment in &mut message.segments {
        if let UnifiedSegment::Reply {
            message_id,
            text,
            sender_id,
            images,
        } = segment
            && text.is_none()
            && sender_id.is_none()
            && images.is_empty()
            && let Some(snapshot) = resolved.get(message_id.trim())
        {
            *text = snapshot.text.clone();
            *sender_id = snapshot.sender_id.clone();
            *images = snapshot
                .images
                .iter()
                .map(|src| src.as_str().to_owned())
                .collect();
        }
    }
}

fn apply_to_runtime_event(
    runtime_event: &mut Value,
    domain_event: Option<&DomainEvent>,
    resolved: &HashMap<String, EnrichedReplySnapshot>,
) {
    match runtime_event.get_mut("message") {
        Some(Value::Array(items)) => {
            for item in items {
                if item.get("type").and_then(Value::as_str) != Some("reply") {
                    continue;
                }
                let Some(data) = item.get_mut("data").and_then(Value::as_object_mut) else {
                    continue;
                };
                let already_populated = data
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    || data.get("sender_id").is_some_and(|v| !v.is_null())
                    || data
                        .get("images")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| !arr.is_empty());
                if already_populated {
                    continue;
                }
                let Some(reply_id) = exact_id(data.get("id").or_else(|| data.get("message_id")))
                else {
                    continue;
                };
                if let Some(snapshot) = resolved.get(reply_id.trim()) {
                    if let Some(text) = &snapshot.text {
                        data.insert("text".to_owned(), json!(text));
                    }
                    if let Some(sender_id) = &snapshot.sender_id {
                        data.insert("sender_id".to_owned(), json!(sender_id));
                    }
                    if !snapshot.images.is_empty() {
                        let urls: Vec<&str> =
                            snapshot.images.iter().map(FileSource::as_str).collect();
                        data.insert("images".to_owned(), json!(urls));
                    }
                }
            }
        }
        Some(Value::String(_)) => {
            // OneBot 协议端使用 `message_format = "string"` 上报 CQ 码字符串时，
            // 将 `message` 升级为已含引用快照的结构化段数组，同时保留 `raw_message` 原样不变。
            let segments = if let Some(domain) = domain_event
                && let Some(message) = domain.message()
            {
                message.segments.clone()
            } else {
                let mut parsed = nuono_plugin::Event::new(runtime_event).message_segments();
                for segment in &mut parsed {
                    if let MessageSegment::Reply {
                        message_id,
                        text,
                        sender_id,
                        images,
                    } = segment
                        && text.is_none()
                        && sender_id.is_none()
                        && images.is_empty()
                        && let Some(snapshot) = resolved.get(message_id.trim())
                    {
                        *text = snapshot.text.clone();
                        *sender_id = snapshot.sender_id.clone();
                        *images = snapshot.images.clone();
                    }
                }
                parsed
            };
            if !segments.is_empty() {
                runtime_event["message"] = Value::Array(
                    segments
                        .iter()
                        .map(domain_segment_to_runtime_json)
                        .collect(),
                );
            }
        }
        _ => {}
    }
}

fn exact_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn domain_segment_to_runtime_json(segment: &MessageSegment) -> Value {
    match segment {
        MessageSegment::Text { text } => json!({ "type": "text", "data": { "text": text } }),
        MessageSegment::Image { source, id } => {
            let mut data = serde_json::Map::new();
            data.insert("file".to_owned(), json!(source.as_str()));
            if matches!(source, FileSource::Url(_)) {
                data.insert("url".to_owned(), json!(source.as_str()));
            }
            if let Some(id) = id {
                data.insert("file_id".to_owned(), json!(id));
            }
            json!({ "type": "image", "data": data })
        }
        MessageSegment::At { user_id } => json!({ "type": "at", "data": { "qq": user_id } }),
        MessageSegment::Reply {
            message_id,
            text,
            sender_id,
            images,
        } => {
            let mut data = serde_json::Map::new();
            data.insert("id".to_owned(), json!(message_id));
            if let Some(text) = text {
                data.insert("text".to_owned(), json!(text));
            }
            if let Some(sender_id) = sender_id {
                data.insert("sender_id".to_owned(), json!(sender_id));
            }
            if !images.is_empty() {
                let urls: Vec<&str> = images.iter().map(FileSource::as_str).collect();
                data.insert("images".to_owned(), json!(urls));
            }
            json!({ "type": "reply", "data": data })
        }
        MessageSegment::File { name, source } => {
            json!({ "type": "file", "data": { "name": name, "file": source.as_str() } })
        }
        MessageSegment::Record { source } => {
            json!({ "type": "record", "data": { "file": source.as_str() } })
        }
        MessageSegment::Video { source } => {
            json!({ "type": "video", "data": { "file": source.as_str() } })
        }
        MessageSegment::Node { messages } => json!({
            "type": "node",
            "data": {
                "content": messages
                    .iter()
                    .map(domain_segment_to_runtime_json)
                    .collect::<Vec<_>>()
            }
        }),
        MessageSegment::Unknown { kind, data } => json!({ "type": kind, "data": data }),
        _ => json!({ "type": "unknown", "data": {} }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::NuonoError;
    use chrono::Utc;
    use nuono_domain::{
        BotIdentity, ConversationRef, DomainMessage, IdentityKind, IdentityRef, IdentityScheme,
        Platform,
    };
    use std::sync::Mutex;

    struct StubSink {
        calls: Mutex<Vec<Value>>,
        delay: Duration,
        response: Mutex<crate::error::Result<Value>>,
    }

    #[async_trait::async_trait]
    impl RuntimeActionSink for StubSink {
        async fn send_action(&self, _: Value) -> crate::error::Result<()> {
            Ok(())
        }

        async fn call_action(&self, action: Value) -> crate::error::Result<Value> {
            self.calls.lock().unwrap().push(action);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            match &*self.response.lock().unwrap() {
                Ok(value) => Ok(value.clone()),
                Err(NuonoError::NotImplemented(msg)) => {
                    Err(NuonoError::NotImplemented(msg.clone()))
                }
                Err(other) => Err(NuonoError::Platform(other.to_string())),
            }
        }
    }

    fn onebot_domain_event(segments: Vec<MessageSegment>) -> DomainEvent {
        let bot = BotIdentity::new(
            "inst-1",
            IdentityRef::new(
                Platform::OneBot,
                IdentityKind::Bot,
                IdentityScheme::Native,
                "10000",
                None::<String>,
            )
            .unwrap(),
            None,
        )
        .unwrap();
        let actor = IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Native,
            "20000",
            None::<String>,
        )
        .unwrap();
        let group = ConversationRef::group(
            IdentityRef::new(
                Platform::OneBot,
                IdentityKind::Group,
                IdentityScheme::Native,
                "30000",
                None::<String>,
            )
            .unwrap(),
        )
        .unwrap();
        let message = DomainMessage::new("500", segments, actor.clone(), json!({})).unwrap();
        DomainEvent::new(
            "evt-1",
            Utc::now(),
            Utc::now(),
            bot,
            Some(actor),
            Some(group),
            DomainEventKind::Message(message),
            json!({}),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn enriches_onebot_reply_array_with_text_sender_and_images() {
        let router = RuntimeActionRouter::new();
        let route = RuntimeBotRoute::new("onebot", "inst-1", "10000");
        let sink = Arc::new(StubSink {
            calls: Mutex::default(),
            delay: Duration::ZERO,
            response: Mutex::new(Ok(json!({
                "message_id": 998877,
                "sender": { "user_id": 4242, "nickname": "小诺" },
                "message": [
                    { "type": "image", "data": { "url": "https://example.com/quoted.png" } },
                    { "type": "text", "data": { "text": "  被引用的原文  " } }
                ]
            }))),
        });
        router.register(route.clone(), sink.clone());

        let mut runtime_event = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 20000,
            "group_id": 30000,
            "message_id": 500,
            "raw_message": "看看这张图",
            "route": route,
            "message": [
                { "type": "reply", "data": { "id": "998877" } },
                { "type": "text", "data": { "text": "看看这张图" } }
            ]
        });
        let mut domain = Some(onebot_domain_event(vec![
            MessageSegment::reply("998877"),
            MessageSegment::text("看看这张图"),
        ]));

        enrich_inbound_message(&router, None, 10000, &mut runtime_event, &mut domain, None).await;

        assert_eq!(sink.calls.lock().unwrap().len(), 1);
        assert_eq!(
            sink.calls.lock().unwrap()[0],
            json!({ "action": "get_message", "params": { "message_id": "998877" } })
        );

        let reply_data = &runtime_event["message"][0]["data"];
        assert_eq!(reply_data["id"], "998877");
        assert_eq!(reply_data["text"], "被引用的原文");
        assert_eq!(reply_data["sender_id"], "4242");
        assert_eq!(
            reply_data["images"],
            json!(["https://example.com/quoted.png"])
        );

        let sdk_event = nuono_plugin::Event::with_domain(&runtime_event, domain.as_ref());
        let snapshot = sdk_event.reply_snapshot().expect("应读到补齐后的引用快照");
        assert_eq!(snapshot.message_id, "998877");
        assert_eq!(snapshot.text.as_deref(), Some("被引用的原文"));
        assert_eq!(snapshot.sender_id.as_deref(), Some("4242"));
        assert_eq!(
            snapshot.image_sources(),
            vec!["https://example.com/quoted.png"]
        );
    }

    #[tokio::test]
    async fn enriches_cq_string_inbound_and_cq_string_get_msg_response() {
        let router = RuntimeActionRouter::new();
        let route = RuntimeBotRoute::new("onebot", "inst-1", "10000");
        let sink = Arc::new(StubSink {
            calls: Mutex::default(),
            delay: Duration::ZERO,
            response: Mutex::new(Ok(json!({
                "message_id": 77,
                "sender": { "user_id": 888 },
                "message": "[CQ:image,file=a.png,url=https://example.com/cq.png]原消息&amp;说明"
            }))),
        });
        router.register(route.clone(), sink.clone());

        let mut runtime_event = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 20000,
            "group_id": 30000,
            "message_id": 501,
            "message": "[CQ:reply,id=77]看下这个",
            "raw_message": "[CQ:reply,id=77]看下这个",
            "route": route
        });
        let mut domain = Some(onebot_domain_event(vec![
            MessageSegment::reply("77"),
            MessageSegment::text("看下这个"),
        ]));

        enrich_inbound_message(&router, None, 10000, &mut runtime_event, &mut domain, None).await;

        assert!(runtime_event["message"].is_array());
        assert_eq!(runtime_event["raw_message"], "[CQ:reply,id=77]看下这个");
        assert_eq!(runtime_event["message"][0]["data"]["text"], "原消息&说明");
        assert_eq!(
            runtime_event["message"][0]["data"]["images"],
            json!(["https://example.com/cq.png"])
        );
        assert_eq!(runtime_event["message"][0]["data"]["sender_id"], "888");
    }

    #[tokio::test]
    async fn skips_lookup_when_reply_already_contains_snapshot() {
        let router = RuntimeActionRouter::new();
        let route = RuntimeBotRoute::new("qq_official", "qq-1", "102030");
        let sink = Arc::new(StubSink {
            calls: Mutex::default(),
            delay: Duration::ZERO,
            response: Mutex::new(Ok(json!({}))),
        });
        router.register(route.clone(), sink.clone());

        let mut runtime_event = json!({
            "post_type": "message",
            "route": route,
            "message": [
                { "type": "reply", "data": { "id": "qq-msg-1", "text": "官Q原包快照" } }
            ]
        });
        let mut domain = Some(onebot_domain_event(vec![MessageSegment::Reply {
            message_id: "qq-msg-1".to_owned(),
            text: Some("官Q原包快照".to_owned()),
            sender_id: None,
            images: Vec::new(),
        }]));

        enrich_inbound_message(&router, None, 0, &mut runtime_event, &mut domain, None).await;
        assert!(sink.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fails_open_when_lookup_returns_error_or_unsupported() {
        let router = RuntimeActionRouter::new();
        let route = RuntimeBotRoute::new("onebot", "inst-1", "10000");
        let sink = Arc::new(StubSink {
            calls: Mutex::default(),
            delay: Duration::ZERO,
            response: Mutex::new(Err(NuonoError::Platform("get_msg failed".into()))),
        });
        router.register(route.clone(), sink.clone());

        let mut runtime_event = json!({
            "post_type": "message",
            "route": route,
            "message": [{ "type": "reply", "data": { "id": "404" } }]
        });
        let mut domain = Some(onebot_domain_event(vec![MessageSegment::reply("404")]));

        enrich_inbound_message(&router, None, 10000, &mut runtime_event, &mut domain, None).await;

        assert_eq!(sink.calls.lock().unwrap().len(), 1);
        assert_eq!(
            domain.as_ref().unwrap().message().unwrap().segments[0],
            MessageSegment::reply("404")
        );
    }

    #[tokio::test]
    async fn enriches_reply_to_merged_forward_with_all_images() {
        use std::collections::VecDeque;

        struct ScriptedSink {
            calls: Mutex<Vec<Value>>,
            responses: Mutex<VecDeque<crate::error::Result<Value>>>,
        }

        #[async_trait::async_trait]
        impl RuntimeActionSink for ScriptedSink {
            async fn send_action(&self, _: Value) -> crate::error::Result<()> {
                Ok(())
            }

            async fn call_action(&self, action: Value) -> crate::error::Result<Value> {
                self.calls.lock().unwrap().push(action);
                self.responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Ok(json!({})))
            }
        }

        let router = RuntimeActionRouter::new();
        let route = RuntimeBotRoute::new("onebot", "inst-1", "10000");
        let sink = Arc::new(ScriptedSink {
            calls: Mutex::default(),
            responses: Mutex::new(VecDeque::from(vec![
                Ok(json!({
                    "message_id": "forward-card-1",
                    "sender": { "user_id": 4242 },
                    "message": [{ "type": "forward", "data": { "id": "fwd-9" } }]
                })),
                Ok(json!({
                    "status": "ok",
                    "data": { "messages": [
                        { "sender": { "nickname": "a" }, "message": [
                            { "type": "image", "data": { "url": "https://example.com/panel-1.png" } }
                        ] },
                        { "message": [
                            { "type": "image", "data": { "url": "https://example.com/panel-2.png" } },
                            { "type": "text", "data": { "text": "面板图" } }
                        ] }
                    ] }
                })),
            ])),
        });
        router.register(route.clone(), sink.clone());

        let mut runtime_event = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 20000,
            "group_id": 30000,
            "message_id": 600,
            "raw_message": "上传今汐面板图",
            "route": route,
            "message": [
                { "type": "reply", "data": { "id": "forward-card-1" } },
                { "type": "text", "data": { "text": "上传今汐面板图" } }
            ]
        });
        let mut domain = Some(onebot_domain_event(vec![
            MessageSegment::reply("forward-card-1"),
            MessageSegment::text("上传今汐面板图"),
        ]));

        enrich_inbound_message(&router, None, 10000, &mut runtime_event, &mut domain, None).await;

        let calls = sink.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["action"], "get_forward_msg");
        assert_eq!(calls[1]["params"]["id"], "fwd-9");

        let reply_data = &runtime_event["message"][0]["data"];
        assert_eq!(
            reply_data["images"],
            json!([
                "https://example.com/panel-1.png",
                "https://example.com/panel-2.png"
            ])
        );
        assert_eq!(reply_data["text"], "面板图");

        let sdk_event = nuono_plugin::Event::with_domain(&runtime_event, domain.as_ref());
        let snapshot = sdk_event
            .reply_snapshot()
            .expect("合并转发引用应读到完整快照");
        assert_eq!(
            snapshot.image_sources(),
            vec![
                "https://example.com/panel-1.png",
                "https://example.com/panel-2.png"
            ]
        );
    }
}
