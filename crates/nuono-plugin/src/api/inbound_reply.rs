//! 跨平台入站引用消息快照与统一消息段读取辅助。
//!
//! 宿主会在分发前为缺少快照的平台（如 OneBot v11）自动补齐被引用消息的正文、发送者与图片；
//! 插件只需通过 [`Event::reply_snapshot`] 或 [`Event::message_segments`] 读取，无需编写平台分支。

use nuono_domain::{FileSource, MessageSegment};
use serde::{Deserialize, Serialize};

use crate::Event;

use super::message_lookup::{parse_cq_string_segments, parse_message_value};

/// 入站引用（回复）消息的跨平台快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplySnapshot {
    /// 被引用消息的原生字符串 ID。
    pub message_id: String,
    /// 被引用消息的纯文本正文（纯图片消息或无法获取时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 被引用消息的发送者原生字符串 ID（若可得）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// 被引用消息携带的图片附件来源（与当前消息顶层图片段严格隔离）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<FileSource>,
}

impl ReplySnapshot {
    /// 判断快照是否已包含任一补齐字段（正文、发送者或图片）。
    #[must_use]
    pub fn is_populated(&self) -> bool {
        self.text.is_some() || self.sender_id.is_some() || !self.images.is_empty()
    }

    /// 判断快照是否包含可读正文或图片附件。
    #[must_use]
    pub fn has_content(&self) -> bool {
        self.text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
            || !self.images.is_empty()
    }

    /// 返回被引用消息图片附件的字符串来源列表（URL / 文件标识等）。
    #[must_use]
    pub fn image_sources(&self) -> Vec<&str> {
        self.images
            .iter()
            .map(FileSource::as_str)
            .filter(|source| !source.trim().is_empty())
            .collect()
    }
}

impl Event<'_> {
    /// 返回跨平台规范化后的入站消息段列表。
    ///
    /// 优先读取宿主注入的强类型 `DomainEvent` 消息段；若事件未携带领域元数据，
    /// 则自动从运行时 `message` 字段（兼容数组段与 OneBot CQ 码字符串）解析。
    #[must_use]
    pub fn message_segments(&self) -> Vec<MessageSegment> {
        if let Some(domain) = self.domain_event()
            && let Some(message) = domain.message()
        {
            return message.segments.clone();
        }
        if let Some(message) = self.message() {
            let parsed = parse_message_value(message);
            if !parsed.is_empty() {
                return parsed;
            }
        }
        let raw_text = self.text();
        if raw_text.contains("[CQ:") {
            parse_cq_string_segments(raw_text)
        } else if !raw_text.is_empty() {
            vec![MessageSegment::Text {
                text: raw_text.to_owned(),
            }]
        } else {
            Vec::new()
        }
    }

    /// 读取本条消息引用的目标消息快照（包含 `message_id`、`text`、`sender_id`、`images`）。
    ///
    /// 宿主在事件分发前已统一补齐 OneBot v11 等原包不含快照的平台，因此全平台可直接读取。
    #[must_use]
    pub fn reply_snapshot(&self) -> Option<ReplySnapshot> {
        self.message_segments()
            .into_iter()
            .find_map(|segment| match segment {
                MessageSegment::Reply {
                    message_id,
                    text,
                    sender_id,
                    images,
                } => Some(ReplySnapshot {
                    message_id,
                    text,
                    sender_id,
                    images,
                }),
                _ => None,
            })
    }

    /// 读取本条消息引用的原消息原生字符串 ID（若未引用或 ID 为空则返回 `None`）。
    #[must_use]
    pub fn reply_id(&self) -> Option<String> {
        self.reply_snapshot().and_then(|snapshot| {
            let trimmed = snapshot.message_id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_enriched_reply_snapshot_from_runtime_json_array() {
        let raw = json!({
            "post_type": "message",
            "message_type": "group",
            "raw_message": "看看这张图",
            "message": [
                {
                    "type": "reply",
                    "data": {
                        "id": "998877",
                        "text": "原消息说明",
                        "sender_id": "10086",
                        "images": ["https://example.com/quoted.png"]
                    }
                },
                {"type": "text", "data": {"text": "看看这张图"}}
            ]
        });
        let event = Event::new(&raw);
        let snapshot = event.reply_snapshot().expect("应读到引用快照");
        assert_eq!(snapshot.message_id, "998877");
        assert_eq!(snapshot.text.as_deref(), Some("原消息说明"));
        assert_eq!(snapshot.sender_id.as_deref(), Some("10086"));
        assert_eq!(
            snapshot.image_sources(),
            vec!["https://example.com/quoted.png"]
        );
        assert!(snapshot.is_populated());
        assert!(snapshot.has_content());
        assert_eq!(event.reply_id().as_deref(), Some("998877"));
    }

    #[test]
    fn reads_reply_and_image_segments_from_cq_code_string_message() {
        let raw = json!({
            "post_type": "message",
            "message_type": "group",
            "message": "[CQ:reply,id=42][CQ:image,url=https://example.com/a.png] 你好",
            "raw_message": "[CQ:reply,id=42][CQ:image,url=https://example.com/a.png] 你好"
        });
        let event = Event::new(&raw);
        assert_eq!(event.reply_id().as_deref(), Some("42"));
        let segments = event.message_segments();
        assert_eq!(segments.len(), 3);
        assert!(matches!(
            &segments[1],
            MessageSegment::Image { source: FileSource::Url(url), .. } if url == "https://example.com/a.png"
        ));
    }
}
