//! Bot 可发送消息与目标参数类型。

use serde_json::{Value, json};

/// 原生消息封装：直接基于统一的领域消息段（[`crate::domain::MessageSegment`]），不提供绕过类型检查的平台原始 JSON 通道。
#[derive(Debug, Clone)]
pub struct NativeMessage(Vec<crate::domain::MessageSegment>);
impl NativeMessage {
    pub fn into_segments(self) -> Vec<crate::domain::MessageSegment> {
        self.0
    }
}
impl From<String> for NativeMessage {
    fn from(text: String) -> Self {
        Self(vec![crate::domain::MessageSegment::text(text)])
    }
}
impl From<&str> for NativeMessage {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}
impl From<crate::domain::MessageSegment> for NativeMessage {
    fn from(segment: crate::domain::MessageSegment) -> Self {
        Self(vec![segment])
    }
}
impl From<Vec<crate::domain::MessageSegment>> for NativeMessage {
    fn from(segments: Vec<crate::domain::MessageSegment>) -> Self {
        Self(segments)
    }
}

/// 可发送的消息类型
#[derive(Debug)]
#[non_exhaustive]
pub enum SendableMessage {
    /// 消息段
    Segment(crate::api::MessageSegment),
    /// 消息段数组
    Segments(Vec<crate::api::MessageSegment>),
    /// JSON 字符串
    Json(String),
    /// 文本
    Text(String),
}

impl SendableMessage {
    /// 该消息是否可能包含需要宿主统一处理的富消息段。
    ///
    /// `Json` 无法在不解码的前提下判断，只有它会触发完整解析；文本、单段和普通
    /// 段数组都能直接按变体判断，避免媒体消息为大字段付出额外的 JSON 编码成本。
    pub fn may_contain_rich_segments(&self) -> bool {
        match self {
            SendableMessage::Segment(seg) => seg.is_rich(),
            SendableMessage::Segments(segs) => segs.iter().any(crate::api::MessageSegment::is_rich),
            SendableMessage::Json(_) => true,
            SendableMessage::Text(_) => false,
        }
    }

    /// 消费自身转换为 OneBot 消息段 JSON。
    ///
    /// 线上形状与 [`Self::to_json`] 一致，但媒体字段按所有权移动；发送路径应优先
    /// 使用本方法，避免大段 Base64 在 `Value` 之间被反复深拷贝。
    pub fn into_json(self) -> Value {
        match self {
            SendableMessage::Segment(seg) => Value::Array(vec![seg.into_json()]),
            SendableMessage::Segments(segs) => Value::Array(
                segs.into_iter()
                    .map(crate::api::MessageSegment::into_json)
                    .collect(),
            ),
            SendableMessage::Json(s) => {
                if let Ok(v) = serde_json::from_str::<Value>(&s) {
                    match v {
                        Value::Object(ref object) if object.contains_key("type") => {
                            Value::Array(vec![v])
                        }
                        Value::String(text) => {
                            Value::Array(vec![json!({"type":"text","data":{"text":text}})])
                        }
                        other => other,
                    }
                } else {
                    Value::Array(vec![json!({"type": "text", "data": {"text": s}})])
                }
            }
            SendableMessage::Text(s) => {
                Value::Array(vec![json!({"type": "text", "data": {"text": s}})])
            }
        }
    }

    /// 转成 OneBot 消息段 JSON（数组形态）。
    pub fn to_json(&self) -> Value {
        match self {
            SendableMessage::Segment(seg) => json!([seg.to_json()]),
            SendableMessage::Segments(segs) => {
                json!(segs.iter().map(|s| s.to_json()).collect::<Vec<_>>())
            }
            SendableMessage::Json(s) => {
                if let Ok(v) = serde_json::from_str::<Value>(s) {
                    match v {
                        Value::Object(ref object) if object.contains_key("type") => json!([v]),
                        Value::String(text) => json!([{"type":"text","data":{"text":text}}]),
                        other => other,
                    }
                } else {
                    json!([{"type": "text", "data": {"text": s}}])
                }
            }
            SendableMessage::Text(s) => {
                json!([{"type": "text", "data": {"text": s}}])
            }
        }
    }
}

impl From<String> for SendableMessage {
    fn from(s: String) -> Self {
        SendableMessage::Text(s)
    }
}

impl From<&str> for SendableMessage {
    fn from(s: &str) -> Self {
        SendableMessage::Text(s.to_string())
    }
}

impl From<crate::api::MessageSegment> for SendableMessage {
    fn from(seg: crate::api::MessageSegment) -> Self {
        SendableMessage::Segment(seg)
    }
}

impl From<crate::api::MessageBuilder> for SendableMessage {
    fn from(builder: crate::api::MessageBuilder) -> Self {
        SendableMessage::Segments(builder.build())
    }
}

impl From<Vec<crate::api::MessageSegment>> for SendableMessage {
    fn from(segs: Vec<crate::api::MessageSegment>) -> Self {
        SendableMessage::Segments(segs)
    }
}

/// 消息目标
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MessageTarget {
    /// 私聊
    User(i64),
    /// 群聊
    Group(i64),
    /// 频道
    Channel(i64, i64), // (guild_id, channel_id)
}

/// 带完整上下文的目标发送参数
#[derive(Debug)]
pub struct TargetSendParams<'a> {
    pub msg: SendableMessage,
    pub target_type: &'a str,
    pub target_id: &'a str,
    pub bot_id: &'a str,
    pub bot_self_id: &'a str,
    pub msg_id: Option<&'a str>,
    pub at_sender: bool,
    pub sender_id: Option<&'a str>,
}

impl MessageTarget {
    /// 创建私聊目标
    pub fn user(user_id: i64) -> Self {
        MessageTarget::User(user_id)
    }

    /// 创建群聊目标
    pub fn group(group_id: i64) -> Self {
        MessageTarget::Group(group_id)
    }

    /// 创建频道目标
    pub fn channel(guild_id: i64, channel_id: i64) -> Self {
        MessageTarget::Channel(guild_id, channel_id)
    }
}
