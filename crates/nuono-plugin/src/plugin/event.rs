use super::PluginResponse;
use crate::core::RuntimeBotRoute;
use serde_json::Value;

/// 类型安全的事件包装器
///
/// 封装 `&serde_json::Value`，提供类型安全的访问方法和便捷的回复方法。
///
/// # 示例
///
/// ```rust
/// use nuono_plugin::prelude::*;
///
/// struct PingLifecycle;
///
/// #[async_trait]
/// impl MountedLifecycle for PingLifecycle {
///     async fn on_event(&self, event: &Event) -> NuonoResult<PluginResponse> {
///         match event.command_text() {
///             "ping" => Ok(event.reply_text("pong!")),
///             "help" => Ok(event.reply_text("帮助信息...")),
///             _ => Ok(PluginResponse::Continue),
///         }
///     }
/// }
/// # let raw = nuono_plugin::serde_json::json!({
/// #     "post_type": "message", "message_type": "private",
/// #     "user_id": 42, "raw_message": "demo ping"
/// # });
/// # let event = Event::new(&raw).with_command_context("demo", "ping");
/// # let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
/// # let response = runtime.block_on(PingLifecycle.on_event(&event)).unwrap();
/// # let PluginResponse::Reply(reply) = response else { panic!("应回复 pong"); };
/// # assert_eq!(reply["params"]["user_id"], 42);
/// # assert_eq!(reply["params"]["message"][0]["data"]["text"], "pong!");
/// # assert_eq!(event.text(), "demo ping");
/// ```
#[derive(Debug)]
pub struct Event<'a> {
    inner: &'a Value,
    domain: Option<&'a crate::domain::DomainEvent>,
    command_text: Option<&'a str>,
    command_prefix: &'a str,
    locale: crate::LocaleContext,
}

impl<'a> Event<'a> {
    /// 从 `&Value` 创建 Event wrapper
    pub fn new(value: &'a Value) -> Self {
        Self {
            inner: value,
            domain: None,
            command_text: None,
            command_prefix: "",
            locale: crate::LocaleContext::default(),
        }
    }

    pub fn with_domain(value: &'a Value, domain: Option<&'a crate::domain::DomainEvent>) -> Self {
        Self {
            inner: value,
            domain,
            command_text: None,
            command_prefix: "",
            locale: crate::LocaleContext::default(),
        }
    }
    pub fn domain_event(&self) -> Option<&'a crate::domain::DomainEvent> {
        self.domain
    }

    /// 此消息的不可变语言快照。手动创建的事件默认使用中文。
    pub fn locale(&self) -> crate::Locale {
        self.locale.locale
    }

    pub fn locale_context(&self) -> crate::LocaleContext {
        self.locale
    }

    /// 为事件附加宿主已解析的语言上下文快照（不会修改底层原始 JSON 或路由信息）。
    pub fn with_locale_context(mut self, locale: crate::LocaleContext) -> Self {
        self.locale = locale;
        self
    }

    /// 提取当前发言用户的完整原生身份语言偏好作用域（绝不根据昵称/显示名拼凑身份）。
    pub fn user_locale_scope(&self) -> crate::NuonoResult<Option<crate::LocaleScope>> {
        let Some(domain) = self.native_domain_event()? else {
            return Ok(None);
        };
        domain
            .actor
            .as_ref()
            .map(|actor| crate::LocaleScope::user(domain.bot.clone(), actor.clone()))
            .transpose()
    }

    /// 提取当前会话（群聊/频道/私聊会话）的语言偏好作用域；可在保存后台推送目标时一并保存，并在实际发送前重新查询最新语言偏好。
    pub fn conversation_locale_scope(&self) -> crate::NuonoResult<Option<crate::LocaleScope>> {
        let Some(domain) = self.native_domain_event()? else {
            return Ok(None);
        };
        domain
            .conversation
            .as_ref()
            .map(|conversation| {
                crate::LocaleScope::conversation(domain.bot.clone(), conversation.clone())
            })
            .transpose()
    }

    /// 提取供后台异步投递使用的语言偏好作用域：私聊目标使用接收方个人的语言偏好，
    /// 群聊或频道则使用群组/频道级语言偏好（不随当时操作订阅的个人而变）。
    /// 建议与 `RuntimeMessageTarget` 分开独立存储，以确保订阅目标的唯一键保持稳定。
    ///
    /// # Errors
    /// 若领域事件反序列化失败或无法从事件会话构建有效的语言作用域，则返回错误。
    pub fn delivery_locale_scope(&self) -> crate::NuonoResult<Option<crate::LocaleScope>> {
        let Some(domain) = self.native_domain_event()? else {
            return Ok(None);
        };
        match domain.conversation.as_ref() {
            Some(crate::domain::ConversationRef::Direct { participant, .. }) => Ok(Some(
                crate::LocaleScope::user(domain.bot.clone(), participant.clone())?,
            )),
            Some(conversation) => Ok(Some(crate::LocaleScope::conversation(
                domain.bot.clone(),
                conversation.clone(),
            )?)),
            None => Ok(None),
        }
    }

    /// 获取底层的完整 runtime JSON Value
    pub fn raw(&self) -> &'a Value {
        self.inner
    }

    /// 获取原平台适配器保留的原始事件负载。
    pub fn raw_event(&self) -> Option<&'a Value> {
        self.inner.get("raw")
    }

    /// 获取平台名。
    pub fn platform(&self) -> &str {
        self.inner
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// 获取可用于主动调用的精确字符串 runtime route。
    pub fn route(&self) -> Option<RuntimeBotRoute> {
        self.inner
            .get("route")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
    }

    /// 取得当前会话的主动推送目标，保存后可在定时任务中使用。
    /// 缺少路由、会话类型或原生 ID 时返回错误，不默认发送到私聊。
    ///
    /// # Errors
    /// 若事件缺少机器人路由、无法识别可推送的会话类型、缺少目标 ID 或校验不通过，则返回错误。
    pub fn message_target(&self) -> crate::NuonoResult<crate::RuntimeMessageTarget> {
        let route = self
            .route()
            .ok_or_else(|| crate::error::NuonoError::Validation("事件缺少机器人路由".into()))?;
        let required = |key| {
            exact_string(self.inner.get(key))
                .ok_or_else(|| crate::error::NuonoError::Validation(format!("事件缺少 {key}")))
        };
        let target = match self.inner.get("message_type").and_then(Value::as_str) {
            Some("private") => crate::RuntimeMessageTarget::private(route, required("user_id")?),
            Some("group") => crate::RuntimeMessageTarget::group(route, required("group_id")?),
            Some("channel") => crate::RuntimeMessageTarget::channel(
                route,
                required("channel_id")?,
                exact_string(self.inner.get("guild_id")).or_else(|| self.group_id_str()),
            ),
            _ => {
                return Err(crate::error::NuonoError::Validation(
                    "此事件没有可推送的消息会话".into(),
                ));
            }
        };
        target.validate()?;
        Ok(target)
    }

    /// 生成稳定的机器人多平台多实例隔离作用域，避免不同平台或实例的用户/群 ID 互相串号。
    ///
    /// 优先使用精确路由 `{platform}:{instance_id}:{bot_self_id}`；
    /// 缺少路由时按平台名与机器人自身 ID 回退。
    #[must_use]
    pub fn bot_scope(&self) -> String {
        if let Some(route) = self.route() {
            let platform = route.platform.trim();
            let instance = route.instance_id.trim();
            let bot_id = route.bot_self_id.trim();
            if !platform.is_empty() || !instance.is_empty() || !bot_id.is_empty() {
                return format!("{platform}:{instance}:{bot_id}");
            }
        }
        let platform = self.platform().trim();
        let self_id = self
            .bot_self_id()
            .filter(|id| {
                let trimmed = id.trim();
                !trimmed.is_empty() && trimmed != "0"
            })
            .unwrap_or_else(|| {
                let numeric = self.self_id();
                if numeric > 0 {
                    numeric.to_string()
                } else {
                    "default".to_owned()
                }
            });
        if platform.is_empty() {
            format!("default:{self_id}")
        } else {
            format!("{platform}:{self_id}")
        }
    }

    /// 获取原生字符串机器人 ID，保留旧 `self_id()` 数字访问器不变。
    pub fn bot_self_id(&self) -> Option<String> {
        self.inner
            .get("route")
            .and_then(|route| exact_string(route.get("bot_self_id")))
            .or_else(|| exact_string(self.inner.get("self_id")))
    }

    /// 获取原生字符串用户 ID，保留旧 `user_id()` 数字访问器不变。
    pub fn user_id_str(&self) -> Option<String> {
        exact_string(self.inner.get("user_id"))
    }

    /// 获取原生字符串群组 ID，保留旧 `group_id()` 数字访问器不变。
    pub fn group_id_str(&self) -> Option<String> {
        exact_string(self.inner.get("group_id"))
    }

    /// 获取原生字符串消息 ID，保留旧 `message_id()` 数字访问器不变。
    pub fn message_id_str(&self) -> Option<String> {
        exact_string(self.inner.get("message_id"))
    }

    /// 返回强类型通知事件分类（仅当本事件携带领域层 `Notice` 时有值）。
    pub fn notice_kind(&self) -> Option<&'a nuono_domain::NoticeKind> {
        self.domain.and_then(nuono_domain::DomainEvent::notice)
    }

    /// 返回事件操作人（如发言者、管理员、戳人者）的完整跨平台身份引用。
    pub fn actor_identity(&self) -> Option<&'a nuono_domain::IdentityRef> {
        self.domain.and_then(|event| event.actor.as_ref())
    }

    /// 返回事件被操作对象（如进群/退群成员、被戳者或机器人自身）的完整跨平台身份引用。
    pub fn target_identity(&self) -> Option<&'a nuono_domain::IdentityRef> {
        self.domain.and_then(|event| event.target.as_ref())
    }

    /// 返回事件所属会话（群聊/频道/私聊）的完整跨平台引用。
    pub fn conversation_ref(&self) -> Option<&'a nuono_domain::ConversationRef> {
        self.domain.and_then(|event| event.conversation.as_ref())
    }

    /// 获取通知事件中被操作对象的原生字符串 ID（优先读取领域层 `target`，回退运行时 JSON `target_id`）。
    pub fn target_id_str(&self) -> Option<String> {
        self.target_identity()
            .map(|id| id.value().as_str().to_owned())
            .or_else(|| exact_string(self.inner.get("target_id")))
    }

    /// 获取通知事件中操作人的原生字符串 ID（优先读取领域层 `actor`，回退运行时 JSON `operator_id`）。
    pub fn operator_id_str(&self) -> Option<String> {
        self.actor_identity()
            .map(|id| id.value().as_str().to_owned())
            .or_else(|| exact_string(self.inner.get("operator_id")))
    }

    /// 获取消息文本内容
    pub fn text(&self) -> &'a str {
        self.inner
            .get("raw_message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    /// 判断本条消息是否显式 `@` 了当前机器人。
    ///
    /// 依次检查 QQ 官方 `group_at_message_create` 子类型、领域事件 `MessageSegment::At`、
    /// 运行时消息段中的 `at` 段，以及 OneBot `raw_message` 里的 `[CQ:at,qq=...]`；
    /// 不会把群里手打的纯文本 `@机器人ID` 误判为真实提及。
    pub fn is_at_me(&self) -> bool {
        let post_type = self.post_type();
        if !post_type.is_empty() && post_type != "message" {
            return false;
        }
        if self
            .sub_type()
            .eq_ignore_ascii_case("group_at_message_create")
        {
            return true;
        }
        let bot_ids = self.bot_identity_ids();
        if bot_ids.is_empty() {
            return false;
        }
        if let Some(domain) = self.domain
            && let nuono_domain::DomainEventKind::Message(msg) = &domain.kind
            && msg.segments.iter().any(|segment| {
                matches!(
                    segment,
                    nuono_domain::MessageSegment::At { user_id }
                        if bot_ids.iter().any(|id| id == user_id)
                )
            })
        {
            return true;
        }
        if let Some(segments) = self.message().and_then(Value::as_array)
            && segments.iter().any(|segment| {
                segment.get("type").and_then(Value::as_str) == Some("at")
                    && exact_string(segment.get("data").and_then(|data| data.get("qq")))
                        .is_some_and(|qq| bot_ids.iter().any(|id| id == &qq))
            })
        {
            return true;
        }
        contains_cq_at_bot(self.text(), &bot_ids)
    }

    /// 判断本条消息是否指向当前机器人（私聊消息，或群/频道里显式 `@` 了机器人）。
    pub fn is_to_me(&self) -> bool {
        self.is_private() || self.is_at_me()
    }

    /// 返回剥离句首 `@机器人` 标记及紧随空白后的正文切片，供指令路由与前缀匹配使用。
    ///
    /// 仅当 [`Self::is_at_me`] 为真时才执行剥离，避免把普通文本里手打的 `@ID` 误当成真实提及；
    /// 原始 `text()` 与消息段保持不变。
    pub fn text_without_leading_bot_mention(&self) -> &'a str {
        let raw = self.text();
        if !self.is_at_me() {
            return raw;
        }
        let bot_ids = self.bot_identity_ids();
        let mut current = raw;
        let mut stripped = false;
        loop {
            let trimmed = current.trim_start();
            let next = strip_leading_cq_bot_mention(trimmed, &bot_ids)
                .or_else(|| strip_leading_angle_bot_mention(trimmed, &bot_ids))
                .or_else(|| strip_leading_plain_at_bot_mention(trimmed, &bot_ids));
            match next {
                Some(rest) => {
                    stripped = true;
                    current = rest;
                }
                None => break,
            }
        }
        if stripped {
            current.trim_start()
        } else if self
            .sub_type()
            .eq_ignore_ascii_case("group_at_message_create")
        {
            // QQ 官方群 @ 机器人事件常已提前移除 @ 片段但保留句首空格，这里一并去掉便于直接命中指令。
            raw.trim_start()
        } else {
            raw
        }
    }

    /// 返回用于指令路由与前缀匹配的正文切片。
    ///
    /// 在剥离句首真实 `@机器人` 标记的同时，也会剥离结构化消息段里实际出现在首个正文之前的前导
    /// 图片、回复、文件、音视频与转发占位符（兼容统一投影占位符与 OneBot CQ 码），从而支持
    /// “先贴图再写指令”或“回复消息加指令”的图文混排写法；纯文本手打的 `[图片]` 不会被误剥离，
    /// 原始 `text()` 与消息段保持不变。
    pub fn command_route_text(&self) -> &'a str {
        let post_type = self.post_type();
        if !post_type.is_empty() && post_type != "message" {
            return self.text();
        }
        let raw = self.text();
        let is_at_me = self.is_at_me();
        if !is_at_me && !raw.trim_start().starts_with('[') {
            return raw;
        }
        let bot_ids = if is_at_me {
            self.bot_identity_ids()
        } else {
            Vec::new()
        };
        let (has_structured_segments, mut attachments) = self.leading_attachment_counts(&bot_ids);

        let mut current = raw;
        let mut stripped = false;
        let mut stripped_reply = false;
        loop {
            let trimmed = current.trim_start();
            let next = if is_at_me {
                strip_leading_cq_bot_mention(trimmed, &bot_ids)
                    .or_else(|| strip_leading_angle_bot_mention(trimmed, &bot_ids))
                    .or_else(|| strip_leading_plain_at_bot_mention(trimmed, &bot_ids))
            } else {
                None
            }
            .or_else(|| {
                if stripped_reply {
                    strip_leading_reply_auto_mention(
                        trimmed,
                        has_structured_segments,
                        &mut attachments,
                    )
                } else {
                    None
                }
            })
            .or_else(|| {
                let before_reply = attachments.reply;
                let rest = strip_leading_attachment_placeholder(
                    trimmed,
                    has_structured_segments,
                    &mut attachments,
                )?;
                if attachments.reply < before_reply
                    || (!has_structured_segments
                        && strip_leading_cq_segment(trimmed, "reply").is_some())
                {
                    stripped_reply = true;
                }
                Some(rest)
            });

            match next {
                Some(rest) => {
                    stripped = true;
                    current = rest;
                }
                None => break,
            }
        }

        if stripped {
            current.trim_start()
        } else if is_at_me
            && self
                .sub_type()
                .eq_ignore_ascii_case("group_at_message_create")
        {
            raw.trim_start()
        } else {
            raw
        }
    }

    /// 统计结构化消息段中出现在首个非空文本段之前的真实媒体/回复段数量。
    ///
    /// 返回 `(是否存在结构化消息段, 各类前导段计数)`：存在结构化段时严格按真实段数扣减，
    /// 防止手打 `[图片]` 伪造前导媒体；仅在缺少结构化段（纯 OneBot CQ 码报文）时允许剥离
    /// 协议级 `[CQ:...]` 媒体/回复标签。
    fn leading_attachment_counts(&self, bot_ids: &[String]) -> (bool, LeadingAttachmentCounts) {
        let mut counts = LeadingAttachmentCounts::default();
        if let Some(domain) = self.domain
            && let nuono_domain::DomainEventKind::Message(msg) = &domain.kind
        {
            for segment in &msg.segments {
                match segment {
                    nuono_domain::MessageSegment::Text { text } if text.trim().is_empty() => {
                        continue;
                    }
                    nuono_domain::MessageSegment::At { user_id }
                        if bot_ids.iter().any(|id| id == user_id) =>
                    {
                        continue;
                    }
                    nuono_domain::MessageSegment::At { user_id }
                        if counts.reply > 0 && counts.reply_at_ids.is_empty() =>
                    {
                        // QQ 等客户端回复他人消息时会自动在 reply 后附加一个 @被回复者，仅在路由层跳过该自动提及。
                        counts.reply_at_ids.push(user_id.clone());
                    }
                    nuono_domain::MessageSegment::Image { .. } => counts.image += 1,
                    nuono_domain::MessageSegment::Reply { .. } => counts.reply += 1,
                    nuono_domain::MessageSegment::File { .. } => counts.file += 1,
                    nuono_domain::MessageSegment::Video { .. } => counts.video += 1,
                    nuono_domain::MessageSegment::Record { .. } => counts.record += 1,
                    nuono_domain::MessageSegment::Node { .. } => counts.forward += 1,
                    _ => break,
                }
            }
            return (true, counts);
        }

        if let Some(segments) = self.message().and_then(Value::as_array) {
            for segment in segments {
                match segment.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = segment
                            .get("data")
                            .and_then(|data| data.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if text.trim().is_empty() {
                            continue;
                        }
                        break;
                    }
                    Some("at")
                        if exact_string(segment.get("data").and_then(|data| data.get("qq")))
                            .is_some_and(|qq| bot_ids.iter().any(|id| id == &qq)) =>
                    {
                        continue;
                    }
                    Some("at") if counts.reply > 0 && counts.reply_at_ids.is_empty() => {
                        if let Some(data) = segment.get("data") {
                            if let Some(qq) = exact_string(data.get("qq")) {
                                counts.reply_at_ids.push(qq);
                            }
                            if let Some(name) = data
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                            {
                                counts.reply_at_ids.push(name.to_owned());
                            }
                        }
                    }
                    Some("image") => counts.image += 1,
                    Some("reply") => counts.reply += 1,
                    Some("file") => counts.file += 1,
                    Some("video") => counts.video += 1,
                    Some("record") => counts.record += 1,
                    Some("forward" | "node") => counts.forward += 1,
                    _ => break,
                }
            }
            return (true, counts);
        }

        (false, counts)
    }

    /// 收集本事件上可用于识别机器人自身的全部原生标识（领域账号 ID、路由 bot_self_id、数字 self_id
    /// 及 QQ 官方原始 mentions 中 `is_you: true` 携带的群内 member_openid / id）。
    fn bot_identity_ids(&self) -> Vec<String> {
        let mut ids = Vec::with_capacity(4);
        let mut push_unique = |candidate: String| {
            if !candidate.is_empty() && candidate != "0" && !ids.contains(&candidate) {
                ids.push(candidate);
            }
        };
        if let Some(domain) = self.domain {
            push_unique(domain.bot.account_id.value().as_str().to_owned());
        }
        if let Some(route_id) = self
            .inner
            .get("route")
            .and_then(|route| exact_string(route.get("bot_self_id")))
        {
            push_unique(route_id);
        }
        if let Some(self_id) = exact_string(self.inner.get("self_id")) {
            push_unique(self_id);
        }
        let raw_sources = [
            self.domain
                .and_then(nuono_domain::DomainEvent::message)
                .map(|message| &message.raw),
            self.raw_event(),
        ];
        for raw in raw_sources.into_iter().flatten() {
            if let Some(mentions) = raw.get("mentions").and_then(Value::as_array) {
                for item in mentions {
                    if item.get("is_you").and_then(Value::as_bool).unwrap_or(false) {
                        for key in ["member_openid", "user_openid", "id"] {
                            if let Some(alias) = exact_string(item.get(key)) {
                                push_unique(alias);
                            }
                        }
                    }
                }
            }
        }
        ids
    }

    /// 宿主已移除插件入口前缀的正文。原始文本、事件与附件保持不变。
    /// 手动构造的事件或等待回复未附路由时返回原始文本。
    pub fn command_text(&self) -> &str {
        self.command_text.unwrap_or_else(|| self.text())
    }

    /// 本条消息已识别的插件前缀；普通消息和等待回复为空。
    pub fn command_prefix(&self) -> &str {
        self.command_prefix
    }

    /// 为事件附加消息路由上下文，不改写原始 JSON。
    pub fn with_command_context(mut self, prefix: &'a str, text: &'a str) -> Self {
        self.command_prefix = prefix;
        self.command_text = Some(text);
        self
    }

    /// 附加无前缀正文，适用于构造独立的处理器测试事件。
    pub fn with_command_text(self, text: &'a str) -> Self {
        self.with_command_context("", text)
    }

    /// 获取发送者 user_id
    pub fn user_id(&self) -> i64 {
        self.inner
            .get("user_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    }

    /// 获取群号（私聊时返回 None）
    pub fn group_id(&self) -> Option<i64> {
        self.inner.get("group_id").and_then(|v| v.as_i64())
    }

    /// 获取机器人自身 ID
    pub fn self_id(&self) -> i64 {
        self.inner
            .get("self_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    }

    /// 获取消息类型 ("group" / "private")
    pub fn message_type(&self) -> &str {
        self.inner
            .get("message_type")
            .and_then(|v| v.as_str())
            .unwrap_or("private")
    }

    /// 获取消息 ID
    pub fn message_id(&self) -> i64 {
        self.inner
            .get("message_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    }

    /// 是否为群消息
    pub fn is_group(&self) -> bool {
        self.message_type() == "group"
    }

    /// 是否为私聊消息
    pub fn is_private(&self) -> bool {
        self.message_type() == "private"
    }

    /// 获取事件类型 ("message" / "notice" / "request" / "meta_event")
    pub fn post_type(&self) -> &str {
        self.inner
            .get("post_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    /// notice 事件的种类，如 `poke`、`group_increase`、`essence`、`group_msg_emoji_like`。
    /// 仅 `post_type() == "notice"` 时有值。
    ///
    /// 注意 OneBot v11 把戳一戳包在 `notice_type == "notify"` 里、细分靠 `sub_type`，
    /// 匹配时两个字段要一起看。
    pub fn notice_type(&self) -> Option<&str> {
        self.inner.get("notice_type").and_then(Value::as_str)
    }

    /// request 事件的种类：`friend`（好友申请）或 `group`（加群申请/邀请）。
    /// 仅 `post_type() == "request"` 时有值。
    pub fn request_type(&self) -> Option<&str> {
        self.inner.get("request_type").and_then(Value::as_str)
    }

    /// meta 事件的种类：`lifecycle` 或 `heartbeat`。
    pub fn meta_event_type(&self) -> Option<&str> {
        self.inner.get("meta_event_type").and_then(Value::as_str)
    }

    /// 事件子类型。语义随 `post_type` 变化：message 的 normal/anonymous，
    /// notice 的 poke/essence 等，request 的 add/invite。
    pub fn sub_type(&self) -> &str {
        self.inner
            .get("sub_type")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// 获取发送者角色 ("owner" / "admin" / "member")
    pub fn sender_role(&self) -> &str {
        self.inner
            .get("sender")
            .and_then(|s| s.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("member")
    }

    /// 获取发送者昵称
    pub fn sender_nick(&self) -> &str {
        self.inner
            .get("sender")
            .and_then(|s| s.get("nickname"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    /// 获取发送者群名片（未设置或仅空白时返回 `None`）。
    #[must_use]
    pub fn sender_card(&self) -> Option<&str> {
        self.inner
            .get("sender")
            .and_then(|s| s.get("card"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|card| !card.is_empty())
    }

    /// 获取发送者面向用户展示的名称：优先群名片，其次昵称，均缺失时回退原生用户 ID。
    #[must_use]
    pub fn sender_display_name(&self) -> String {
        if let Some(card) = self.sender_card() {
            return card.to_owned();
        }
        let nick = self.sender_nick().trim();
        if !nick.is_empty() {
            return nick.to_owned();
        }
        if let Some(actor) = self.actor_identity() {
            return actor.value().as_str().to_owned();
        }
        self.user_id_str().unwrap_or_default()
    }

    /// 获取完整的 sender 对象
    pub fn sender(&self) -> Option<&Value> {
        self.inner.get("sender")
    }

    /// 获取原始消息段列表
    pub fn message(&self) -> Option<&Value> {
        self.inner.get("message")
    }

    /// 回复富消息：文本、单个消息段或消息段数组（`&str`/`String`/
    /// `MessageSegment`/`Vec<MessageSegment>` 均可 `into`），自动识别群聊/私聊。
    ///
    /// 这是 `reply_text` / `reply_image` 的通用形式，多段消息（图文混排）用它。
    pub fn reply(&self, message: impl Into<crate::api::bot::SendableMessage>) -> PluginResponse {
        let PluginResponse::Reply(mut action) = PluginResponse::text(self.inner, "") else {
            unreachable!("text reply constructs a reply action")
        };
        action["params"]["message"] = message.into().to_json();
        PluginResponse::Reply(action)
    }

    /// 回复纯文本消息（自动识别群聊/私聊）
    pub fn reply_text(&self, msg: impl Into<String>) -> PluginResponse {
        PluginResponse::text(self.inner, msg)
    }

    /// 回复 @某人 + 文本（仅群聊有效，私聊降级为普通文本）
    pub fn reply_at(&self, msg: impl Into<String>) -> PluginResponse {
        PluginResponse::at_text(self.inner, msg)
    }

    /// 回复图片
    pub fn reply_image(&self, file_url: impl Into<String>) -> PluginResponse {
        PluginResponse::image(self.inner, file_url)
    }

    /// 发送 OneBot action（如 set_group_ban 等）
    pub fn action(&self, action: &str, params: Value) -> PluginResponse {
        PluginResponse::action(action, params)
    }

    /// 禁言用户（单位：秒）
    pub fn ban_user(&self, user_id: i64, duration_secs: i32) -> Option<PluginResponse> {
        self.group_id().map(|gid| {
            PluginResponse::action(
                "set_group_ban",
                serde_json::json!({
                    "group_id": gid,
                    "user_id": user_id,
                    "duration": duration_secs
                }),
            )
        })
    }

    /// 解除禁言
    pub fn unban_user(&self, user_id: i64) -> Option<PluginResponse> {
        self.ban_user(user_id, 0)
    }

    /// 踢出用户
    pub fn kick_user(&self, user_id: i64, reject: bool) -> Option<PluginResponse> {
        self.group_id().map(|gid| {
            PluginResponse::action(
                "set_group_kick",
                serde_json::json!({
                    "group_id": gid,
                    "user_id": user_id,
                    "reject_add_request": reject
                }),
            )
        })
    }
}

fn exact_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

/// 检查 OneBot 原始文本中是否包含指向当前机器人的 `[CQ:at,qq=...]`（兼容额外参数如 `name=...`）。
fn contains_cq_at_bot(text: &str, bot_ids: &[String]) -> bool {
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("[CQ:at,") {
        let start = cursor + rel;
        let Some(end_rel) = text[start..].find(']') else {
            break;
        };
        let end = start + end_rel;
        if cq_at_matches_bot(&text[start + 7..end], bot_ids) {
            return true;
        }
        cursor = end + 1;
    }
    false
}

fn cq_at_matches_bot(params: &str, bot_ids: &[String]) -> bool {
    for field in params.split(',') {
        if let Some(raw_qq) = field.strip_prefix("qq=") {
            let unescaped = raw_qq
                .replace("&#44;", ",")
                .replace("&#91;", "[")
                .replace("&#93;", "]")
                .replace("&amp;", "&");
            if bot_ids.iter().any(|id| id == &unescaped) {
                return true;
            }
        }
    }
    false
}

fn strip_leading_cq_bot_mention<'a>(text: &'a str, bot_ids: &[String]) -> Option<&'a str> {
    let rest = text.strip_prefix("[CQ:at,")?;
    let end = rest.find(']')?;
    cq_at_matches_bot(&rest[..end], bot_ids).then(|| &rest[end + 1..])
}

fn strip_leading_angle_bot_mention<'a>(text: &'a str, bot_ids: &[String]) -> Option<&'a str> {
    if let Some(rest) = text.strip_prefix("<@") {
        let end = rest.find('>')?;
        let raw_target = &rest[..end];
        let target = raw_target.strip_prefix('!').unwrap_or(raw_target);
        return bot_ids
            .iter()
            .any(|id| id == target)
            .then(|| &rest[end + 1..]);
    }
    if let Some(rest) = text.strip_prefix("<qqbot-at-user ") {
        let end = rest.find('>')?;
        let inner = &rest[..end];
        let id_start = inner.find("id=\"")?;
        let after = &inner[id_start + 4..];
        let id_end = after.find('"')?;
        let target = &after[..id_end];
        return bot_ids
            .iter()
            .any(|id| id == target)
            .then(|| &rest[end + 1..]);
    }
    None
}

fn strip_leading_plain_at_bot_mention<'a>(text: &'a str, bot_ids: &[String]) -> Option<&'a str> {
    let rest = text.strip_prefix('@')?;
    for id in bot_ids {
        if let Some(tail) = rest.strip_prefix(id.as_str())
            && (tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            return Some(tail);
        }
    }
    None
}

#[derive(Default)]
struct LeadingAttachmentCounts {
    image: usize,
    reply: usize,
    file: usize,
    video: usize,
    record: usize,
    forward: usize,
    /// 前导回复后紧跟的单个自动 `@被回复者` 标识（仅允许剥离一次，避免误吞正文中的 `@`）。
    reply_at_ids: Vec<String>,
    /// 纯 CQ 码报文（无结构化段）在剥离 `[CQ:reply,...]` 后是否已消耗过一次自动 `[CQ:at,...]`。
    cq_reply_at_consumed: bool,
}

fn strip_leading_reply_auto_mention<'a>(
    text: &'a str,
    has_structured_segments: bool,
    counts: &mut LeadingAttachmentCounts,
) -> Option<&'a str> {
    if !has_structured_segments {
        if counts.cq_reply_at_consumed {
            return None;
        }
        let rest = strip_leading_cq_segment(text, "at")?;
        counts.cq_reply_at_consumed = true;
        return Some(rest);
    }
    if counts.reply_at_ids.is_empty() {
        return None;
    }
    let rest = strip_leading_cq_bot_mention(text, &counts.reply_at_ids)
        .or_else(|| strip_leading_angle_bot_mention(text, &counts.reply_at_ids))
        .or_else(|| strip_leading_plain_at_bot_mention(text, &counts.reply_at_ids))?;
    counts.reply_at_ids.clear();
    Some(rest)
}

fn strip_leading_cq_segment<'a>(text: &'a str, kind: &str) -> Option<&'a str> {
    let rest = text.strip_prefix("[CQ:")?.strip_prefix(kind)?;
    if let Some(after) = rest.strip_prefix(']') {
        return Some(after);
    }
    let params = rest.strip_prefix(',')?;
    let end = params.find(']')?;
    Some(&params[end + 1..])
}

fn strip_leading_file_placeholder(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix("[文件]") {
        return Some(rest);
    }
    let rest = text.strip_prefix("[文件:")?;
    let end = rest.find(']')?;
    Some(&rest[end + 1..])
}

fn strip_leading_attachment_placeholder<'a>(
    text: &'a str,
    has_structured_segments: bool,
    counts: &mut LeadingAttachmentCounts,
) -> Option<&'a str> {
    if !text.starts_with('[') {
        return None;
    }

    if !has_structured_segments {
        for kind in ["image", "reply", "file", "video", "record", "forward"] {
            if let Some(rest) = strip_leading_cq_segment(text, kind) {
                return Some(rest);
            }
        }
        return None;
    }

    if counts.image > 0
        && let Some(rest) = text
            .strip_prefix("[图片]")
            .or_else(|| strip_leading_cq_segment(text, "image"))
    {
        counts.image -= 1;
        return Some(rest);
    }
    if counts.reply > 0
        && let Some(rest) = text
            .strip_prefix("[回复]")
            .or_else(|| strip_leading_cq_segment(text, "reply"))
    {
        counts.reply -= 1;
        return Some(rest);
    }
    if counts.file > 0
        && let Some(rest) =
            strip_leading_file_placeholder(text).or_else(|| strip_leading_cq_segment(text, "file"))
    {
        counts.file -= 1;
        return Some(rest);
    }
    if counts.video > 0
        && let Some(rest) = text
            .strip_prefix("[视频]")
            .or_else(|| strip_leading_cq_segment(text, "video"))
    {
        counts.video -= 1;
        return Some(rest);
    }
    if counts.record > 0
        && let Some(rest) = text
            .strip_prefix("[语音]")
            .or_else(|| strip_leading_cq_segment(text, "record"))
    {
        counts.record -= 1;
        return Some(rest);
    }
    if counts.forward > 0
        && let Some(rest) = text
            .strip_prefix("[转发消息]")
            .or_else(|| strip_leading_cq_segment(text, "forward"))
    {
        counts.forward -= 1;
        return Some(rest);
    }

    None
}

impl<'a> std::ops::Deref for Event<'a> {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        self.inner
    }
}

impl<'a> AsRef<Value> for Event<'a> {
    fn as_ref(&self) -> &Value {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::Event;
    use serde_json::json;
    #[test]
    fn rich_reply_preserves_native_group_private_and_channel_targets() {
        for (raw, key, id) in [
            (
                json!({"message_type":"group","group_id":"group-openid","user_id":"actor"}),
                "group_id",
                "group-openid",
            ),
            (
                json!({"message_type":"private","user_id":"0009007199254740999"}),
                "user_id",
                "0009007199254740999",
            ),
            (
                json!({"message_type":"channel","channel_id":"channel-id","guild_id":"guild-id","user_id":"actor"}),
                "channel_id",
                "channel-id",
            ),
        ] {
            let response = Event::new(&raw).reply(crate::api::MessageSegment::markdown("正文"));
            let super::PluginResponse::Reply(action) = response else {
                panic!("reply action")
            };
            assert_eq!(action["params"][key], id);
            assert!(action["params"]["message"].is_array());
        }
    }

    #[test]
    fn at_text_and_image_preserve_cross_platform_string_identities() {
        let group_event = json!({
            "message_type": "group",
            "group_id": "oc_feishu_group_1",
            "user_id": "ou_feishu_user_1"
        });
        let super::PluginResponse::Reply(at_action) =
            super::PluginResponse::at_text(&group_event, "你好")
        else {
            panic!("at_text 应返回 Reply 动作");
        };
        assert_eq!(at_action["params"]["message_type"], "group");
        assert_eq!(at_action["params"]["group_id"], "oc_feishu_group_1");
        assert_eq!(at_action["params"]["message"][0]["type"], "at");
        assert_eq!(
            at_action["params"]["message"][0]["data"]["qq"],
            "ou_feishu_user_1"
        );

        let super::PluginResponse::Reply(img_action) =
            super::PluginResponse::image(&group_event, "https://example.com/a.png")
        else {
            panic!("image 应返回 Reply 动作");
        };
        assert_eq!(img_action["params"]["message_type"], "group");
        assert_eq!(img_action["params"]["group_id"], "oc_feishu_group_1");
        assert_eq!(img_action["params"]["message"][0]["type"], "image");

        let private_event = json!({
            "message_type": "private",
            "user_id": "qq_openid_001"
        });
        let super::PluginResponse::Reply(private_img) =
            super::PluginResponse::image(&private_event, "base64://abc")
        else {
            panic!("私聊 image 应返回 Reply 动作");
        };
        assert_eq!(private_img["params"]["message_type"], "private");
        assert_eq!(private_img["params"]["user_id"], "qq_openid_001");
    }

    #[test]
    fn command_context_does_not_rewrite_raw_event_or_segments() {
        let raw = json!({"raw_message":"URL解析 AbC [图片]", "message":[
            {"type":"text", "data":{"text":"URL解析 AbC"}},
            {"type":"image", "data":{"file":"image-id"}}
        ]});
        let event = Event::new(&raw).with_command_context("url", "解析 AbC [图片]");
        assert_eq!(event.command_prefix(), "url");
        assert_eq!(event.command_text(), "解析 AbC [图片]");
        assert_eq!(event.text(), "URL解析 AbC [图片]");
        assert_eq!(event.raw(), &raw);
        assert_eq!(event.message(), Some(&raw["message"]));
        assert_eq!(Event::new(&raw).command_text(), event.text());
    }

    #[test]
    fn exposes_notice_request_and_sub_type_fields() {
        let poke = json!({
            "post_type": "notice",
            "notice_type": "notify",
            "sub_type": "poke",
            "target_id": 123,
            "user_id": 456
        });
        let event = Event::new(&poke);
        assert_eq!(event.post_type(), "notice");
        assert_eq!(event.notice_type(), Some("notify"));
        assert_eq!(event.sub_type(), "poke");
        assert_eq!(event.request_type(), None);

        let request = json!({
            "post_type": "request",
            "request_type": "group",
            "sub_type": "add",
            "flag": "abc"
        });
        let event = Event::new(&request);
        assert_eq!(event.request_type(), Some("group"));
        assert_eq!(event.sub_type(), "add");
        assert_eq!(event.notice_type(), None);

        let heartbeat = json!({"post_type": "meta_event", "meta_event_type": "heartbeat"});
        let event = Event::new(&heartbeat);
        assert_eq!(event.meta_event_type(), Some("heartbeat"));
        assert_eq!(event.sub_type(), "");
    }

    #[test]
    fn bot_self_id_string_accessor_preserves_numeric_runtime_ids() {
        let value = json!({
            "self_id": 123456789,
            "route": { "bot_self_id": 123456789 }
        });
        let event = Event::new(&value);
        assert_eq!(event.bot_self_id().as_deref(), Some("123456789"));
    }

    #[test]
    fn exposes_native_string_ids_route_platform_and_raw_event() {
        let value = json!({
            "platform": "discord",
            "self_id": 0,
            "user_id": "user-snowflake",
            "group_id": "channel-snowflake",
            "message_id": "message-snowflake",
            "raw": {"discord": true},
            "route": {
                "platform": "discord",
                "instance_id": "discord",
                "bot_self_id": "application-snowflake"
            }
        });
        let event = Event::new(&value);

        assert_eq!(event.platform(), "discord");
        assert_eq!(
            event.bot_self_id().as_deref(),
            Some("application-snowflake")
        );
        assert_eq!(event.user_id_str().as_deref(), Some("user-snowflake"));
        assert_eq!(event.group_id_str().as_deref(), Some("channel-snowflake"));
        assert_eq!(event.message_id_str().as_deref(), Some("message-snowflake"));
        assert_eq!(event.raw_event(), Some(&json!({"discord": true})));
        assert_eq!(event.route().unwrap().instance_id, "discord");
        assert_eq!(event.user_id(), 0);
    }

    #[test]
    fn detects_at_me_to_me_and_strips_leading_bot_mention_across_platforms() {
        // 1. OneBot 带附加参数的 CQ 码 @ 机器人
        let onebot = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[CQ:at,qq=10000,name=小诺]  /ping arg",
            "message": [
                {"type": "at", "data": {"qq": "10000"}},
                {"type": "text", "data": {"text": "  /ping arg"}}
            ]
        });
        let event = Event::new(&onebot);
        assert!(event.is_at_me());
        assert!(event.is_to_me());
        assert_eq!(event.text_without_leading_bot_mention(), "/ping arg");
        assert_eq!(event.text(), "[CQ:at,qq=10000,name=小诺]  /ping arg");

        // 2. 群里纯文本手打 @机器人ID 但无真实 at 段时，不能误判或剥离
        let spoofed = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "@10000 /ping",
            "message": [
                {"type": "text", "data": {"text": "@10000 /ping"}}
            ]
        });
        let spoofed_event = Event::new(&spoofed);
        assert!(!spoofed_event.is_at_me());
        assert!(!spoofed_event.is_to_me());
        assert_eq!(
            spoofed_event.text_without_leading_bot_mention(),
            "@10000 /ping"
        );

        // 3. QQ 官方 GROUP_AT_MESSAGE_CREATE（正文已去掉 @ 只留前导空格）
        let qq_group_at = json!({
            "post_type": "message",
            "platform": "qq_official",
            "message_type": "group",
            "sub_type": "group_at_message_create",
            "self_id": 8447102277510368683_i64,
            "user_id": "USER_OPENID",
            "group_id": "GROUP_OPENID",
            "raw_message": " /help",
            "route": {
                "platform": "qq_official",
                "instance_id": "qq-1",
                "bot_self_id": "102030"
            },
            "message": [
                {"type": "at", "data": {"qq": "102030"}},
                {"type": "text", "data": {"text": " /help"}}
            ]
        });
        let qq_event = Event::new(&qq_group_at);
        assert!(qq_event.is_at_me());
        assert!(qq_event.is_to_me());
        assert_eq!(qq_event.text_without_leading_bot_mention(), "/help");

        // 4. QQ 官方 / Discord 带 <@!bot_id> 正文
        let angle = json!({
            "post_type": "message",
            "platform": "qq_official",
            "message_type": "group",
            "sub_type": "group_at_message_create",
            "self_id": 8447102277510368683_i64,
            "raw_message": "<@!102030> 签到",
            "route": {
                "platform": "qq_official",
                "instance_id": "qq-1",
                "bot_self_id": "102030"
            },
            "message": [
                {"type": "at", "data": {"qq": "102030"}},
                {"type": "text", "data": {"text": " 签到"}}
            ]
        });
        assert_eq!(
            Event::new(&angle).text_without_leading_bot_mention(),
            "签到"
        );

        // 5. QQ 官方按钮触发的 GROUP_MESSAGE_CREATE：正文携带机器人群内 openid，mentions 标记 is_you: true
        let qq_button = json!({
            "post_type": "message",
            "platform": "qq_official",
            "message_type": "group",
            "sub_type": "group_message_create",
            "self_id": 8447102277510368683_i64,
            "raw_message": "@7BDBDEFE9B64FF9B4F3D4A8200C97B8F 取消订阅up97075349",
            "route": {
                "platform": "qq_official",
                "instance_id": "qq-1",
                "bot_self_id": "102030"
            },
            "message": [
                {"type": "at", "data": {"qq": "7BDBDEFE9B64FF9B4F3D4A8200C97B8F"}},
                {"type": "text", "data": {"text": " 取消订阅up97075349"}}
            ],
            "raw": {
                "mentions": [
                    {
                        "id": "7BDBDEFE9B64FF9B4F3D4A8200C97B8F",
                        "member_openid": "7BDBDEFE9B64FF9B4F3D4A8200C97B8F",
                        "is_you": true
                    }
                ]
            }
        });
        let qq_button_event = Event::new(&qq_button);
        assert!(qq_button_event.is_at_me());
        assert_eq!(
            qq_button_event.text_without_leading_bot_mention(),
            "取消订阅up97075349"
        );

        // 6. 私聊消息：is_to_me 为真，is_at_me 为假
        let private = json!({
            "post_type": "message",
            "message_type": "private",
            "self_id": 10000,
            "user_id": 42,
            "raw_message": "你好"
        });
        let private_event = Event::new(&private);
        assert!(!private_event.is_at_me());
        assert!(private_event.is_to_me());
        assert_eq!(private_event.text_without_leading_bot_mention(), "你好");
    }

    #[test]
    fn command_route_text_strips_real_leading_attachments_without_spoofing() {
        // 1. 先贴图、后写指令（统一投影占位符与 OneBot CQ 码）
        let projected_image = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[图片]\nww上传菲比体力图",
            "message": [
                {"type": "image", "data": {"url": "https://example.com/phoebe.png"}},
                {"type": "text", "data": {"text": "\nww上传菲比体力图"}}
            ]
        });
        assert_eq!(
            Event::new(&projected_image).command_route_text(),
            "ww上传菲比体力图"
        );

        let onebot_image = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[CQ:reply,id=99][CQ:at,qq=10000] [CQ:image,file=a.png,url=https://x/a.png] ww今汐评分",
            "message": [
                {"type": "reply", "data": {"id": "99"}},
                {"type": "at", "data": {"qq": "10000"}},
                {"type": "image", "data": {"file": "a.png"}},
                {"type": "text", "data": {"text": " ww今汐评分"}}
            ]
        });
        assert_eq!(Event::new(&onebot_image).command_route_text(), "ww今汐评分");

        // 2. 纯文本手打 [图片] 无真实图片段时，不能误剥离
        let spoofed = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[图片]ww上传菲比体力图",
            "message": [
                {"type": "text", "data": {"text": "[图片]ww上传菲比体力图"}}
            ]
        });
        assert_eq!(
            Event::new(&spoofed).command_route_text(),
            "[图片]ww上传菲比体力图"
        );

        // 3. 1 张真图后紧跟手打的第二个 [图片] 时，只剥离真实段对应的那 1 个
        let mixed = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[图片][图片]ww帮助",
            "message": [
                {"type": "image", "data": {"file": "real.png"}},
                {"type": "text", "data": {"text": "[图片]ww帮助"}}
            ]
        });
        assert_eq!(Event::new(&mixed).command_route_text(), "[图片]ww帮助");

        // 4. 仅携带 CQ 码报文且无 message 数组时，只剥离协议级 CQ 标签
        let cq_only = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[CQ:reply,id=77][CQ:image,file=a.png]ww分析"
        });
        assert_eq!(Event::new(&cq_only).command_route_text(), "ww分析");

        let plain_without_segments = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[图片]ww分析"
        });
        assert_eq!(
            Event::new(&plain_without_segments).command_route_text(),
            "[图片]ww分析"
        );

        // 5. QQ 回复他人图片时默认会在 reply 后自动附带 @被回复者，路由层应剥离该自动提及
        let reply_with_auto_at = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[CQ:reply,id=88][CQ:at,qq=99999,name=Cartethyia] ww上传尤诺体力图",
            "message": [
                {"type": "reply", "data": {"id": "88"}},
                {"type": "at", "data": {"qq": "99999", "name": "Cartethyia"}},
                {"type": "text", "data": {"text": " ww上传尤诺体力图"}}
            ]
        });
        assert_eq!(
            Event::new(&reply_with_auto_at).command_route_text(),
            "ww上传尤诺体力图"
        );

        // 6. 非回复场景直接 @ 其他群友时，不能剥离该提及
        let non_reply_at_other = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "user_id": 42,
            "group_id": 200,
            "raw_message": "[CQ:at,qq=99999] ww上传尤诺体力图",
            "message": [
                {"type": "at", "data": {"qq": "99999"}},
                {"type": "text", "data": {"text": " ww上传尤诺体力图"}}
            ]
        });
        assert_eq!(
            Event::new(&non_reply_at_other).command_route_text(),
            "[CQ:at,qq=99999] ww上传尤诺体力图"
        );
    }

    #[test]
    fn bot_scope_and_sender_display_name_fall_back_predictably() {
        let with_route = json!({
            "platform": "feishu",
            "user_id": "ou_123",
            "sender": { "nickname": "原昵称", "card": "  群名片  " },
            "route": {
                "platform": "feishu",
                "instance_id": "fs-prod",
                "bot_self_id": "cli_a1"
            }
        });
        let ev = Event::new(&with_route);
        assert_eq!(ev.bot_scope(), "feishu:fs-prod:cli_a1");
        assert_eq!(ev.sender_card(), Some("群名片"));
        assert_eq!(ev.sender_display_name(), "群名片");

        let nick_only = json!({
            "platform": "onebot",
            "self_id": 10086,
            "user_id": 42,
            "sender": { "nickname": "  阿诺  ", "card": "   " }
        });
        let ev = Event::new(&nick_only);
        assert_eq!(ev.bot_scope(), "onebot:10086");
        assert_eq!(ev.sender_card(), None);
        assert_eq!(ev.sender_display_name(), "阿诺");

        let id_fallback = json!({
            "self_id": 0,
            "user_id": "u-99"
        });
        let ev = Event::new(&id_fallback);
        assert_eq!(ev.bot_scope(), "default:default");
        assert_eq!(ev.sender_display_name(), "u-99");
    }
}
