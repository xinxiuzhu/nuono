use super::DomainModelError;
use super::identity::{BotIdentity, ConversationRef, IdentityKind, IdentityRef, NativeId};
use crate::message::MessageSegment;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// 平台无关的强类型通知事件分类。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoticeKind {
    /// 机器人加入群聊/频道，或被添加为好友。
    BotJoined,
    /// 机器人退出/被移出群聊/频道，或被删除好友。
    BotLeft,
    /// 群聊或频道有新成员加入。
    MemberJoined,
    /// 群聊或频道有成员退出或被移出。
    MemberLeft,
    /// 戳一戳、拍一拍等轻量互动提醒。
    Poke,
    /// 尚未纳入统一语义的长尾平台通知透传。
    Custom {
        kind: String,
        #[serde(default)]
        data: Value,
        #[serde(default)]
        raw: Value,
    },
}

impl NoticeKind {
    /// 返回稳定、跨平台一致的通知类型名。
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::BotJoined => "bot_joined",
            Self::BotLeft => "bot_left",
            Self::MemberJoined => "member_joined",
            Self::MemberLeft => "member_left",
            Self::Poke => "poke",
            Self::Custom { kind, .. } => kind.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DomainEventKind {
    Message(DomainMessage),
    Notice(NoticeKind),
    Request {
        request_type: String,
        sub_type: Option<String>,
    },
    Meta {
        event_type: String,
        sub_type: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainMessage {
    pub message_id: NativeId,
    pub segments: Vec<MessageSegment>,
    pub sender: IdentityRef,
    #[serde(default)]
    pub raw: Value,
}

impl DomainMessage {
    pub fn new(
        message_id: impl Into<String>,
        segments: Vec<MessageSegment>,
        sender: IdentityRef,
        raw: Value,
    ) -> Result<Self, DomainModelError> {
        if *sender.kind() != IdentityKind::User {
            return Err(DomainModelError::InvalidValue {
                field: "sender",
                expected: "a user identity",
            });
        }
        Ok(Self {
            message_id: NativeId::new(message_id)?,
            segments,
            sender,
            raw,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomainEvent {
    pub event_id: NativeId,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub bot: BotIdentity,
    /// 触发事件的操作人（如发言人、戳人者、拉人/踢人管理员）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<IdentityRef>,
    /// 事件作用的被操作对象（如被戳者、进群/退群成员或机器人自身）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<IdentityRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationRef>,
    pub kind: DomainEventKind,
    #[serde(default)]
    pub raw: Value,
}

#[derive(Deserialize)]
struct DomainEventWire {
    event_id: NativeId,
    occurred_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    bot: BotIdentity,
    #[serde(default)]
    actor: Option<IdentityRef>,
    #[serde(default)]
    target: Option<IdentityRef>,
    #[serde(default)]
    conversation: Option<ConversationRef>,
    kind: DomainEventKind,
    #[serde(default)]
    raw: Value,
}

impl DomainEvent {
    #[expect(
        clippy::too_many_arguments,
        reason = "领域事件各必填字段需要一次校验构造"
    )]
    pub fn new(
        event_id: impl Into<String>,
        occurred_at: DateTime<Utc>,
        received_at: DateTime<Utc>,
        bot: BotIdentity,
        actor: Option<IdentityRef>,
        conversation: Option<ConversationRef>,
        kind: DomainEventKind,
        raw: Value,
    ) -> Result<Self, DomainModelError> {
        Self::from_parts(
            NativeId::new(event_id)?,
            occurred_at,
            received_at,
            bot,
            actor,
            None,
            conversation,
            kind,
            raw,
        )
    }

    /// 附加并校验事件的被操作对象身份（仅允许与当前机器人同平台的用户或机器人身份）。
    pub fn with_target(mut self, target: IdentityRef) -> Result<Self, DomainModelError> {
        validate_target(&self.bot, &target)?;
        self.target = Some(target);
        Ok(self)
    }

    #[expect(clippy::too_many_arguments, reason = "与 new 对齐的内部构造辅助函数")]
    fn from_parts(
        event_id: NativeId,
        occurred_at: DateTime<Utc>,
        received_at: DateTime<Utc>,
        bot: BotIdentity,
        actor: Option<IdentityRef>,
        target: Option<IdentityRef>,
        conversation: Option<ConversationRef>,
        kind: DomainEventKind,
        raw: Value,
    ) -> Result<Self, DomainModelError> {
        if received_at < occurred_at {
            return Err(DomainModelError::InvalidValue {
                field: "received_at",
                expected: "a timestamp at or after occurred_at",
            });
        }
        if let Some(actor) = &actor {
            if *actor.kind() != IdentityKind::User {
                return Err(DomainModelError::InvalidValue {
                    field: "actor",
                    expected: "a user identity",
                });
            }
            if actor.platform() != bot.platform() {
                return Err(DomainModelError::PlatformMismatch { field: "actor" });
            }
        }
        if let Some(target) = &target {
            validate_target(&bot, target)?;
        }
        if let Some(conversation) = &conversation {
            conversation.validate()?;
            if conversation.platform() != bot.platform() {
                return Err(DomainModelError::PlatformMismatch {
                    field: "conversation",
                });
            }
        }

        if let DomainEventKind::Message(message) = &kind {
            let actor = actor.as_ref().ok_or(DomainModelError::InvalidValue {
                field: "actor",
                expected: "a message actor",
            })?;
            if conversation.is_none() {
                return Err(DomainModelError::InvalidValue {
                    field: "conversation",
                    expected: "a message conversation",
                });
            }
            if &message.sender != actor {
                return Err(DomainModelError::InvalidValue {
                    field: "message.sender",
                    expected: "the same identity as actor",
                });
            }
        }

        Ok(Self {
            event_id,
            occurred_at,
            received_at,
            bot,
            actor,
            target,
            conversation,
            kind,
            raw,
        })
    }

    pub fn message(&self) -> Option<&DomainMessage> {
        match &self.kind {
            DomainEventKind::Message(message) => Some(message),
            _ => None,
        }
    }

    /// 当本事件为强类型通知时返回其通知分类。
    pub fn notice(&self) -> Option<&NoticeKind> {
        match &self.kind {
            DomainEventKind::Notice(kind) => Some(kind),
            _ => None,
        }
    }
}

fn validate_target(bot: &BotIdentity, target: &IdentityRef) -> Result<(), DomainModelError> {
    if !matches!(target.kind(), IdentityKind::User | IdentityKind::Bot) {
        return Err(DomainModelError::InvalidValue {
            field: "target",
            expected: "a user or bot identity",
        });
    }
    if target.platform() != bot.platform() {
        return Err(DomainModelError::PlatformMismatch { field: "target" });
    }
    Ok(())
}

impl<'de> Deserialize<'de> for DomainEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = DomainEventWire::deserialize(deserializer)?;
        Self::from_parts(
            wire.event_id,
            wire.occurred_at,
            wire.received_at,
            wire.bot,
            wire.actor,
            wire.target,
            wire.conversation,
            wire.kind,
            wire.raw,
        )
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionScope {
    Conversation {
        conversation: ConversationRef,
    },
    Actor {
        actor: IdentityRef,
    },
    ActorInConversation {
        actor: IdentityRef,
        conversation: ConversationRef,
    },
    BotInstance,
}

impl SessionScope {
    fn validate(&self, bot: &BotIdentity) -> Result<(), DomainModelError> {
        match self {
            Self::Conversation { conversation } => {
                conversation.validate()?;
                ensure_platform(bot, conversation.platform(), "conversation")
            }
            Self::Actor { actor } => {
                ensure_actor(actor)?;
                ensure_platform(bot, actor.platform(), "actor")
            }
            Self::ActorInConversation {
                actor,
                conversation,
            } => {
                ensure_actor(actor)?;
                conversation.validate()?;
                ensure_platform(bot, actor.platform(), "actor")?;
                ensure_platform(bot, conversation.platform(), "conversation")
            }
            Self::BotInstance => Ok(()),
        }
    }
}

fn ensure_actor(actor: &IdentityRef) -> Result<(), DomainModelError> {
    if *actor.kind() != IdentityKind::User {
        return Err(DomainModelError::InvalidValue {
            field: "actor",
            expected: "a user identity",
        });
    }
    Ok(())
}

fn ensure_platform(
    bot: &BotIdentity,
    platform: &super::identity::Platform,
    field: &'static str,
) -> Result<(), DomainModelError> {
    if bot.platform() != platform {
        return Err(DomainModelError::PlatformMismatch { field });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct SessionKey {
    pub version: u8,
    pub bot: BotIdentity,
    pub scope: SessionScope,
}

#[derive(Deserialize)]
struct SessionKeyWire {
    version: u8,
    bot: BotIdentity,
    scope: SessionScope,
}

impl SessionKey {
    pub const VERSION: u8 = 1;

    pub fn new(bot: BotIdentity, scope: SessionScope) -> Result<Self, DomainModelError> {
        scope.validate(&bot)?;
        Ok(Self {
            version: Self::VERSION,
            bot,
            scope,
        })
    }
}

impl<'de> Deserialize<'de> for SessionKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = SessionKeyWire::deserialize(deserializer)?;
        if wire.version != Self::VERSION {
            return Err(serde::de::Error::custom("unsupported session key version"));
        }
        wire.scope
            .validate(&wire.bot)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            version: wire.version,
            bot: wire.bot,
            scope: wire.scope,
        })
    }
}

impl fmt::Display for SessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let encoded = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        f.write_str(&encoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{IdentityScheme, Platform};

    fn identity(platform: Platform, kind: IdentityKind, value: &str) -> IdentityRef {
        let scheme = if platform == Platform::Discord {
            IdentityScheme::Snowflake
        } else {
            IdentityScheme::Numeric
        };
        IdentityRef::new(platform, kind, scheme, value, None::<String>).unwrap()
    }

    fn bot(instance_id: &str, platform: Platform) -> BotIdentity {
        let account = identity(platform, IdentityKind::Bot, "1");
        BotIdentity::new(instance_id, account, None).unwrap()
    }

    #[test]
    fn session_scopes_are_stable_and_do_not_collide() {
        let platform = Platform::Telegram;
        let bot = bot("instance", platform.clone());
        let actor = identity(platform.clone(), IdentityKind::User, "42");
        let group =
            ConversationRef::group(identity(platform, IdentityKind::Group, "-1001234567890"))
                .unwrap();

        let actor_key = SessionKey::new(
            bot.clone(),
            SessionScope::Actor {
                actor: actor.clone(),
            },
        )
        .unwrap();
        let conversation_key = SessionKey::new(
            bot.clone(),
            SessionScope::Conversation {
                conversation: group.clone(),
            },
        )
        .unwrap();
        let combined_key = SessionKey::new(
            bot,
            SessionScope::ActorInConversation {
                actor,
                conversation: group,
            },
        )
        .unwrap();

        assert_ne!(actor_key.to_string(), conversation_key.to_string());
        assert_ne!(actor_key.to_string(), combined_key.to_string());
        let restored: SessionKey = serde_json::from_str(&combined_key.to_string()).unwrap();
        assert_eq!(restored, combined_key);
    }

    #[test]
    fn domain_event_roundtrips_and_rejects_sender_mismatch() {
        let platform = Platform::Telegram;
        let bot = bot("instance", platform.clone());
        let actor = identity(platform.clone(), IdentityKind::User, "42");
        let conversation = ConversationRef::direct(actor.clone(), None).unwrap();
        let message = DomainMessage::new(
            "message-1",
            vec![MessageSegment::text("hello")],
            actor.clone(),
            serde_json::json!({"update_id": 1}),
        )
        .unwrap();
        let now = Utc::now();
        let event = DomainEvent::new(
            "event-1",
            now,
            now,
            bot.clone(),
            Some(actor.clone()),
            Some(conversation.clone()),
            DomainEventKind::Message(message),
            serde_json::json!({"raw": true}),
        )
        .unwrap();
        let restored: DomainEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(restored, event);

        let other = identity(platform, IdentityKind::User, "43");
        let mismatched = DomainMessage::new("message-2", vec![], other, Value::Null).unwrap();
        assert!(
            DomainEvent::new(
                "event-2",
                now,
                now,
                bot,
                Some(actor),
                Some(conversation),
                DomainEventKind::Message(mismatched),
                Value::Null,
            )
            .is_err()
        );
    }

    #[test]
    fn domain_event_rejects_invalid_wire_invariants() {
        let platform = Platform::Telegram;
        let bot = bot("instance", platform.clone());
        let actor = identity(platform, IdentityKind::User, "42");
        let conversation = ConversationRef::direct(actor.clone(), None).unwrap();
        let now = Utc::now();
        let mut value = serde_json::to_value(
            DomainEvent::new(
                "event-1",
                now,
                now,
                bot,
                Some(actor.clone()),
                Some(conversation),
                DomainEventKind::Message(
                    DomainMessage::new("message-1", vec![], actor, Value::Null).unwrap(),
                ),
                Value::Null,
            )
            .unwrap(),
        )
        .unwrap();
        value["actor"] = Value::Null;
        assert!(serde_json::from_value::<DomainEvent>(value).is_err());
    }

    #[test]
    fn notice_kind_and_target_roundtrip_and_validate_platform() {
        let bot = bot("instance", Platform::OneBot);
        let actor = identity(Platform::OneBot, IdentityKind::User, "1001");
        let target_user = identity(Platform::OneBot, IdentityKind::User, "1002");
        let group = ConversationRef::group(identity(Platform::OneBot, IdentityKind::Group, "9001"))
            .unwrap();
        let now = Utc::now();

        let poke = DomainEvent::new(
            "notice-1",
            now,
            now,
            bot.clone(),
            Some(actor.clone()),
            Some(group.clone()),
            DomainEventKind::Notice(NoticeKind::Poke),
            serde_json::json!({"sub_type": "poke"}),
        )
        .unwrap()
        .with_target(target_user.clone())
        .unwrap();
        assert_eq!(poke.notice(), Some(&NoticeKind::Poke));
        assert_eq!(poke.target.as_ref(), Some(&target_user));
        let restored: DomainEvent =
            serde_json::from_str(&serde_json::to_string(&poke).unwrap()).unwrap();
        assert_eq!(restored, poke);

        let bot_joined = DomainEvent::new(
            "notice-2",
            now,
            now,
            bot.clone(),
            Some(actor),
            Some(group),
            DomainEventKind::Notice(NoticeKind::BotJoined),
            Value::Null,
        )
        .unwrap()
        .with_target(bot.account_id.clone())
        .unwrap();
        assert_eq!(bot_joined.notice(), Some(&NoticeKind::BotJoined));
        assert_eq!(bot_joined.target.as_ref(), Some(&bot.account_id));

        let custom = NoticeKind::Custom {
            kind: "group_recall".into(),
            data: serde_json::json!({"message_id": "42"}),
            raw: serde_json::json!({"notice_type": "group_recall"}),
        };
        assert_eq!(custom.as_str(), "group_recall");
        let restored_custom: NoticeKind =
            serde_json::from_str(&serde_json::to_string(&custom).unwrap()).unwrap();
        assert_eq!(restored_custom, custom);

        let wrong_platform = identity(Platform::Discord, IdentityKind::User, "1002");
        assert!(poke.clone().with_target(wrong_platform).is_err());
        let wrong_kind = identity(Platform::OneBot, IdentityKind::Group, "9001");
        assert!(poke.with_target(wrong_kind).is_err());
    }

    #[test]
    fn reply_segment_snapshot_roundtrips_with_optional_fields() {
        let with_snapshot = MessageSegment::Reply {
            message_id: "msg-1".into(),
            text: Some("原消息内容".into()),
            sender_id: Some("user-42".into()),
            images: vec![crate::FileSource::Url(
                "https://cdn.example/quoted.png".into(),
            )],
        };
        let encoded = serde_json::to_value(&with_snapshot).unwrap();
        assert_eq!(encoded["data"]["message_id"], "msg-1");
        assert_eq!(encoded["data"]["text"], "原消息内容");
        assert_eq!(encoded["data"]["sender_id"], "user-42");
        assert_eq!(
            encoded["data"]["images"][0]["value"],
            "https://cdn.example/quoted.png"
        );
        let restored: MessageSegment = serde_json::from_value(encoded).unwrap();
        assert_eq!(restored, with_snapshot);

        let minimal = MessageSegment::reply("msg-2");
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json["data"].get("text").is_none());
        assert!(minimal_json["data"].get("sender_id").is_none());
        assert!(minimal_json["data"].get("images").is_none());
    }
}
