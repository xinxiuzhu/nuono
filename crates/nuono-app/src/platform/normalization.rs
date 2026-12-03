//! 将适配器入站事件 `UnifiedEvent` 组装为领域层 `DomainEvent` 的公共归一化辅助函数。
//!
//! 各平台特有的身份规则与原始 JSON 字段提取路径由对应平台适配器 crate 提供。
use crate::platform::{UnifiedEvent, UnifiedMessage, UnifiedNotice, UnifiedSegment};
use chrono::TimeZone;
pub use chrono::{DateTime, Utc};
pub use nuono_domain::{
    BotIdentity, ConversationRef, DeliveryTarget, DomainEvent, DomainEventKind, DomainMessage,
    DomainModelError, FileSource, IdentityKind, IdentityRef, IdentityScheme, MessageSegment,
    NoticeKind, Platform,
};
use serde_json::{Value, json};

/// 协议适配器提供的原始 JSON 字段提取路径（按回退优先级排列）。
#[derive(Debug, Clone, Copy)]
pub struct EventMetadataPaths {
    pub message_id: &'static [&'static [&'static str]],
    pub event_id: &'static [&'static [&'static str]],
    pub occurred_at: &'static [&'static [&'static str]],
}

/// 通知事件归一化后对应的强类型身份与会话上下文。
#[derive(Debug, Clone, Default)]
pub struct NoticeContext {
    pub actor: Option<IdentityRef>,
    pub target: Option<IdentityRef>,
    pub conversation: Option<ConversationRef>,
}

pub fn normalize_with<FM, FN>(
    bot: &BotIdentity,
    event: &UnifiedEvent,
    received_at: DateTime<Utc>,
    paths: EventMetadataPaths,
    message_context: FM,
    notice_context: FN,
) -> Result<DomainEvent, DomainModelError>
where
    FM: FnOnce(&UnifiedMessage) -> Result<(IdentityRef, ConversationRef), DomainModelError>,
    FN: FnOnce(&UnifiedNotice) -> Result<NoticeContext, DomainModelError>,
{
    let raw = event.raw().cloned().unwrap_or(Value::Null);
    let message_id = match event {
        UnifiedEvent::Message(message) => Some(message_id(message, paths.message_id)?),
        _ => None,
    };
    let event_id = first_id(&raw, paths.event_id)
        .or_else(|| message_id.clone())
        .or_else(|| synthesize_non_message_event_id(bot, event))
        .ok_or(missing("event_id"))?;
    let occurred_at = occurred_at(event, &raw, received_at, paths.occurred_at);

    let (actor, target, conversation, kind) = match event {
        UnifiedEvent::Message(message) => {
            let (actor, conversation) = message_context(message)?;
            let message = DomainMessage::new(
                message_id.expect("message events have a validated message id"),
                message.segments.iter().map(normalize_segment).collect(),
                actor.clone(),
                message.raw.clone(),
            )?;
            (
                Some(actor),
                None,
                Some(conversation),
                DomainEventKind::Message(message),
            )
        }
        UnifiedEvent::Notice(notice) => {
            let ctx = notice_context(notice)?;
            (
                ctx.actor,
                ctx.target,
                ctx.conversation,
                DomainEventKind::Notice(notice.kind.clone()),
            )
        }
        UnifiedEvent::Request(request) => (
            None,
            None,
            None,
            DomainEventKind::Request {
                request_type: request.request_type.clone(),
                sub_type: optional_text(&request.sub_type),
            },
        ),
        UnifiedEvent::Meta(meta) => (
            None,
            None,
            None,
            DomainEventKind::Meta {
                event_type: meta.meta_event_type.clone(),
                sub_type: optional_text(&meta.sub_type),
            },
        ),
    };

    let domain_event = DomainEvent::new(
        event_id,
        occurred_at,
        received_at,
        bot.clone(),
        actor,
        conversation,
        kind,
        raw,
    )?;
    match target {
        Some(target) => domain_event.with_target(target),
        None => Ok(domain_event),
    }
}

/// 许多平台的通知、请求或元事件（例如 OneBot 的群成员变动、戳一戳）本身不携带独立 event_id；
/// 这里生成带平台与类型前缀的唯一标识，避免归一化在入口处直接失败。
fn synthesize_non_message_event_id(bot: &BotIdentity, event: &UnifiedEvent) -> Option<String> {
    let platform = bot.platform().as_str();
    match event {
        UnifiedEvent::Message(_) => None,
        UnifiedEvent::Notice(notice) => Some(format!(
            "notice:{}:{}:{}",
            platform,
            notice.kind.as_str(),
            uuid::Uuid::new_v4()
        )),
        UnifiedEvent::Request(request) => Some(format!(
            "request:{}:{}:{}",
            platform,
            if request.request_type.is_empty() {
                "unknown"
            } else {
                request.request_type.as_str()
            },
            uuid::Uuid::new_v4()
        )),
        UnifiedEvent::Meta(meta) => Some(format!(
            "meta:{}:{}:{}",
            platform,
            if meta.meta_event_type.is_empty() {
                "unknown"
            } else {
                meta.meta_event_type.as_str()
            },
            uuid::Uuid::new_v4()
        )),
    }
}

pub fn identity(
    platform: Platform,
    kind: IdentityKind,
    scheme: IdentityScheme,
    value: String,
    namespace: Option<String>,
) -> Result<IdentityRef, DomainModelError> {
    IdentityRef::new(platform, kind, scheme, value, namespace)
}

pub fn missing(field: &'static str) -> DomainModelError {
    DomainModelError::InvalidValue {
        field,
        expected: "a non-empty native identifier",
    }
}

fn message_id(message: &UnifiedMessage, paths: &[&[&str]]) -> Result<String, DomainModelError> {
    first_id(&message.raw, paths)
        .or_else(|| non_sentinel(&message.message_id))
        .ok_or(missing("message_id"))
}

fn occurred_at(
    event: &UnifiedEvent,
    raw: &Value,
    received_at: DateTime<Utc>,
    paths: &[&[&str]],
) -> DateTime<Utc> {
    paths
        .iter()
        .filter_map(|path| value_at(raw, path))
        .find_map(parse_timestamp)
        .or_else(|| match event {
            UnifiedEvent::Message(message) => timestamp_from_integer(message.time),
            UnifiedEvent::Notice(notice) => timestamp_from_integer(notice.time),
            _ => None,
        })
        .filter(|occurred_at| *occurred_at <= received_at)
        .unwrap_or(received_at)
}

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::Number(number) => number.as_i64().and_then(timestamp_from_integer),
        Value::String(value) => value
            .parse::<i64>()
            .ok()
            .and_then(timestamp_from_integer)
            .or_else(|| {
                DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|time| time.with_timezone(&Utc))
            }),
        _ => None,
    }
}

fn timestamp_from_integer(value: i64) -> Option<DateTime<Utc>> {
    if value <= 0 {
        return None;
    }
    let (seconds, nanos) = if value >= 100_000_000_000 {
        (
            value.div_euclid(1_000),
            value.rem_euclid(1_000) as u32 * 1_000_000,
        )
    } else {
        (value, 0)
    };
    Utc.timestamp_opt(seconds, nanos).single()
}

fn normalize_segment(segment: &UnifiedSegment) -> MessageSegment {
    match segment {
        UnifiedSegment::Text { text } => MessageSegment::Text { text: text.clone() },
        UnifiedSegment::Image { url } => MessageSegment::Image {
            source: FileSource::from_wire(url.clone()),
            id: None,
        },
        UnifiedSegment::At { user_id } => MessageSegment::At {
            user_id: user_id.to_string(),
        },
        UnifiedSegment::AtUser { user_id } => MessageSegment::At {
            user_id: user_id.clone(),
        },
        UnifiedSegment::AtAll => MessageSegment::Unknown {
            kind: "at_all".to_string(),
            data: Value::Null,
        },
        UnifiedSegment::Face { id } => MessageSegment::Unknown {
            kind: "face".to_string(),
            data: json!({ "id": id }),
        },
        UnifiedSegment::Reply {
            message_id,
            text,
            sender_id,
            images,
        } => MessageSegment::Reply {
            message_id: message_id.clone(),
            text: text.clone(),
            sender_id: sender_id.clone(),
            images: images
                .iter()
                .map(|url| FileSource::from_wire(url.clone()))
                .collect(),
        },
        UnifiedSegment::File { url, name } => MessageSegment::File {
            name: name.clone(),
            source: FileSource::from_wire(url.clone()),
        },
        UnifiedSegment::Voice { url } => MessageSegment::Record {
            source: FileSource::from_wire(url.clone()),
        },
        UnifiedSegment::Video { url } => MessageSegment::Video {
            source: FileSource::from_wire(url.clone()),
        },
        UnifiedSegment::Custom { type_name, data } => MessageSegment::Unknown {
            kind: type_name.clone(),
            data: data.clone(),
        },
    }
}

fn optional_text(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

pub fn nonzero_i64(value: i64) -> Option<i64> {
    (value != 0).then_some(value)
}

pub fn non_sentinel(value: &str) -> Option<String> {
    (!value.is_empty() && value != "0").then(|| value.to_owned())
}

pub fn first_id(raw: &Value, paths: &[&[&str]]) -> Option<String> {
    paths
        .iter()
        .filter_map(|path| value_at(raw, path))
        .find_map(id_to_string)
}

pub fn first_string(raw: &Value, paths: &[&[&str]]) -> Option<String> {
    paths
        .iter()
        .filter_map(|path| value_at(raw, path))
        .find_map(|value| value.as_str().and_then(non_sentinel))
}

pub fn first_i64(raw: &Value, paths: &[&[&str]]) -> Option<i64> {
    paths
        .iter()
        .filter_map(|path| value_at(raw, path))
        .find_map(|value| match value {
            Value::Number(number) => number.as_i64().and_then(nonzero_i64),
            Value::String(value) => value.parse::<i64>().ok().and_then(nonzero_i64),
            _ => None,
        })
}

fn id_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => non_sentinel(value),
        Value::Number(value) => {
            let value = value.to_string();
            (value != "0").then_some(value)
        }
        _ => None,
    }
}

fn value_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, key| value.get(*key))
}
