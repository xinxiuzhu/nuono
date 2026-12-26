//! 入站消息的多模态内容提取与带版本演进的会话历史记录封装。
//!
//! 只有存储角色为内部 `user_context` 的记录才会被解码为结构化历史信封；
//! 普通 `user` 角色的消息哪怕文本恰好是合法 JSON，也绝不会被误解析为元数据。

use nuono_domain::{
    FileSource, IdentityKind, IdentityRef, IdentityScheme, MessageSegment, Platform,
};
use serde::{Deserialize, Serialize};

use crate::ai::ChatMessage;

use super::{AgentContext, AgentReplySnapshot};

pub const USER_CONTEXT_ROLE: &str = "user_context";
const HISTORY_VERSION: u8 = 1;
const MAX_IMAGES: usize = 4;
const MAX_IMAGE_URL_BYTES: usize = 8192;
/// 单张内联 `data:image/...;base64,...` 图片上限（与宿主 4 MiB 原图编码预算匹配）。
const MAX_INLINE_IMAGE_DATA_URI_BYTES: usize = 6 * 1024 * 1024;

pub(super) struct MessageInput {
    pub(super) content: String,
    pub(super) images: Vec<String>,
    pub(super) reply_to_message_id: Option<String>,
    pub(super) reply_to_snapshot: Option<AgentReplySnapshot>,
}

impl MessageInput {
    pub(super) fn from_segments(segments: &[MessageSegment]) -> Self {
        let mut content = String::new();
        let mut images = Vec::new();
        let mut reply_to_message_id = None;
        let mut reply_to_snapshot = None;
        let mut unavailable = false;
        let mut over_limit = false;
        for segment in segments {
            match segment {
                MessageSegment::Text { text } => content.push_str(text),
                MessageSegment::Image {
                    source: FileSource::Url(url),
                    ..
                } if usable_image_url(url) => {
                    if images.contains(url) {
                        continue;
                    }
                    if images.len() < MAX_IMAGES {
                        images.push(url.clone());
                    } else {
                        over_limit = true;
                    }
                }
                MessageSegment::Image { .. } => unavailable = true,
                MessageSegment::Reply {
                    message_id,
                    text,
                    sender_id,
                    images: reply_images,
                } if reply_to_message_id.is_none() => {
                    reply_to_message_id = Some(message_id.clone());
                    let snapshot_text = text
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let snapshot_sender = sender_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let mut snapshot_images = Vec::new();
                    for source in reply_images {
                        if let FileSource::Url(url) = source
                            && usable_image_url(url)
                            && !snapshot_images.contains(url)
                        {
                            snapshot_images.push(url.clone());
                            if snapshot_images.len() == MAX_IMAGES {
                                break;
                            }
                        }
                    }
                    if snapshot_text.is_some()
                        || snapshot_sender.is_some()
                        || !snapshot_images.is_empty()
                    {
                        reply_to_snapshot = Some(AgentReplySnapshot {
                            text: snapshot_text,
                            sender_id: snapshot_sender,
                            images: snapshot_images,
                        });
                    }
                }
                // 忽略原始协议负载、合并转发节点或未知消息段，避免未受控的数据混入模型输入。
                _ => {}
            }
        }
        if unavailable {
            append_notice(
                &mut content,
                "[部分图片无法读取：仅支持有效的 HTTP(S) 图片链接]",
            );
        }
        if over_limit {
            append_notice(&mut content, "[超过 4 张限制的图片未读取]");
        }
        if content.trim().is_empty() {
            if !images.is_empty() {
                content = "[图片]".into();
            } else if reply_to_message_id.is_some() {
                content = "[引用消息]".into();
            }
        }
        Self {
            content,
            images,
            reply_to_message_id,
            reply_to_snapshot,
        }
    }
}

fn append_notice(content: &mut String, notice: &str) {
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(notice);
}

fn usable_image_url(url: &str) -> bool {
    url.len() <= MAX_IMAGE_URL_BYTES
        && (url
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
            || url
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://")))
        && !url.chars().any(char::is_whitespace)
        && !url.chars().any(char::is_control)
        && url.split_once("://").is_some_and(|(_, rest)| {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            !authority.contains('@') && !rest.contains('\\')
        })
        && url::Url::parse(url)
            .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.has_host())
}

/// 校验宿主构造的内联图片 Data URI（仅允许 PNG/JPEG/WebP/GIF，且限制体积，不落入数据库历史表）。
fn usable_inline_image_data_uri(source: &str) -> bool {
    if source.is_empty()
        || source.len() > MAX_INLINE_IMAGE_DATA_URI_BYTES
        || source.chars().any(char::is_whitespace)
        || source.chars().any(char::is_control)
    {
        return false;
    }
    let Some((header, payload)) = source.split_once(',') else {
        return false;
    };
    if payload.is_empty() {
        return false;
    }
    header.eq_ignore_ascii_case("data:image/png;base64")
        || header.eq_ignore_ascii_case("data:image/jpeg;base64")
        || header.eq_ignore_ascii_case("data:image/webp;base64")
        || header.eq_ignore_ascii_case("data:image/gif;base64")
}

/// 序列化后存放在会话历史 `content` 列中的用户消息记录。
///
/// 保留完整的发言人平台身份与命名空间；外层通过数据库的 `role = "user_context"` 区分信封，`version` 字段用于后续格式演进。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMessage {
    version: u8,
    pub speaker: IdentityRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_role: Option<String>,
    pub message_id: Option<String>,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default)]
    pub shared: bool,
}

impl HistoryMessage {
    pub fn from_context(ctx: &AgentContext, content: &str) -> Self {
        Self {
            version: HISTORY_VERSION,
            speaker: speaker(ctx),
            speaker_name: ctx.speaker_name.clone(),
            speaker_role: ctx.speaker_role.clone(),
            message_id: ctx.message_id.clone(),
            content: content.to_string(),
            images: bounded_images(&ctx.images),
            reply_to_message_id: ctx.reply_to_message_id.clone(),
            shared: ctx.is_shared_conversation(),
        }
    }

    /// 解码结构化历史消息；若为旧版纯文本记录、角色不匹配或版本号不支持则返回 `None`。
    pub fn decode(role: &str, raw: &str) -> Option<Self> {
        if role != USER_CONTEXT_ROLE {
            return None;
        }
        let mut message: Self = serde_json::from_str(raw).ok()?;
        if message.version != HISTORY_VERSION || *message.speaker.kind() != IdentityKind::User {
            return None;
        }
        message.images = bounded_images(&message.images);
        Some(message)
    }

    pub fn chat_message(&self) -> ChatMessage {
        let content = if self.shared || self.reply_to_message_id.is_some() {
            format!(
                "[消息信息: {} | {}]\n{}",
                self.speaker_badge(),
                self.metadata(),
                self.content
            )
        } else {
            self.content.clone()
        };
        ChatMessage::user(content).with_images(self.images.clone())
    }

    /// 生成供上下文展示的被引用消息摘要文本（调用方可在需要时单独附加 `images`）。
    pub fn reply_excerpt(&self) -> String {
        let content: String = self.content.chars().take(4096).collect();
        format!(
            "[引用消息信息: {} | {}]\n{content}",
            self.speaker_badge(),
            self.metadata()
        )
    }

    /// 生成便于大模型一眼分辨成员身份的可读发言人前缀（包含群名片/昵称、群身份与原生 ID）。
    fn speaker_badge(&self) -> String {
        let uid = self.speaker.value().as_str();
        match (
            self.speaker_name.as_deref().filter(|s| !s.is_empty()),
            self.speaker_role.as_deref().filter(|s| !s.is_empty()),
        ) {
            (Some(name), Some(role)) => format!("发言人={name}({role}, ID:{uid})"),
            (Some(name), None) => format!("发言人={name}(ID:{uid})"),
            (None, Some(role)) => format!("发言人={role}(ID:{uid})"),
            (None, None) => format!("发言人=ID:{uid}"),
        }
    }

    fn metadata(&self) -> String {
        let mut obj = serde_json::Map::new();
        if let Some(name) = self.speaker_name.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("speaker_name".into(), serde_json::json!(name));
        }
        if let Some(role) = self.speaker_role.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("speaker_role".into(), serde_json::json!(role));
        }
        obj.insert("speaker".into(), serde_json::json!(&self.speaker));
        obj.insert("message_id".into(), serde_json::json!(&self.message_id));
        obj.insert(
            "reply_to_message_id".into(),
            serde_json::json!(&self.reply_to_message_id),
        );
        serde_json::Value::Object(obj).to_string()
    }
}

impl AgentContext {
    pub fn user_message(&self, clean_text: &str) -> ChatMessage {
        let mut record = HistoryMessage::from_context(self, clean_text);
        record.images = bounded_runtime_images(&self.images);
        record.chat_message()
    }

    /// 在群聊等多人共享会话中附带回复目标元数据，防止多个并发任务乱序完成时丢失回复归属。
    pub fn assistant_history_content(&self, content: &str) -> String {
        if !self.is_shared_conversation() {
            return content.into();
        }
        let mut obj = serde_json::Map::new();
        if let Some(name) = self.speaker_name.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("in_reply_to_speaker_name".into(), serde_json::json!(name));
        }
        obj.insert(
            "in_reply_to_speaker".into(),
            serde_json::json!(speaker(self)),
        );
        obj.insert(
            "in_reply_to_message_id".into(),
            serde_json::json!(&self.message_id),
        );
        let metadata = serde_json::Value::Object(obj);
        format!("[AI 回复信息: {metadata}]\n{content}")
    }

    /// 序列化为结构化历史记录字符串（落库时必须搭配 `USER_CONTEXT_ROLE` 角色，不可使用旧版 `user` 角色）。
    pub fn history_content(&self, clean_text: &str) -> String {
        serde_json::to_string(&HistoryMessage::from_context(self, clean_text))
            .expect("conversation input serializes")
    }
}

fn bounded_images(images: &[String]) -> Vec<String> {
    let mut bounded = Vec::new();
    for image in images.iter().filter(|image| usable_image_url(image)) {
        if !bounded.contains(image) {
            bounded.push(image.clone());
            if bounded.len() == MAX_IMAGES {
                break;
            }
        }
    }
    bounded
}

fn bounded_runtime_images(images: &[String]) -> Vec<String> {
    let mut bounded = Vec::new();
    for image in images
        .iter()
        .filter(|image| usable_image_url(image) || usable_inline_image_data_uri(image))
    {
        if !bounded.contains(image) {
            bounded.push(image.clone());
            if bounded.len() == MAX_IMAGES {
                break;
            }
        }
    }
    bounded
}

fn speaker(ctx: &AgentContext) -> IdentityRef {
    if let Some(native) = &ctx.native {
        return native.actor.clone();
    }
    let platform = match ctx.platform.as_str() {
        "onebot" => Platform::OneBot,
        "telegram" => Platform::Telegram,
        "discord" => Platform::Discord,
        "feishu" => Platform::Feishu,
        "qq_official" => Platform::QqOfficial,
        other => Platform::Other(other.into()),
    };
    IdentityRef::new(
        platform,
        IdentityKind::User,
        IdentityScheme::Native,
        ctx.user_identity(),
        None::<String>,
    )
    .expect("legacy actor identity is valid")
}

pub fn append_reply_context(
    message: &mut ChatMessage,
    reply_id: Option<&str>,
    reply_snapshot: Option<&AgentReplySnapshot>,
    history: &[(String, String)],
) {
    let Some(reply_id) = reply_id else {
        return;
    };
    let found = history
        .iter()
        .rev()
        .filter_map(|(role, content)| HistoryMessage::decode(role, content))
        .find(|entry| entry.message_id.as_deref() == Some(reply_id));
    if let Some(quoted) = found {
        message.content.push_str("\n[引用原消息，仅作背景]\n");
        message.content.push_str(&quoted.reply_excerpt());
        for image in quoted.images {
            if message.images.len() < MAX_IMAGES && !message.images.contains(&image) {
                message.images.push(image);
            }
        }
    } else if let Some(snapshot) = reply_snapshot {
        let body = snapshot
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(4096).collect::<String>());
        let snapshot_images = bounded_images(&snapshot.images);
        if body.is_some() || !snapshot_images.is_empty() {
            let metadata = serde_json::json!({
                "message_id": reply_id,
                "sender_id": snapshot.sender_id,
            });
            let excerpt = body.unwrap_or_else(|| "[图片]".into());
            message.content.push_str("\n[引用原消息，仅作背景]\n");
            message
                .content
                .push_str(&format!("[引用消息信息: {metadata}]\n{excerpt}"));
            for image in snapshot_images {
                if message.images.len() < MAX_IMAGES && !message.images.contains(&image) {
                    message.images.push(image);
                }
            }
        } else {
            message
                .content
                .push_str("\n[引用原消息不在当前会话的近期记录中，无法读取；请勿猜测其内容。]");
        }
    } else {
        message
            .content
            .push_str("\n[引用原消息不在当前会话的近期记录中，无法读取；请勿猜测其内容。]");
    }
}

// 独立限制历史上下文中的图片总数（最多保留最近 16 张），超出的旧图片移除并在正文中追加提示标记。
pub fn trim_history_images(messages: &mut [ChatMessage]) {
    let mut remaining = 16usize;
    for message in messages.iter_mut().rev() {
        if message.images.len() > remaining {
            message.images.truncate(remaining);
            message
                .content
                .push_str("\n[更早的图片已移出本轮视觉上下文]");
        }
        remaining -= message.images.len();
    }
}

/// 剥离回复正文或助手历史开头意外带出的内部历史元数据标签（如 `[AI 回复信息: {...}]`、`[消息信息: {...}]`、`[引用消息信息: {...}]`）。
///
/// 按括号深度与 JSON 字符串转义匹配闭合 `]`，既支持单行也支持换行折行后的 JSON，不会误伤正文中的普通方括号（例如 `[表情: 开心]`）。
#[must_use]
pub fn strip_leaked_history_metadata(content: &str) -> String {
    const PREFIXES: &[&str] = &[
        "[AI 回复信息:",
        "[消息信息:",
        "[引用消息信息:",
        "[当前发言人：",
        "[当前发言人:",
        "[关系印象：",
        "[关系印象:",
        "[世界观设定补充：",
        "[世界观设定补充:",
        "[发送了表情包：",
        "[发送了表情包:",
        "[戳了戳：",
        "[戳了戳:",
        "[贴了表情回应：",
        "[贴了表情回应:",
    ];
    let mut rest = content;
    let mut stripped_any = false;
    loop {
        let trimmed = rest.trim_start();
        let Some(prefix) = PREFIXES.iter().find(|prefix| trimmed.starts_with(**prefix)) else {
            break;
        };
        let mut depth = 1usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut close_end = None;
        for (offset, ch) in trimmed[prefix.len()..].char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        close_end = Some(prefix.len() + offset + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = close_end else {
            break;
        };
        rest = &trimmed[end..];
        stripped_any = true;
    }
    if stripped_any {
        rest.trim_start().to_owned()
    } else {
        content.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use nuono_domain::{BotIdentity, ConversationRef, DomainEvent, DomainEventKind, DomainMessage};
    use serde_json::json;

    use super::*;

    fn identity(kind: IdentityKind, value: &str, namespace: Option<&str>) -> IdentityRef {
        IdentityRef::new(
            Platform::OneBot,
            kind,
            IdentityScheme::Native,
            value,
            namespace,
        )
        .unwrap()
    }

    fn context(segments: Vec<MessageSegment>, group: bool) -> AgentContext {
        let actor = identity(IdentityKind::User, "member-A", Some("tenant-A"));
        let bot = BotIdentity::new(
            "instance-A",
            identity(IdentityKind::Bot, "bot-A", Some("tenant-A")),
            None,
        )
        .unwrap();
        let conversation = if group {
            ConversationRef::group(identity(IdentityKind::Group, "group-A", Some("tenant-A")))
                .unwrap()
        } else {
            ConversationRef::direct(actor.clone(), None).unwrap()
        };
        let message = DomainMessage::new("message-A", segments, actor.clone(), json!({})).unwrap();
        let now = Utc::now();
        let event = DomainEvent::new(
            "event-A",
            now,
            now,
            bot,
            Some(actor),
            Some(conversation),
            DomainEventKind::Message(message),
            json!({}),
        )
        .unwrap();
        AgentContext::from_domain_event(&event).unwrap()
    }

    fn image(source: FileSource) -> MessageSegment {
        MessageSegment::Image { source, id: None }
    }

    fn persona(id: &str) -> crate::persona::PersonaSnapshot {
        serde_json::from_value(json!({
            "id": id,
            "name": "character",
            "description": "",
            "system_prompt": "",
            "enabled": true,
            "avatar_filename": null,
            "portrait_filename": null,
            "reference_audio_filename": null,
            "reference_text": "",
            "language": "zh",
            "tts_provider": null,
            "voice_id": null,
            "revision": 1,
            "updated_at": "2026-10-05",
        }))
        .unwrap()
    }

    #[test]
    fn group_members_share_history_but_keep_separate_active_run_keys() {
        let first = context(vec![MessageSegment::text("hello")], true);
        let mut second = first.clone();
        second.native.as_mut().unwrap().actor =
            identity(IdentityKind::User, "member-B", Some("tenant-A"));
        assert_eq!(first.session_id(), second.session_id());
        assert_ne!(first.base_session_id(), second.base_session_id());
        let mut other_persona = first.clone();
        other_persona.persona = Some(persona("persona-B"));
        assert_ne!(first.session_id(), other_persona.session_id());
        assert_eq!(first.base_session_id(), other_persona.base_session_id());
        other_persona.persona.as_mut().unwrap().revision = 2;
        assert_eq!(
            other_persona.session_id(),
            {
                let mut same = first;
                same.persona = Some(persona("persona-B"));
                same.session_id()
            },
            "editing the same character should retain its group history"
        );
    }

    #[test]
    fn shared_history_isolates_bot_platform_group_namespace_and_channel() {
        let original = context(vec![], true);
        let original_key = original.session_id();
        let mut other_bot = original.clone();
        other_bot.native.as_mut().unwrap().bot.instance_id =
            nuono_domain::NativeId::new("instance-B").unwrap();
        let mut other_account = original.clone();
        other_account.native.as_mut().unwrap().bot.account_id =
            identity(IdentityKind::Bot, "bot-B", Some("tenant-A"));
        let mut other_platform = original.clone();
        other_platform.native.as_mut().unwrap().bot.account_id = IdentityRef::new(
            Platform::Telegram,
            IdentityKind::Bot,
            IdentityScheme::Numeric,
            "10001",
            None::<&str>,
        )
        .unwrap();
        let mut other_group = original.clone();
        other_group.native.as_mut().unwrap().conversation = Some(
            ConversationRef::group(identity(IdentityKind::Group, "group-B", Some("tenant-A")))
                .unwrap(),
        );
        let mut other_namespace = original.clone();
        other_namespace.native.as_mut().unwrap().conversation = Some(
            ConversationRef::group(identity(IdentityKind::Group, "group-A", Some("tenant-B")))
                .unwrap(),
        );
        for context in [
            other_bot,
            other_account,
            other_platform,
            other_group,
            other_namespace,
        ] {
            assert_ne!(original_key, context.session_id());
        }
        let mut channel = original;
        channel.native.as_mut().unwrap().conversation = Some(
            ConversationRef::channel(
                identity(IdentityKind::Channel, "channel-A", Some("tenant-A")),
                Some(identity(IdentityKind::Group, "group-A", Some("tenant-A"))),
            )
            .unwrap(),
        );
        let mut sibling = channel.clone();
        sibling.native.as_mut().unwrap().conversation = Some(
            ConversationRef::channel(
                identity(IdentityKind::Channel, "channel-B", Some("tenant-A")),
                Some(identity(IdentityKind::Group, "group-A", Some("tenant-A"))),
            )
            .unwrap(),
        );
        let mut second_member = channel.clone();
        second_member.native.as_mut().unwrap().actor =
            identity(IdentityKind::User, "member-B", Some("tenant-A"));
        assert_eq!(channel.session_id(), second_member.session_id());
        assert_ne!(channel.session_id(), sibling.session_id());
        assert_ne!(channel.session_id(), original_key);
        assert_ne!(channel.base_session_id(), second_member.base_session_id());
    }

    #[test]
    fn legacy_group_history_uses_bot_target_and_platform_but_not_user() {
        let event = json!({
            "post_type": "message", "platform": "onebot", "message_type": "group",
            "user_id": 1001, "group_id": 2002, "message": "hello"
        });
        let first = AgentContext::from_runtime_event(42, &event).unwrap();
        let mut second = first.clone();
        second.user_id = 1002;
        assert_eq!(first.session_id(), second.session_id());
        assert_eq!(first.base_session_id(), "onebot:2002:1001");
        assert_ne!(first.base_session_id(), second.base_session_id());
        for changed in [
            AgentContext {
                bot_id: 43,
                ..first.clone()
            },
            AgentContext {
                platform: "telegram".into(),
                ..first.clone()
            },
            AgentContext {
                group_id: Some(2003),
                ..first.clone()
            },
            AgentContext {
                channel_id: Some("sub-channel".into()),
                ..first.clone()
            },
        ] {
            assert_ne!(first.session_id(), changed.session_id());
        }
    }

    #[test]
    fn private_sessions_and_plain_content_keep_existing_behavior() {
        let native = context(vec![MessageSegment::text("hello")], false);
        assert_eq!(native.session_id(), native.base_session_id());
        assert_eq!(native.user_message("hello").content, "hello");
        let legacy = AgentContext::from_runtime_event(
            42,
            &json!({
                "post_type": "message", "message_type": "private", "user_id": 1001,
                "message": "hello"
            }),
        )
        .unwrap();
        assert_eq!(legacy.session_id(), "onebot:private:1001");
        assert_eq!(legacy.user_message("hello").content, "hello");
    }

    #[test]
    fn extracts_typed_images_and_reply_without_promoting_unknown_raw_data() {
        let context = context(
            vec![
                MessageSegment::text("look "),
                MessageSegment::At {
                    user_id: "bot-A".into(),
                },
                image(FileSource::Url("https://example.com/image.png".into())),
                MessageSegment::reply("previous-message"),
                MessageSegment::Unknown {
                    kind: "image".into(),
                    data: json!({"url": "https://example.com/hidden.png", "reply": "fake"}),
                },
                MessageSegment::text("here"),
            ],
            true,
        );
        assert_eq!(context.content, "look here");
        assert_eq!(context.images, vec!["https://example.com/image.png"]);
        assert_eq!(
            context.reply_to_message_id.as_deref(),
            Some("previous-message")
        );
        assert!(context.native.as_ref().unwrap().mentioned);
        let message = context.user_message("look here");
        assert_eq!(message.images, context.images);
        assert!(message.content.contains("member-A"));
        assert!(message.content.contains("tenant-A"));
        assert!(message.content.contains("message-A"));
        assert!(!message.content.contains("hidden.png"));
    }

    #[test]
    fn images_alone_have_a_triggerable_placeholder() {
        let incoming = context(
            vec![image(FileSource::Url(
                "https://example.com/image.png".into(),
            ))],
            false,
        );
        assert_eq!(incoming.content, "[图片]");
        assert_eq!(incoming.user_message(&incoming.content).images.len(), 1);
        let unavailable = context(
            vec![image(FileSource::Path("/private/image.png".into()))],
            false,
        );
        assert!(unavailable.content.contains("无法读取"));
        assert!(unavailable.images.is_empty());
        assert!(!unavailable.content.contains("/private/image.png"));
    }

    #[test]
    fn a_quote_without_text_preserves_its_reference_as_input() {
        let incoming = context(
            vec![
                MessageSegment::At {
                    user_id: "bot-A".into(),
                },
                MessageSegment::reply("previous-message"),
            ],
            true,
        );
        assert_eq!(incoming.content, "[引用消息]");
        assert_eq!(
            incoming.reply_to_message_id.as_deref(),
            Some("previous-message")
        );
        assert!(incoming.native.as_ref().unwrap().mentioned);
    }

    #[test]
    fn limits_deduplicates_images_and_explains_unsupported_sources() {
        let mut segments = vec![MessageSegment::text("question")];
        for index in 0..5 {
            segments.push(image(FileSource::Url(format!(
                "https://example.com/{index}.png"
            ))));
        }
        segments.extend([
            image(FileSource::Url("https://example.com/0.png".into())),
            image(FileSource::Base64("data:image/png;base64,secret".into())),
            image(FileSource::Id("platform-image-id".into())),
            image(FileSource::Raw("https://example.com/not-typed.png".into())),
            image(FileSource::Url("https://".into())),
            image(FileSource::Url(
                "https://user:pass@example.com/image.png".into(),
            )),
            image(FileSource::Url(format!(
                "https://example.com/{}",
                "x".repeat(MAX_IMAGE_URL_BYTES)
            ))),
            image(FileSource::Url(
                "https://example.com/white space.png".into(),
            )),
        ]);
        let context = context(segments, false);
        assert_eq!(context.images.len(), MAX_IMAGES);
        assert!(context.content.contains("超过 4 张"));
        assert!(context.content.contains("无法读取"));
        assert!(!context.content.contains("secret"));
        assert!(!context.content.contains("platform-image-id"));
        assert!(
            context
                .images
                .iter()
                .all(|image| image.len() <= MAX_IMAGE_URL_BYTES)
        );
    }

    #[test]
    fn history_round_trip_preserves_speaker_media_and_reference_metadata() {
        let context = context(
            vec![
                MessageSegment::text("hello"),
                image(FileSource::Url("https://example.com/image.png".into())),
                MessageSegment::reply("previous"),
            ],
            true,
        );
        let raw = context.history_content("clean hello");
        let stored = HistoryMessage::decode(USER_CONTEXT_ROLE, &raw).unwrap();
        assert_eq!(stored.speaker, context.native.as_ref().unwrap().actor);
        assert_eq!(stored.content, "clean hello");
        assert_eq!(stored.message_id.as_deref(), Some("message-A"));
        assert_eq!(stored.reply_to_message_id.as_deref(), Some("previous"));
        assert_eq!(stored.chat_message().images, context.images);
        assert!(stored.reply_excerpt().contains("clean hello"));
        assert!(stored.reply_excerpt().contains("member-A"));
    }

    #[test]
    fn legacy_json_text_is_never_interpreted_as_a_history_envelope() {
        let context = context(vec![], false);
        let raw = context.history_content("user wrote JSON");
        assert!(HistoryMessage::decode("user", &raw).is_none());
        assert!(HistoryMessage::decode("assistant", &raw).is_none());
        assert!(HistoryMessage::decode(USER_CONTEXT_ROLE, "old plain text").is_none());
        let mut unsupported: serde_json::Value = serde_json::from_str(&raw).unwrap();
        unsupported["version"] = json!(2);
        assert!(HistoryMessage::decode(USER_CONTEXT_ROLE, &unsupported.to_string()).is_none());
        unsupported["version"] = json!(1);
        unsupported["speaker"]["kind"] = json!("bot");
        assert!(HistoryMessage::decode(USER_CONTEXT_ROLE, &unsupported.to_string()).is_none());
    }

    #[test]
    fn old_serialized_contexts_default_new_media_fields() {
        let context = context(vec![MessageSegment::text("hello")], false);
        let mut raw = serde_json::to_value(&context).unwrap();
        raw.as_object_mut().unwrap().remove("images");
        raw.as_object_mut().unwrap().remove("reply_to_message_id");
        let restored: AgentContext = serde_json::from_value(raw).unwrap();
        assert!(restored.images.is_empty());
        assert!(restored.reply_to_message_id.is_none());
        assert!(restored.reply_to_snapshot.is_none());
        assert_eq!(restored.session_id(), context.session_id());
    }

    #[test]
    fn uses_enriched_reply_snapshot_when_quoted_message_is_not_in_local_history() {
        let incoming = context(
            vec![
                MessageSegment::Reply {
                    message_id: "older-msg-1".into(),
                    text: Some("这是之前的报错截图".into()),
                    sender_id: Some("member-B".into()),
                    images: vec![
                        FileSource::Url("https://example.com/err.png".into()),
                        FileSource::Path("/etc/passwd".into()),
                    ],
                },
                MessageSegment::text("帮我看看这个报错"),
            ],
            true,
        );
        assert_eq!(incoming.reply_to_message_id.as_deref(), Some("older-msg-1"));
        let snapshot = incoming.reply_to_snapshot.as_ref().expect("应保留引用快照");
        assert_eq!(snapshot.text.as_deref(), Some("这是之前的报错截图"));
        assert_eq!(snapshot.sender_id.as_deref(), Some("member-B"));
        assert_eq!(snapshot.images, vec!["https://example.com/err.png"]);

        let mut msg = incoming.user_message("帮我看看这个报错");
        append_reply_context(
            &mut msg,
            incoming.reply_to_message_id.as_deref(),
            incoming.reply_to_snapshot.as_ref(),
            &[],
        );
        assert!(msg.content.contains("这是之前的报错截图"));
        assert!(msg.content.contains("member-B"));
        assert!(!msg.content.contains("不在当前会话的近期记录中"));
        assert_eq!(msg.images, vec!["https://example.com/err.png"]);
    }

    #[test]
    fn inline_data_uri_images_reach_current_turn_without_bloating_history() {
        let inline = "data:image/png;base64,iVBORw0KGgo=".to_owned();
        let remote = "https://example.com/pic.png".to_owned();
        let unsafe_svg = "data:image/svg+xml;base64,PHN2Zz4=".to_owned();
        let ctx = context(vec![MessageSegment::text("帮我改一下这张图")], false).with_images(vec![
            inline.clone(),
            remote.clone(),
            unsafe_svg,
        ]);
        let current = ctx.user_message("帮我改一下这张图");
        assert_eq!(current.images, vec![inline, remote.clone()]);
        let raw_history = ctx.history_content("帮我改一下这张图");
        let restored = HistoryMessage::decode(USER_CONTEXT_ROLE, &raw_history).unwrap();
        assert_eq!(restored.images, vec![remote]);
    }

    #[test]
    fn strip_leaked_history_metadata_removes_leading_envelopes_without_touching_body() {
        let leaked = "[AI 回复信息: {\"in_reply_to_message_id\":\"-1385382019\",\"in_reply_to_speaker\":{\"kind\":\"user\",\"platform\":\"one_bot\",\"scheme\":\"native\",\"value\":\"1291147245\"}}]\n来试试，看看换上你的老婆图会怎么样";
        assert_eq!(
            strip_leaked_history_metadata(leaked),
            "来试试，看看换上你的老婆图会怎么样"
        );

        let chained = "[消息信息: {\"speaker\":{\"value\":\"a]b\"},\"message_id\":\"1\"}]\n[AI 回复信息: {\"in_reply_to_message_id\":\"1\"}]\n  [表情: 开心] 收到啦";
        assert_eq!(
            strip_leaked_history_metadata(chained),
            "[表情: 开心] 收到啦"
        );

        let normal = "[表情: 开心] 普通回复 [方括号]";
        assert_eq!(strip_leaked_history_metadata(normal), normal);

        let anchor = "[当前发言人：荧惑（群主，ID: 2609145334）]\n111 怎么啦";
        assert_eq!(strip_leaked_history_metadata(anchor), "111 怎么啦");

        let interaction = "[戳了戳：用户 20001]\n[贴了表情回应：👍]\n已经戳完啦";
        assert_eq!(strip_leaked_history_metadata(interaction), "已经戳完啦");

        let rp_hints = "[关系印象：Mikoto | 熟悉·损友]\n[世界观设定补充：\n- 隐海修会：拉古那教团]\n好呀，一起去吧";
        assert_eq!(strip_leaked_history_metadata(rp_hints), "好呀，一起去吧");
    }

    #[test]
    fn group_messages_distinguish_different_speakers_by_name_role_and_id() {
        let mikoto = AgentContext::from_runtime_event(
            3292875604,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 1075905724_i64,
                "user_id": 111111111_i64,
                "message_id": "m-mikoto",
                "message": "摸摸摸摸",
                "sender": { "user_id": 111111111_i64, "nickname": "Mikoto", "role": "member" }
            }),
        )
        .unwrap();
        let owner = AgentContext::from_runtime_event(
            3292875604,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 1075905724_i64,
                "user_id": 2609145334_i64,
                "message_id": "m-owner",
                "message": "111",
                "sender": { "user_id": 2609145334_i64, "card": "荧惑", "nickname": "旧昵称", "role": "owner" }
            }),
        )
        .unwrap();

        assert_eq!(mikoto.speaker_name.as_deref(), Some("Mikoto"));
        assert_eq!(mikoto.speaker_role, None);
        assert_eq!(owner.speaker_name.as_deref(), Some("荧惑"));
        assert_eq!(owner.speaker_role.as_deref(), Some("群主"));

        let mikoto_hist =
            HistoryMessage::decode(USER_CONTEXT_ROLE, &mikoto.history_content("摸摸摸摸")).unwrap();
        let mikoto_chat = mikoto_hist.chat_message();
        assert!(mikoto_chat.content.contains("发言人=Mikoto(ID:111111111)"));

        let owner_msg = owner.user_message("111");
        assert!(
            owner_msg
                .content
                .contains("发言人=荧惑(群主, ID:2609145334)")
        );
        assert_eq!(
            owner.current_speaker_anchor().as_deref(),
            Some("[当前发言人：荧惑（群主，ID: 2609145334）]")
        );
    }
}
