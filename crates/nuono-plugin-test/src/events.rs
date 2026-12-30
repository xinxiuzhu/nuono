//! 流畅的跨平台测试事件构造器（[`TestEventBuilder`]）与已装配测试事件（[`TestEvent`]）。
//!
//! 无需手写嵌套 JSON，即可快速构造携带 `@` 提及、图片附件、文件附件、引用消息、
//! 群名片、语言偏好与强类型 `DomainEvent` 的跨平台测试事件。

use nuono_plugin::domain::{
    BotIdentity, ConversationRef, DomainEvent, DomainEventKind, DomainMessage, IdentityKind,
    IdentityRef, IdentityScheme, MessageSegment as DomainSegment, Platform,
};
use nuono_plugin::{Event, Locale, LocaleContext, LocaleSource, ReplySnapshot};
use serde_json::{Value, json};

/// 包含原始运行时 JSON、可选领域事件与语言上下文的测试事件快照。
#[derive(Debug, Clone)]
pub struct TestEvent {
    raw: Value,
    domain: Option<DomainEvent>,
    locale: LocaleContext,
}

impl TestEvent {
    /// 以只读 [`Event`] 视图借用当前测试事件，可直接传给 `MountedTestPlugin::dispatch_event`。
    #[must_use]
    pub fn as_event(&self) -> Event<'_> {
        Event::with_domain(&self.raw, self.domain.as_ref()).with_locale_context(self.locale)
    }

    /// 获取底层原始运行时事件 JSON。
    #[must_use]
    pub fn raw(&self) -> &Value {
        &self.raw
    }

    /// 获取附带的强类型领域事件（若通过 `.with_domain()` 开启）。
    #[must_use]
    pub fn domain(&self) -> Option<&DomainEvent> {
        self.domain.as_ref()
    }

    /// 获取附带的语言上下文快照。
    #[must_use]
    pub fn locale_context(&self) -> LocaleContext {
        self.locale
    }
}

#[derive(Debug, Clone)]
enum ChatKind {
    Group {
        group_id: String,
    },
    Private,
    Channel {
        guild_id: String,
        channel_id: String,
    },
}

#[derive(Debug, Clone)]
enum BuiltSegment {
    Mention(String),
    Image(String),
    File { name: String, source: String },
    Reply(ReplySnapshot),
}

/// 流畅的测试消息事件构造器。
#[derive(Debug, Clone)]
pub struct TestEventBuilder {
    chat: ChatKind,
    platform: String,
    instance_id: String,
    bot_self_id: String,
    user_id: String,
    message_id: String,
    text: String,
    sender_name: String,
    sender_card: Option<String>,
    sender_role: String,
    locale: LocaleContext,
    segments: Vec<BuiltSegment>,
    include_domain: bool,
}

impl TestEventBuilder {
    /// 构造群聊测试消息事件（默认 OneBot 平台与标准测试路由）。
    #[must_use]
    pub fn group(
        group_id: impl Into<String>,
        user_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self::base(
            ChatKind::Group {
                group_id: group_id.into(),
            },
            user_id.into(),
            text.into(),
        )
    }

    /// 构造私聊测试消息事件（默认 OneBot 平台与标准测试路由）。
    #[must_use]
    pub fn private(user_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::base(ChatKind::Private, user_id.into(), text.into())
    }

    /// 构造频道测试消息事件（默认 Discord 平台与标准测试路由）。
    #[must_use]
    pub fn channel(
        guild_id: impl Into<String>,
        channel_id: impl Into<String>,
        user_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self::base(
            ChatKind::Channel {
                guild_id: guild_id.into(),
                channel_id: channel_id.into(),
            },
            user_id.into(),
            text.into(),
        )
        .platform("discord", "test-discord", "10000")
    }

    fn base(chat: ChatKind, user_id: String, text: String) -> Self {
        Self {
            chat,
            platform: "onebot".to_owned(),
            instance_id: "test-bot".to_owned(),
            bot_self_id: "10000".to_owned(),
            user_id,
            message_id: "1".to_owned(),
            text,
            sender_name: "tester".to_owned(),
            sender_card: None,
            sender_role: "member".to_owned(),
            locale: LocaleContext::default(),
            segments: Vec::new(),
            include_domain: false,
        }
    }

    /// 指定平台名、实例名与机器人自身 ID。
    #[must_use]
    pub fn platform(
        mut self,
        platform: impl Into<String>,
        instance_id: impl Into<String>,
        bot_self_id: impl Into<String>,
    ) -> Self {
        self.platform = platform.into();
        self.instance_id = instance_id.into();
        self.bot_self_id = bot_self_id.into();
        self
    }

    /// 设置消息 ID。
    #[must_use]
    pub fn message_id(mut self, message_id: impl Into<String>) -> Self {
        self.message_id = message_id.into();
        self
    }

    /// 设置发送者昵称。
    #[must_use]
    pub fn sender_name(mut self, nickname: impl Into<String>) -> Self {
        self.sender_name = nickname.into();
        self
    }

    /// 设置发送者群名片。
    #[must_use]
    pub fn sender_card(mut self, card: impl Into<String>) -> Self {
        self.sender_card = Some(card.into());
        self
    }

    /// 设置发送者群角色（如 `"owner"`、`"admin"`、`"member"`）。
    #[must_use]
    pub fn sender_role(mut self, role: impl Into<String>) -> Self {
        self.sender_role = role.into();
        self
    }

    /// 设置事件语言偏好。
    #[must_use]
    pub fn locale(mut self, locale: Locale) -> Self {
        self.locale = LocaleContext {
            locale,
            source: LocaleSource::User,
        };
        self
    }

    /// 追加一条 `@某人` 提及消息段。
    #[must_use]
    pub fn mention(mut self, user_id: impl Into<String>) -> Self {
        self.segments.push(BuiltSegment::Mention(user_id.into()));
        self
    }

    /// 追加一条 `@机器人自身` 的提及消息段（使 `event.is_at_me()` 返回 `true`）。
    #[must_use]
    pub fn mention_bot(mut self) -> Self {
        let bot_id = self.bot_self_id.clone();
        self.segments.push(BuiltSegment::Mention(bot_id));
        self
    }

    /// 追加一条图片消息段（支持 HTTP(S) URL、`base64://...` 或平台私有句柄）。
    #[must_use]
    pub fn image(mut self, source: impl Into<String>) -> Self {
        self.segments.push(BuiltSegment::Image(source.into()));
        self
    }

    /// 追加一条文件消息段。
    #[must_use]
    pub fn file(mut self, name: impl Into<String>, source: impl Into<String>) -> Self {
        self.segments.push(BuiltSegment::File {
            name: name.into(),
            source: source.into(),
        });
        self
    }

    /// 追加一条引用（回复）消息段（仅含被引用消息 ID 与正文）。
    #[must_use]
    pub fn reply(mut self, message_id: impl Into<String>, text: impl Into<String>) -> Self {
        self.segments.push(BuiltSegment::Reply(ReplySnapshot {
            message_id: message_id.into(),
            text: Some(text.into()),
            sender_id: None,
            images: Vec::new(),
        }));
        self
    }

    /// 追加一条完整的跨平台引用消息快照（可携带原发送者与被引用图片）。
    #[must_use]
    pub fn reply_snapshot(mut self, snapshot: ReplySnapshot) -> Self {
        self.segments.push(BuiltSegment::Reply(snapshot));
        self
    }

    /// 附带与当前平台和身份一致的强类型 `DomainEvent`（用于测试 `Sender::require_identity` 等能力）。
    #[must_use]
    pub fn with_domain(mut self) -> Self {
        self.include_domain = true;
        self
    }

    /// 构建底层运行时 JSON 值（不包含 `DomainEvent` 包装）。
    #[must_use]
    pub fn build_json(&self) -> Value {
        let is_onebot = self.platform.eq_ignore_ascii_case("onebot");
        let id_value = |raw: &str| -> Value {
            if is_onebot && let Ok(num) = raw.parse::<i64>() {
                json!(num)
            } else {
                json!(raw)
            }
        };

        let mut json_segments = Vec::new();
        for seg in &self.segments {
            match seg {
                BuiltSegment::Mention(uid) => {
                    json_segments.push(json!({ "type": "at", "data": { "qq": uid } }));
                }
                BuiltSegment::Image(source) => {
                    if source.starts_with("http://") || source.starts_with("https://") {
                        json_segments.push(json!({
                            "type": "image",
                            "data": { "url": source, "file": source }
                        }));
                    } else {
                        json_segments.push(json!({
                            "type": "image",
                            "data": { "file": source }
                        }));
                    }
                }
                BuiltSegment::File { name, source } => {
                    json_segments.push(json!({
                        "type": "file",
                        "data": { "name": name, "file": source }
                    }));
                }
                BuiltSegment::Reply(snapshot) => {
                    let images: Vec<&str> = snapshot.image_sources();
                    let mut data = serde_json::Map::new();
                    data.insert("id".into(), json!(snapshot.message_id));
                    if let Some(text) = &snapshot.text {
                        data.insert("text".into(), json!(text));
                    }
                    if let Some(sender_id) = &snapshot.sender_id {
                        data.insert("sender_id".into(), json!(sender_id));
                    }
                    if !images.is_empty() {
                        data.insert("images".into(), json!(images));
                    }
                    json_segments.push(json!({ "type": "reply", "data": Value::Object(data) }));
                }
            }
        }
        if !self.text.is_empty() {
            json_segments.push(json!({ "type": "text", "data": { "text": self.text } }));
        }

        let mut sender = serde_json::Map::new();
        sender.insert("user_id".into(), id_value(&self.user_id));
        sender.insert("nickname".into(), json!(self.sender_name));
        sender.insert("role".into(), json!(self.sender_role));
        if let Some(card) = &self.sender_card {
            sender.insert("card".into(), json!(card));
        }

        let mut root = serde_json::Map::new();
        root.insert("platform".into(), json!(self.platform));
        root.insert("post_type".into(), json!("message"));
        root.insert("self_id".into(), id_value(&self.bot_self_id));
        root.insert("user_id".into(), id_value(&self.user_id));
        root.insert("message_id".into(), id_value(&self.message_id));
        root.insert("raw_message".into(), json!(self.text));
        root.insert("message".into(), Value::Array(json_segments));
        root.insert("sender".into(), Value::Object(sender));
        root.insert(
            "route".into(),
            json!({
                "platform": self.platform,
                "instance_id": self.instance_id,
                "bot_self_id": self.bot_self_id,
            }),
        );

        match &self.chat {
            ChatKind::Group { group_id } => {
                root.insert("message_type".into(), json!("group"));
                root.insert("sub_type".into(), json!("normal"));
                root.insert("group_id".into(), id_value(group_id));
            }
            ChatKind::Private => {
                root.insert("message_type".into(), json!("private"));
                root.insert("sub_type".into(), json!("friend"));
            }
            ChatKind::Channel {
                guild_id,
                channel_id,
            } => {
                root.insert("message_type".into(), json!("channel"));
                root.insert("sub_type".into(), json!("normal"));
                root.insert("guild_id".into(), json!(guild_id));
                root.insert("channel_id".into(), json!(channel_id));
            }
        }

        Value::Object(root)
    }

    /// 构建完整的 [`TestEvent`]（若启用 `.with_domain()` 会同步构建强类型 `DomainEvent`）。
    #[must_use]
    pub fn build(self) -> TestEvent {
        let raw = self.build_json();
        let domain = self
            .include_domain
            .then(|| self.build_domain_event(&raw))
            .flatten();
        TestEvent {
            raw,
            domain,
            locale: self.locale,
        }
    }

    fn build_domain_event(&self, raw: &Value) -> Option<DomainEvent> {
        let platform = match self.platform.to_ascii_lowercase().as_str() {
            "onebot" | "onebot v11" => Platform::OneBot,
            "telegram" => Platform::Telegram,
            "discord" => Platform::Discord,
            "feishu" => Platform::Feishu,
            "qq" | "qq_official" => Platform::QqOfficial,
            other => Platform::Other(other.to_owned()),
        };
        let (bot_scheme, user_scheme, scope) = match &platform {
            Platform::OneBot => (IdentityScheme::Native, IdentityScheme::Native, None),
            Platform::Telegram => (IdentityScheme::Numeric, IdentityScheme::Numeric, None),
            Platform::Discord => (IdentityScheme::Snowflake, IdentityScheme::Snowflake, None),
            Platform::Feishu => (
                IdentityScheme::AppId,
                IdentityScheme::OpenId,
                Some(self.bot_self_id.as_str()),
            ),
            Platform::QqOfficial => (
                IdentityScheme::AppId,
                IdentityScheme::OpenId,
                Some(self.bot_self_id.as_str()),
            ),
            Platform::Other(_) | _ => (IdentityScheme::Native, IdentityScheme::Native, None),
        };

        let bot_account = IdentityRef::new(
            platform.clone(),
            IdentityKind::Bot,
            bot_scheme,
            self.bot_self_id.as_str(),
            None::<&str>,
        )
        .ok()?;
        let bot = BotIdentity::new(self.instance_id.as_str(), bot_account, None).ok()?;
        let actor = IdentityRef::new(
            platform.clone(),
            IdentityKind::User,
            user_scheme.clone(),
            self.user_id.as_str(),
            scope,
        )
        .ok()?;
        let conversation = match &self.chat {
            ChatKind::Group { group_id } => {
                let group = IdentityRef::new(
                    platform,
                    IdentityKind::Group,
                    user_scheme,
                    group_id.as_str(),
                    scope,
                )
                .ok()?;
                ConversationRef::group(group).ok()?
            }
            ChatKind::Private => ConversationRef::direct(actor.clone(), None).ok()?,
            ChatKind::Channel {
                guild_id,
                channel_id,
            } => {
                let channel = IdentityRef::new(
                    platform.clone(),
                    IdentityKind::Channel,
                    user_scheme.clone(),
                    channel_id.as_str(),
                    scope,
                )
                .ok()?;
                let parent = IdentityRef::new(
                    platform,
                    IdentityKind::Group,
                    user_scheme,
                    guild_id.as_str(),
                    scope,
                )
                .ok()?;
                ConversationRef::channel(channel, Some(parent)).ok()?
            }
        };

        let mut domain_segments = Vec::new();
        for seg in &self.segments {
            match seg {
                BuiltSegment::Mention(user_id) => {
                    domain_segments.push(DomainSegment::At {
                        user_id: user_id.clone(),
                    });
                }
                BuiltSegment::Image(source) => {
                    domain_segments.push(DomainSegment::Image {
                        source: nuono_plugin::domain::FileSource::from_wire(source),
                        id: None,
                    });
                }
                BuiltSegment::File { name, source } => {
                    domain_segments.push(DomainSegment::File {
                        name: name.clone(),
                        source: nuono_plugin::domain::FileSource::from_wire(source),
                    });
                }
                BuiltSegment::Reply(snapshot) => {
                    domain_segments.push(DomainSegment::Reply {
                        message_id: snapshot.message_id.clone(),
                        text: snapshot.text.clone(),
                        sender_id: snapshot.sender_id.clone(),
                        images: snapshot.images.clone(),
                    });
                }
            }
        }
        if !self.text.is_empty() {
            domain_segments.push(DomainSegment::Text {
                text: self.text.clone(),
            });
        }

        let timestamp = "2026-01-01T00:00:00Z".parse().ok()?;
        let message = DomainMessage::new(
            self.message_id.as_str(),
            domain_segments,
            actor.clone(),
            raw.clone(),
        )
        .ok()?;
        DomainEvent::new(
            format!("test-event-{}", self.message_id),
            timestamp,
            timestamp,
            bot,
            Some(actor),
            Some(conversation),
            DomainEventKind::Message(message),
            raw.clone(),
        )
        .ok()
    }
}
