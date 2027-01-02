//! Agent 契约与核心数据模型：定义自主等级、执行上下文、策略、输出选项与存储端口接口。
//! 执行期编排与工具调度由 `nuono-agent` 承载。
use serde::{Deserialize, Serialize};
pub mod companion_memory;
pub mod contracts;
pub mod input;
pub mod output;
pub mod policy;
pub use nuono_memory as memory;
pub use policy::AgentPolicy;
/// Agent 自主等级，决定哪些风险等级可以暴露给模型。
///
/// `ReplyOnly` 禁止工具；`LowRiskTools` 开放只读和低风险工具；`ApprovedTools` 额外允许
/// 模型提出需审批工具，但执行会停在待审批；`AdminApproved` 才允许包括管理员工具在内的
/// 全部已注册工具直接执行。AgentPolicy 仍可进一步收紧任何等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum AutonomyLevel {
    #[default]
    ReplyOnly,
    LowRiskTools,
    ApprovedTools,
    AdminApproved,
}

/// Agent 输入上下文。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContext {
    /// 由宿主服务显式发起的后台账号对话上下文（外部聊天平台入站事件绝不会设置此字段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_chat: Option<AccountChatContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<crate::persona::PersonaSnapshot>,
    #[serde(default)]
    pub native: Option<AgentNativeContext>,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub bot_id: i64,
    pub platform: String,
    pub message_type: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub user_id: i64,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[serde(default)]
    pub group_id: Option<i64>,
    pub channel_id: Option<String>,
    pub message_id: Option<String>,
    pub raw_message: String,
    pub content: String,
    /// 经过校验且带数量限制（最多 4 张）的 HTTP(S) 图片链接，用于传递给多模态模型。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    /// 入站事件自带或由宿主自动补齐的被引用消息快照，用于会话历史未命中时补充上下文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_snapshot: Option<AgentReplySnapshot>,
    /// 解析后的宿主账号 ID（`nuono_users.id`），用于 Token 归属统计与个人配额校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_account_id: Option<i64>,
    /// 解析后的宿主群组 ID（`nuono_groups.id`），用于 Token 归属统计与群组配额校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_group_id: Option<i64>,
    /// 发言人可读显示名（群聊优先取群名片 `sender.card`，否则取昵称 `sender.nickname`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    /// 发言人在当前群聊中的身份标签（如 `群主`、`管理员`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_role: Option<String>,
}

/// 随入站消息附带或由宿主自动补齐的被引用消息快照。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentReplySnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
}

/// 账号级对话的专用会话键前缀，与外部聊天平台身份完全隔离。
pub const ACCOUNT_CHAT_PREFIX: &str = "account-chat:v1:";
/// 账号级对话在策略匹配中使用的固定平台标识。
pub const ACCOUNT_CHAT_PLATFORM: &str = "account_chat";
const ASSISTANT_NAMESPACE: &str = "core/personal-assistant";

/// 账号级对话的会话标识及由宿主服务指定的系统提示词上下文。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountChatContext {
    key: String,
    pub system_prompt: String,
    #[serde(skip)]
    pub personal_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<String>,
    #[serde(default)]
    pub assistant: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
}

/// 在指定服务命名空间内为已认证账号生成稳定的会话作用域标识。
pub fn account_chat_key(namespace: &str, account_id: i64) -> String {
    use sha2::Digest;
    let namespace = hex::encode(sha2::Sha256::digest(namespace.as_bytes()));
    format!("{ACCOUNT_CHAT_PREFIX}{namespace}:{account_id}")
}

/// 从账号对话作用域标识中解析出宿主账号 ID（不会将外部聊天平台的用户 ID 误识别为宿主账号）。
pub fn account_chat_owner(key: &str) -> Option<i64> {
    let rest = key.strip_prefix(ACCOUNT_CHAT_PREFIX)?;
    let mut parts = rest.split(':');
    let namespace = parts.next()?;
    if namespace.len() != 64 || !namespace.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    parts.next()?.parse().ok()
}

pub fn assistant_chat_key(account_id: i64) -> String {
    account_chat_key(ASSISTANT_NAMESPACE, account_id)
}

/// AI 核心域只识别两类会话：个人一对一对话与群/频道多人对话；Web、QQ 等均属于接入平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    /// 个人会话（含网页对话、绑定账号的跨端私聊与外部平台私聊）。
    Personal,
    /// 群或频道多人共享会话。
    Group,
}

/// 单个个人助手角色卡的持久化记忆作用域标识（角色卡 UUID 的归属权由存储层校验）。
pub fn companion_scope_key(account_id: i64, card_id: &str) -> String {
    format!("{}:card:{card_id}", assistant_chat_key(account_id))
}

/// 从账号级角色卡作用域键（`account-chat:v1:<ns>:<account_id>:card:<card_id>`）中提取角色卡 ID。
pub fn extract_companion_card_id(scope_key: &str) -> Option<&str> {
    account_chat_owner(scope_key)?;
    let (_, card_id) = scope_key.rsplit_once(":card:")?;
    (!card_id.is_empty()).then_some(card_id)
}

/// 个人助手模型上下文的历史记录键（触发遗忘时通过递增 `epoch` 轮换模型上下文，而无需擦除用户可见的历史归档）。
pub fn companion_history_key(scope_key: &str, epoch: i64) -> String {
    format!("{scope_key}:context:{epoch}")
}

impl AgentContext {
    pub fn with_personal_profile(
        mut self,
        profile: &crate::personal_profile::PersonalProfile,
    ) -> Self {
        if let Some(chat) = &mut self.account_chat
            && chat.assistant
        {
            chat.personal_context = profile.ai_context();
        }
        self
    }

    /// 附加当前消息携带的图片来源（支持 HTTP(S) 链接或宿主校验后的 `data:image/...;base64,...` 内联图片）。
    pub fn with_images(mut self, images: Vec<String>) -> Self {
        self.images = images;
        self
    }

    pub fn for_companion_turn(account_id: i64, turn: &crate::assistant::AssistantTurn) -> Self {
        let mut ctx = Self::for_assistant_turn(account_id, turn.id.clone(), turn.text.clone());
        if let Some(chat) = &mut ctx.account_chat {
            chat.key = companion_history_key(&turn.scope_key, turn.context_epoch);
            chat.memory_scope = Some(turn.scope_key.clone());
            chat.system_prompt = turn.prompt_snapshot.clone();
        }
        ctx
    }
    /// 构造带轮次 ID（`turn_id`）的个人助手对话上下文，由宿主通过轮次回执统一管理历史记录与重试。
    pub fn for_assistant_turn(account_id: i64, turn_id: String, content: String) -> Self {
        let mut ctx = Self::for_assistant(account_id, content);
        if let Some(chat) = &mut ctx.account_chat {
            chat.turn_id = Some(turn_id);
        }
        ctx
    }

    pub fn assistant_turn_id(&self) -> Option<&str> {
        self.account_chat
            .as_ref()
            .filter(|chat| chat.assistant)?
            .turn_id
            .as_deref()
    }

    /// 若当前上下文属于已认证的账号对话，返回对应的宿主账号 ID。
    pub fn account_chat_owner(&self) -> Option<i64> {
        self.account_chat
            .as_ref()
            .and_then(|chat| account_chat_owner(&chat.key))
    }

    /// 返回当前对话对应的宿主账号 ID（优先取显式解析的 `quota_account_id`，其次取账号对话归属者）。
    pub fn effective_quota_account_id(&self) -> Option<i64> {
        self.quota_account_id.or_else(|| self.account_chat_owner())
    }

    pub fn for_assistant(account_id: i64, content: String) -> Self {
        let mut ctx = Self::for_account_chat(
            ASSISTANT_NAMESPACE,
            account_id,
            content,
            "你是 Nuono 的个人 AI 助手。自然、诚实地回答，并参考当前账号的对话上下文。".into(),
        );
        if let Some(chat) = &mut ctx.account_chat {
            chat.assistant = true;
        }
        ctx
    }

    pub fn enabled_in(&self, cfg: &crate::settings::AIConfig) -> bool {
        if self
            .account_chat
            .as_ref()
            .is_some_and(|chat| chat.assistant)
        {
            cfg.assistant_active()
        } else {
            cfg.reply_active()
        }
    }

    /// 为已完成身份认证与权限校验的账号构造通用文本对话上下文。
    pub fn for_account_chat(
        namespace: &str,
        account_id: i64,
        content: String,
        system_prompt: String,
    ) -> Self {
        Self {
            account_chat: Some(AccountChatContext {
                key: account_chat_key(namespace, account_id),
                memory_scope: None,
                system_prompt,
                personal_context: None,
                assistant: false,
                turn_id: None,
            }),
            persona: None,
            native: None,
            bot_id: 0,
            platform: ACCOUNT_CHAT_PLATFORM.into(),
            message_type: "private".into(),
            user_id: account_id,
            group_id: None,
            channel_id: None,
            message_id: None,
            raw_message: String::new(),
            content,
            images: Vec::new(),
            reply_to_message_id: None,
            reply_to_snapshot: None,
            quota_account_id: Some(account_id),
            quota_group_id: None,
            speaker_name: None,
            speaker_role: None,
        }
    }

    pub fn from_runtime_event(bot_id: i64, event: &serde_json::Value) -> Option<Self> {
        if event.get("post_type").and_then(|v| v.as_str()) != Some("message") {
            return None;
        }

        let raw_message = event
            .get("raw_message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let content = event
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or(&raw_message)
            .to_string();

        let user_id = event.get("user_id")?.as_i64()?;
        if user_id == 0 {
            return None;
        }
        let group_id = match event.get("group_id") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_i64()?),
        };

        let (speaker_name, speaker_role) = extract_sender_profile(event);

        Some(Self {
            account_chat: None,
            persona: None,
            native: None,
            bot_id,
            platform: event
                .get("platform")
                .and_then(|v| v.as_str())
                .unwrap_or("onebot")
                .to_string(),
            message_type: event
                .get("message_type")
                .and_then(|v| v.as_str())
                .unwrap_or("private")
                .to_string(),
            user_id,
            group_id,
            channel_id: event
                .get("channel_id")
                .and_then(value_to_string)
                .or_else(|| event.get("chat_id").and_then(value_to_string)),
            message_id: event.get("message_id").and_then(value_to_string),
            raw_message,
            content,
            images: Vec::new(),
            reply_to_message_id: None,
            reply_to_snapshot: None,
            quota_account_id: None,
            quota_group_id: None,
            speaker_name,
            speaker_role,
        })
    }

    pub fn from_domain_event(event: &nuono_domain::DomainEvent) -> Option<Self> {
        use nuono_domain::ConversationRef;
        let message = event.message()?;
        let actor = event
            .actor
            .clone()
            .unwrap_or_else(|| message.sender.clone());
        let (message_type, group, channel) = match event.conversation.as_ref() {
            Some(ConversationRef::Group { group }) => {
                ("group", Some(group.value().to_string()), None)
            }
            Some(ConversationRef::Channel { channel, parent }) => (
                "channel",
                parent.as_ref().map(|p| p.value().to_string()),
                Some(channel.value().to_string()),
            ),
            _ => ("private", None, None),
        };
        let mentioned=message.segments.iter().any(|segment|matches!(segment,nuono_domain::MessageSegment::At {user_id} if user_id==event.bot.account_id.value().as_str()));
        let input = input::MessageInput::from_segments(&message.segments);
        let content = input.content;
        let (msg_name, msg_role) = extract_sender_profile(&message.raw);
        let (evt_name, evt_role) = extract_sender_profile(&event.raw);
        let speaker_name = msg_name.or(evt_name);
        let speaker_role = msg_role.or(evt_role);
        Some(Self {
            account_chat: None,
            persona: None,
            native: Some(AgentNativeContext {
                bot: event.bot.clone(),
                actor: actor.clone(),
                conversation: event.conversation.clone(),
                mentioned,
            }),
            bot_id: event.bot.account_id.value().as_str().parse().unwrap_or(0),
            platform: event.bot.platform().to_string(),
            message_type: message_type.into(),
            user_id: actor.value().as_str().parse().unwrap_or(0),
            group_id: group.as_deref().and_then(|g| g.parse().ok()),
            channel_id: channel,
            message_id: Some(message.message_id.to_string()),
            raw_message: content.clone(),
            content,
            images: input.images,
            reply_to_message_id: input.reply_to_message_id,
            reply_to_snapshot: input.reply_to_snapshot,
            quota_account_id: None,
            quota_group_id: None,
            speaker_name,
            speaker_role,
        })
    }

    /// 将指向机器人的戳一戳通知构造成可由 Agent 执行的上下文（忽略自戳与非目标事件）。
    pub fn from_poke_event(
        bot_id: i64,
        event: &serde_json::Value,
        domain_event: Option<&nuono_domain::DomainEvent>,
    ) -> Option<Self> {
        use nuono_domain::{ConversationRef, NoticeKind};

        const POKE_PROMPT: &str = "（对方轻轻戳了戳你，请用当前角色口吻自然简短地回应一下）";

        if let Some(domain) = domain_event {
            if domain.notice() != Some(&NoticeKind::Poke) {
                return None;
            }
            let actor = domain.actor.clone()?;
            let target = domain.target.as_ref()?;
            let bot_account = domain.bot.account_id.value().as_str();
            if target.value().as_str() != bot_account || actor.value().as_str() == bot_account {
                return None;
            }
            let (message_type, group, channel) = match domain.conversation.as_ref() {
                Some(ConversationRef::Group { group }) => {
                    ("group", Some(group.value().to_string()), None)
                }
                Some(ConversationRef::Channel { channel, parent }) => (
                    "channel",
                    parent.as_ref().map(|p| p.value().to_string()),
                    Some(channel.value().to_string()),
                ),
                _ => ("private", None, None),
            };
            let (speaker_name, speaker_role) = extract_sender_profile(&domain.raw);
            return Some(Self {
                account_chat: None,
                persona: None,
                native: Some(AgentNativeContext {
                    bot: domain.bot.clone(),
                    actor: actor.clone(),
                    conversation: domain.conversation.clone(),
                    mentioned: true,
                }),
                bot_id: bot_account.parse().unwrap_or(bot_id),
                platform: domain.bot.platform().to_string(),
                message_type: message_type.into(),
                user_id: actor.value().as_str().parse().unwrap_or(0),
                group_id: group.as_deref().and_then(|g| g.parse().ok()),
                channel_id: channel,
                message_id: None,
                raw_message: POKE_PROMPT.into(),
                content: POKE_PROMPT.into(),
                images: Vec::new(),
                reply_to_message_id: None,
                reply_to_snapshot: None,
                quota_account_id: None,
                quota_group_id: None,
                speaker_name,
                speaker_role,
            });
        }

        if event.get("post_type").and_then(|v| v.as_str()) != Some("notice")
            || event.get("notice_type").and_then(|v| v.as_str()) != Some("notify")
            || event.get("sub_type").and_then(|v| v.as_str()) != Some("poke")
        {
            return None;
        }
        let target_id = event
            .get("target_id")
            .and_then(value_to_string)
            .and_then(|s| s.parse::<i64>().ok())?;
        if bot_id == 0 || target_id != bot_id {
            return None;
        }
        let user_id = event
            .get("user_id")
            .and_then(value_to_string)
            .and_then(|s| s.parse::<i64>().ok())?;
        if user_id == 0 || user_id == bot_id {
            return None;
        }
        let group_id = event
            .get("group_id")
            .and_then(value_to_string)
            .and_then(|s| s.parse::<i64>().ok());
        let channel_id = event
            .get("channel_id")
            .and_then(value_to_string)
            .or_else(|| event.get("chat_id").and_then(value_to_string));
        let message_type = if channel_id.is_some() {
            "channel"
        } else if group_id.is_some() {
            "group"
        } else {
            "private"
        };

        let (speaker_name, speaker_role) = extract_sender_profile(event);

        Some(Self {
            account_chat: None,
            persona: None,
            native: None,
            bot_id,
            platform: event
                .get("platform")
                .and_then(|v| v.as_str())
                .unwrap_or("onebot")
                .to_string(),
            message_type: message_type.into(),
            user_id,
            group_id,
            channel_id,
            message_id: None,
            raw_message: format!("[CQ:at,qq={bot_id}] {POKE_PROMPT}"),
            content: POKE_PROMPT.into(),
            images: Vec::new(),
            reply_to_message_id: None,
            reply_to_snapshot: None,
            quota_account_id: None,
            quota_group_id: None,
            speaker_name,
            speaker_role,
        })
    }

    /// 生成供群聊提示词使用的可读发言人身份锚点（例如 `荧惑（群主，ID: 2609145334）`）。
    pub fn speaker_display_label(&self) -> String {
        let uid = self.user_identity();
        match (
            self.speaker_name.as_deref().filter(|s| !s.is_empty()),
            self.speaker_role.as_deref().filter(|s| !s.is_empty()),
        ) {
            (Some(name), Some(role)) => format!("{name}（{role}，ID: {uid}）"),
            (Some(name), None) => format!("{name}（ID: {uid}）"),
            (None, Some(role)) => format!("{role}（ID: {uid}）"),
            (None, None) => format!("ID: {uid}"),
        }
    }

    /// 群聊或频道会话中附加在当前用户消息末尾的发言人锚点，防止模型把其他群友的外号套到当前发言人头上。
    pub fn current_speaker_anchor(&self) -> Option<String> {
        self.is_shared_conversation()
            .then(|| format!("[当前发言人：{}]", self.speaker_display_label()))
    }
    pub fn user_identity(&self) -> String {
        self.native
            .as_ref()
            .map(|n| n.actor.value().to_string())
            .unwrap_or_else(|| self.user_id.to_string())
    }
    pub fn group_identity(&self) -> Option<String> {
        use nuono_domain::ConversationRef;
        match self.native.as_ref().and_then(|n| n.conversation.as_ref()) {
            Some(ConversationRef::Group { group }) => Some(group.value().to_string()),
            Some(ConversationRef::Channel { channel, parent }) => {
                Some(parent.as_ref().unwrap_or(channel).value().to_string())
            }
            _ => self.group_id.map(|g| g.to_string()),
        }
    }
    pub fn user_scope_key(&self) -> String {
        if let Some(chat) = &self.account_chat {
            return chat.memory_scope.as_ref().unwrap_or(&chat.key).clone();
        }
        // 已绑定站点账号的外部平台私聊统一归口到站点账号域，使同一用户跨平台共享个人记忆。
        if !self.is_shared_conversation()
            && let Some(account_id) = self.quota_account_id
        {
            return format!("account:{account_id}");
        }
        match &self.native {
            Some(native) if native.actor.namespace().is_some() => identity_scope_key(&native.actor),
            _ => format!("{}:{}", self.platform, self.user_identity()),
        }
    }
    pub fn group_scope_key(&self) -> Option<String> {
        use nuono_domain::ConversationRef;
        let identity = match self.native.as_ref().and_then(|n| n.conversation.as_ref()) {
            Some(ConversationRef::Group { group }) => Some(group),
            Some(ConversationRef::Channel { channel, parent }) => {
                Some(parent.as_ref().unwrap_or(channel))
            }
            _ => None,
        };
        if let Some(identity) = identity.filter(|id| id.namespace().is_some()) {
            return Some(identity_scope_key(identity));
        }
        self.group_identity()
            .map(|id| format!("{}:{id}", self.platform))
    }
    /// 获取用于读取对话历史的会话 ID（群聊与频道由全体成员共享同一历史上下文，但并发运行锁仍按发言人隔离）。
    pub fn session_id(&self) -> String {
        if self.is_shared_conversation() {
            use sha2::Digest;
            let persona = self.persona.as_ref().map(|persona| &persona.id);
            let canonical = match &self.native {
                Some(native) => serde_json::to_vec(&(
                    "group_history_v1",
                    &native.bot,
                    &native.conversation,
                    persona,
                )),
                None => serde_json::to_vec(&(
                    "group_history_v1",
                    &self.platform,
                    self.bot_id,
                    &self.message_type,
                    self.group_id,
                    &self.channel_id,
                    persona,
                )),
            }
            .expect("conversation identity serializes");
            return format!("group:{}", hex::encode(sha2::Sha256::digest(canonical)));
        }
        if let Some(persona) = &self.persona {
            use sha2::Digest;
            let identity = serde_json::to_vec(&(
                self.base_session_id(),
                self.bot_id,
                &self.channel_id,
                &persona.id,
            ))
            .expect("persona session serializes");
            return format!("persona:{}", hex::encode(sha2::Sha256::digest(identity)));
        }
        self.base_session_id()
    }
    /// 返回当前对话在 AI 核心域中的统一会话类别（个人 或 群）。
    pub fn conversation_kind(&self) -> ConversationKind {
        if self.is_shared_conversation() {
            ConversationKind::Group
        } else {
            ConversationKind::Personal
        }
    }

    /// 若当前上下文为网页/跨端个人角色卡对话，返回其绑定的角色卡 ID。
    pub fn account_card_id(&self) -> Option<&str> {
        let chat = self.account_chat.as_ref()?;
        let scope = chat.memory_scope.as_deref().unwrap_or(&chat.key);
        extract_companion_card_id(scope)
    }

    pub fn is_shared_conversation(&self) -> bool {
        use nuono_domain::ConversationRef;
        if let Some(native) = &self.native {
            return matches!(
                native.conversation,
                Some(ConversationRef::Group { .. } | ConversationRef::Channel { .. })
            );
        }
        matches!(self.message_type.as_str(), "group" | "channel")
            && (self.group_id.is_some() || self.channel_id.is_some())
    }

    /// 返回当前对话允许读取的长期记忆作用域。
    ///
    /// - 账号级个人助手读取全局记忆及其专属角色卡/个人作用域；
    /// - 第三方插件发起的账号级对话仅读取其专属命名空间作用域，严格隔离全局与平台记忆；
    /// - 群聊与频道仅读取全局记忆、本群会话记忆与本群记忆，绝不拉取发言人的私聊个人记忆；
    /// - 外部私聊读取全局记忆、当前会话记忆与该用户个人记忆。
    pub fn readable_memory_scopes(&self) -> Vec<(String, String)> {
        if let Some(chat) = &self.account_chat {
            if chat.assistant {
                return vec![
                    ("global".to_owned(), "global".to_owned()),
                    ("user".to_owned(), self.user_scope_key()),
                ];
            }
            return vec![("user".to_owned(), self.user_scope_key())];
        }
        let mut scopes = vec![
            ("global".to_owned(), "global".to_owned()),
            ("session".to_owned(), self.session_id()),
        ];
        if self.is_shared_conversation() {
            if let Some(group_key) = self.group_scope_key() {
                scopes.push(("group".to_owned(), group_key));
            }
        } else {
            scopes.push(("user".to_owned(), self.user_scope_key()));
        }
        scopes
    }

    /// 返回当前对话默认写入长期记忆的作用域（群聊写入群域，个人对话写入用户域）。
    pub fn writable_memory_scope(&self) -> (String, String) {
        if self.is_shared_conversation() {
            if let Some(group_key) = self.group_scope_key() {
                return ("group".to_owned(), group_key);
            }
            return ("session".to_owned(), self.session_id());
        }
        ("user".to_owned(), self.user_scope_key())
    }

    /// 返回 Agent 工具允许写入、更新或删除的记忆作用域。
    ///
    /// 全局记忆仅允许由管理端维护，任何对话上下文通过工具都只能读取，不可修改或删除；
    /// 群聊同样严禁越权读写发言人的私聊个人域。
    pub fn mutable_memory_scopes(&self) -> Vec<(String, String)> {
        self.readable_memory_scopes()
            .into_iter()
            .filter(|(scope_type, _)| scope_type != "global")
            .collect()
    }

    /// 获取按单个发言人隔离的基础会话 ID（用于活跃运行控制，且在群聊切换角色卡时保持稳定）。
    pub fn base_session_id(&self) -> String {
        if let Some(chat) = &self.account_chat {
            return chat.key.clone();
        }
        if !self.is_shared_conversation()
            && let Some(account_id) = self.quota_account_id
        {
            return format!("account-direct:{account_id}");
        }
        if let Some(native) = &self.native {
            use sha2::Digest;
            let canonical = serde_json::to_vec(&(&native.bot, &native.conversation, &native.actor))
                .expect("domain identity serializes");
            return format!("v2:{}", hex::encode(sha2::Sha256::digest(canonical)));
        }
        self.legacy_session_id()
    }
    pub fn legacy_session_id(&self) -> String {
        match self.group_id {
            Some(group_id) => format!("{}:{}:{}", self.platform, group_id, self.user_id),
            None => format!("{}:private:{}", self.platform, self.user_id),
        }
    }
}

fn value_to_string(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_i64().map(|id| id.to_string()))
        .or_else(|| value.as_u64().map(|id| id.to_string()))
}

/// 从 OneBot / 各平台原始事件 JSON 中提取发言人可读名称（群名片优先于昵称）与群身份标签。
fn extract_sender_profile(raw: &serde_json::Value) -> (Option<String>, Option<String>) {
    let Some(sender) = raw.get("sender").and_then(serde_json::Value::as_object) else {
        return (None, None);
    };
    let name = ["card", "nickname"]
        .into_iter()
        .find_map(|key| sender.get(key).and_then(serde_json::Value::as_str))
        .map(|text| {
            text.chars()
                .filter(|ch| !ch.is_control())
                .collect::<String>()
        })
        .map(|text| text.trim().chars().take(64).collect::<String>())
        .filter(|text| !text.is_empty());
    let role = sender
        .get("role")
        .and_then(serde_json::Value::as_str)
        .and_then(
            |raw_role| match raw_role.trim().to_ascii_lowercase().as_str() {
                "owner" => Some("群主".to_owned()),
                "admin" => Some("管理员".to_owned()),
                _ => None,
            },
        );
    (name, role)
}

pub mod store;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentNativeContext {
    pub bot: nuono_domain::BotIdentity,
    pub actor: nuono_domain::IdentityRef,
    pub conversation: Option<nuono_domain::ConversationRef>,
    pub mentioned: bool,
}

fn identity_scope_key(identity: &nuono_domain::IdentityRef) -> String {
    use sha2::Digest;
    format!(
        "v2:{}",
        hex::encode(sha2::Sha256::digest(
            serde_json::to_vec(identity).expect("identity serializes")
        ))
    )
}

#[cfg(test)]
mod personal_profile_tests {
    use super::*;
    #[test]
    fn personal_profile_only_enriches_personal_assistant_and_respects_opt_out() {
        let profile = crate::personal_profile::PersonalProfile {
            display_name: "Alice".into(),
            use_for_ai: true,
            ..Default::default()
        };
        let general = AgentContext::for_account_chat("other", 1, "hello".into(), "assigned".into())
            .with_personal_profile(&profile);
        assert!(general.account_chat.unwrap().personal_context.is_none());
        let personal =
            AgentContext::for_assistant(1, "hello".into()).with_personal_profile(&profile);
        let chat = personal.account_chat.as_ref().unwrap();
        assert!(chat.personal_context.as_ref().unwrap().contains("Alice"));
        // 个人资料仅在运行时作为临时背景注入，绝不会覆盖角色卡设定，也不会被序列化落盘。
        assert!(!chat.system_prompt.contains("Alice"));
        assert!(!serde_json::to_string(&personal).unwrap().contains("Alice"));
        let opt_out = personal.with_personal_profile(&crate::personal_profile::PersonalProfile {
            use_for_ai: false,
            ..profile
        });
        assert!(opt_out.account_chat.unwrap().personal_context.is_none());
    }
}

#[cfg(test)]
mod memory_scope_tests {
    use super::*;

    #[test]
    fn readable_and_mutable_memory_scopes_separate_global_read_from_writes() {
        let global = ("global".to_owned(), "global".to_owned());

        // 个人助手可读全局记忆与自身角色卡域，但只能修改自身域，不能通过对话工具改写全局记忆。
        let assistant = AgentContext::for_assistant(7, "hello".into());
        assert_eq!(
            assistant.readable_memory_scopes(),
            vec![
                global.clone(),
                ("user".to_owned(), assistant.user_scope_key())
            ]
        );
        assert_eq!(
            assistant.mutable_memory_scopes(),
            vec![("user".to_owned(), assistant.user_scope_key())]
        );

        // 第三方插件发起的账号对话保持命名空间隔离，既不可读也不可写全局记忆。
        let plugin_chat =
            AgentContext::for_account_chat("third-party", 7, "hello".into(), "system".into());
        assert_eq!(
            plugin_chat.readable_memory_scopes(),
            vec![("user".to_owned(), plugin_chat.user_scope_key())]
        );
        assert_eq!(
            plugin_chat.mutable_memory_scopes(),
            vec![("user".to_owned(), plugin_chat.user_scope_key())]
        );

        // 外部群聊与私聊均可读全局记忆，但可写作用域同样排除全局记忆。
        let group = AgentContext::from_runtime_event(
            42,
            &serde_json::json!({
                "post_type": "message",
                "message_type": "group",
                "user_id": 1001,
                "group_id": 3001,
                "message": "hi",
                "raw_message": "hi"
            }),
        )
        .unwrap();
        assert!(group.readable_memory_scopes().contains(&global));
        assert!(!group.mutable_memory_scopes().contains(&global));

        let private = AgentContext::from_runtime_event(
            42,
            &serde_json::json!({
                "post_type": "message",
                "message_type": "private",
                "user_id": 1001,
                "message": "hi",
                "raw_message": "hi"
            }),
        )
        .unwrap();
        assert!(private.readable_memory_scopes().contains(&global));
        assert!(!private.mutable_memory_scopes().contains(&global));
    }
}
