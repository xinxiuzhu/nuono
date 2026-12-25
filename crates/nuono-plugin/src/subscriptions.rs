//! 供插件使用的宿主治理订阅能力接口。
//!
//! 订阅关系由宿主统一存储与治理（含群启用状态、群服务权益、插件准入范围、跨平台身份归属校验、
//! 在线 Bot 动态路由解析与连续投递失败自动熔断），插件只需声明主题、登记关系并按需投递内容。

use std::sync::Arc;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    Bot, Event, NuonoError, NuonoResult, RuntimeActionReceipt, RuntimeBotRoute,
    RuntimeMessageTarget, RuntimeTargetKind, SendableMessage,
};

/// 订阅投递目标的会话类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubscriptionTargetKind {
    Group,
    Channel,
    Private,
}

impl SubscriptionTargetKind {
    /// 返回稳定协议字符串标识。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Channel => "channel",
            Self::Private => "private",
        }
    }

    /// 从协议字符串解析会话类型。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "group" => Some(Self::Group),
            "channel" => Some(Self::Channel),
            "private" => Some(Self::Private),
            _ => None,
        }
    }
}

/// 订阅归属作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubscriptionScope {
    /// 群或频道级共享订阅。
    Group,
    /// 个人归属订阅（可投递至私聊或指定群/频道）。
    User,
}

/// 插件订阅主题的交互与后台治理模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubscriptionTopicMode {
    /// 无参数开关型主题（如群聊日报、游戏公告），管理后台可直接为目标群开启、暂停或取消。
    Toggle,
    /// 带对象参数的监听型主题（如直播间、游戏 UID），由聊天指令或插件自身创建，后台负责查看、暂停/恢复与取消。
    Subject,
}

/// 插件在 [`crate::PluginDescriptor`] 中静态声明的订阅主题元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionTopicSpec {
    /// 稳定主题标识（如 `group-daily`、`bilibili-live`）。
    pub topic: String,
    /// 面向用户与管理后台展示的中文标题。
    pub title: String,
    /// 面向用户与管理后台展示的简介说明。
    pub description: String,
    /// 主题的后台操作模式。
    pub mode: SubscriptionTopicMode,
    /// 该主题允许订阅的会话类型列表。
    pub supported_targets: Vec<SubscriptionTargetKind>,
    /// 可选的推送节奏提示（如「每天 22:00」或「开播时实时通知」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_hint: Option<String>,
}

impl SubscriptionTopicSpec {
    /// 声明一个群聊/频道开关型订阅主题。
    #[must_use]
    pub fn group_toggle(
        topic: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            topic: topic.into(),
            title: title.into(),
            description: description.into(),
            mode: SubscriptionTopicMode::Toggle,
            supported_targets: vec![
                SubscriptionTargetKind::Group,
                SubscriptionTargetKind::Channel,
            ],
            schedule_hint: None,
        }
    }

    /// 声明一个群聊/频道多对象监听型订阅主题。
    #[must_use]
    pub fn group_subject(
        topic: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            topic: topic.into(),
            title: title.into(),
            description: description.into(),
            mode: SubscriptionTopicMode::Subject,
            supported_targets: vec![
                SubscriptionTargetKind::Group,
                SubscriptionTargetKind::Channel,
            ],
            schedule_hint: None,
        }
    }

    /// 声明一个个人归属的多对象订阅主题（支持私聊及群内提醒）。
    #[must_use]
    pub fn personal_subject(
        topic: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            topic: topic.into(),
            title: title.into(),
            description: description.into(),
            mode: SubscriptionTopicMode::Subject,
            supported_targets: vec![
                SubscriptionTargetKind::Private,
                SubscriptionTargetKind::Group,
                SubscriptionTargetKind::Channel,
            ],
            schedule_hint: None,
        }
    }

    /// 设置支持的投递目标类型。
    #[must_use]
    pub fn supported_targets(
        mut self,
        targets: impl IntoIterator<Item = SubscriptionTargetKind>,
    ) -> Self {
        self.supported_targets = targets.into_iter().collect();
        self
    }

    /// 设置推送节奏说明。
    #[must_use]
    pub fn schedule_hint(mut self, hint: impl Into<String>) -> Self {
        self.schedule_hint = Some(hint.into());
        self
    }
}

/// 与具体 Bot 实例解耦的跨平台订阅投递目标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionTarget {
    pub kind: SubscriptionTargetKind,
    pub platform: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub native_parent_id: String,
    pub native_target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_bot_id: Option<String>,
}

impl SubscriptionTarget {
    /// 从入站聊天事件提取订阅目标（自动保留命名空间与首选 Bot 路由提示）。
    ///
    /// # Errors
    /// 当事件缺少可推送会话身份或目标参数非法时返回校验错误。
    pub fn from_event(event: &Event<'_>) -> NuonoResult<Self> {
        let runtime_target = event.message_target()?;
        let mut target = Self::from_runtime_target(&runtime_target)?;
        if let Some(conversation) = event.conversation_ref() {
            let namespace = match conversation {
                crate::domain::ConversationRef::Direct { participant, .. } => {
                    participant.namespace().map(|ns| ns.as_str().to_owned())
                }
                crate::domain::ConversationRef::Group { group } => {
                    group.namespace().map(|ns| ns.as_str().to_owned())
                }
                crate::domain::ConversationRef::Channel { channel, .. } => {
                    channel.namespace().map(|ns| ns.as_str().to_owned())
                }
                _ => None,
            };
            if let Some(ns) = namespace {
                target.namespace = ns;
            }
        }
        Ok(target)
    }

    /// 从带路由的 [`RuntimeMessageTarget`] 构造订阅目标。
    ///
    /// # Errors
    /// 目标校验失败时返回错误。
    pub fn from_runtime_target(target: &RuntimeMessageTarget) -> NuonoResult<Self> {
        target.validate()?;
        let (kind, native_parent_id, native_target_id) = match &target.kind {
            RuntimeTargetKind::Private { user_id } => (
                SubscriptionTargetKind::Private,
                String::new(),
                user_id.clone(),
            ),
            RuntimeTargetKind::Group { group_id } => (
                SubscriptionTargetKind::Group,
                String::new(),
                group_id.clone(),
            ),
            RuntimeTargetKind::Channel { channel_id, parent } => (
                SubscriptionTargetKind::Channel,
                parent.clone().unwrap_or_default(),
                channel_id.clone(),
            ),
        };
        Ok(Self {
            kind,
            platform: crate::domain::Platform::parse(&target.route.platform)
                .as_str()
                .to_ascii_lowercase(),
            namespace: String::new(),
            native_parent_id,
            native_target_id,
            preferred_instance_id: Some(target.route.instance_id.clone()),
            preferred_bot_id: Some(target.route.bot_self_id.clone()),
        })
    }

    /// 构造私聊目标（用于显式指定平台身份的个人订阅）。
    #[must_use]
    pub fn private(
        platform: impl Into<String>,
        namespace: impl Into<String>,
        native_user_id: impl Into<String>,
    ) -> Self {
        Self {
            kind: SubscriptionTargetKind::Private,
            platform: platform.into().trim().to_ascii_lowercase(),
            namespace: namespace.into(),
            native_parent_id: String::new(),
            native_target_id: native_user_id.into(),
            preferred_instance_id: None,
            preferred_bot_id: None,
        }
    }

    /// 构造群聊目标。
    #[must_use]
    pub fn group(
        platform: impl Into<String>,
        namespace: impl Into<String>,
        native_group_id: impl Into<String>,
    ) -> Self {
        Self {
            kind: SubscriptionTargetKind::Group,
            platform: platform.into().trim().to_ascii_lowercase(),
            namespace: namespace.into(),
            native_parent_id: String::new(),
            native_target_id: native_group_id.into(),
            preferred_instance_id: None,
            preferred_bot_id: None,
        }
    }

    /// 构造频道目标。
    #[must_use]
    pub fn channel(
        platform: impl Into<String>,
        namespace: impl Into<String>,
        native_channel_id: impl Into<String>,
        native_parent_id: Option<String>,
    ) -> Self {
        Self {
            kind: SubscriptionTargetKind::Channel,
            platform: platform.into().trim().to_ascii_lowercase(),
            namespace: namespace.into(),
            native_parent_id: native_parent_id.unwrap_or_default(),
            native_target_id: native_channel_id.into(),
            preferred_instance_id: None,
            preferred_bot_id: None,
        }
    }

    /// 附加首选 Bot 路由偏好。
    #[must_use]
    pub fn with_preferred_route(mut self, route: &RuntimeBotRoute) -> Self {
        self.preferred_instance_id = Some(route.instance_id.clone());
        self.preferred_bot_id = Some(route.bot_self_id.clone());
        self
    }

    /// 将当前订阅目标与给定在线路由组合为可直接发送的 [`RuntimeMessageTarget`]。
    #[must_use]
    pub fn to_runtime_target(&self, route: RuntimeBotRoute) -> RuntimeMessageTarget {
        match self.kind {
            SubscriptionTargetKind::Private => {
                RuntimeMessageTarget::private(route, self.native_target_id.clone())
            }
            SubscriptionTargetKind::Group => {
                RuntimeMessageTarget::group(route, self.native_target_id.clone())
            }
            SubscriptionTargetKind::Channel => RuntimeMessageTarget::channel(
                route,
                self.native_target_id.clone(),
                (!self.native_parent_id.is_empty()).then(|| self.native_parent_id.clone()),
            ),
        }
    }
}

/// 发起一次订阅登记或更新的完整请求。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SubscriptionRequest {
    pub topic: String,
    pub subject_key: String,
    pub subject_label: String,
    pub target: SubscriptionTarget,
    /// 非空表示归属于指定 Nuono 内部用户的个人订阅；为空且 `owner_identity` 也为空表示群共享订阅。
    pub owner_user_id: Option<i64>,
    /// 当从聊天事件发起个人订阅但插件未预先解析内部 `user_id` 时，由宿主解析对应用户归属。
    pub owner_identity: Option<crate::domain::IdentityRef>,
    /// 若已知完整领域会话引用，供宿主精确映射规范 `nuono_groups`。
    pub conversation: Option<crate::domain::ConversationRef>,
    pub data: Value,
}

impl SubscriptionRequest {
    /// 基于群聊或频道事件创建群共享订阅请求。
    ///
    /// # Errors
    /// 事件不是群聊/频道会话或目标无效时返回校验错误。
    pub fn group(topic: impl Into<String>, event: &Event<'_>) -> NuonoResult<Self> {
        let target = SubscriptionTarget::from_event(event)?;
        if target.kind == SubscriptionTargetKind::Private {
            return Err(NuonoError::Validation(
                "群级共享订阅只能在群聊或频道中发起".into(),
            ));
        }
        Ok(Self {
            topic: topic.into(),
            subject_key: String::new(),
            subject_label: String::new(),
            target,
            owner_user_id: None,
            owner_identity: None,
            conversation: event.conversation_ref().cloned(),
            data: Value::Object(Default::default()),
        })
    }

    /// 基于当前聊天事件创建个人归属订阅请求（私聊或群内个人提醒均可）。
    ///
    /// # Errors
    /// 事件缺少可推送目标或操作人身份时返回校验错误。
    pub fn personal(topic: impl Into<String>, event: &Event<'_>) -> NuonoResult<Self> {
        let target = SubscriptionTarget::from_event(event)?;
        let owner_identity = event.actor_identity().cloned();
        if owner_identity.is_none() {
            return Err(NuonoError::Validation(
                "当前事件缺少平台用户身份，无法建立个人订阅".into(),
            ));
        }
        Ok(Self {
            topic: topic.into(),
            subject_key: String::new(),
            subject_label: String::new(),
            target,
            owner_user_id: None,
            owner_identity,
            conversation: event.conversation_ref().cloned(),
            data: Value::Object(Default::default()),
        })
    }

    /// 为已知群或频道目标构造群级共享订阅请求（无需入站事件）。
    ///
    /// # Errors
    /// 目标为私聊时返回校验错误。
    pub fn for_group(topic: impl Into<String>, target: SubscriptionTarget) -> NuonoResult<Self> {
        if target.kind == SubscriptionTargetKind::Private {
            return Err(NuonoError::Validation(
                "群级共享订阅不支持私聊投递目标".into(),
            ));
        }
        Ok(Self {
            topic: topic.into(),
            subject_key: String::new(),
            subject_label: String::new(),
            target,
            owner_user_id: None,
            owner_identity: None,
            conversation: None,
            data: Value::Object(Default::default()),
        })
    }

    /// 为已解析的 Nuono 内部用户 ID 构造个人订阅请求。
    #[must_use]
    pub fn for_user(
        topic: impl Into<String>,
        owner_user_id: i64,
        target: SubscriptionTarget,
    ) -> Self {
        Self {
            topic: topic.into(),
            subject_key: String::new(),
            subject_label: String::new(),
            target,
            owner_user_id: Some(owner_user_id),
            owner_identity: None,
            conversation: None,
            data: Value::Object(Default::default()),
        }
    }

    /// 设置监听对象键与人类可读标签（如直播间号与主播名、游戏区服 UID）。
    #[must_use]
    pub fn subject(mut self, key: impl Into<String>, label: impl Into<String>) -> Self {
        self.subject_key = key.into();
        self.subject_label = label.into();
        self
    }

    /// 仅设置监听对象键。
    #[must_use]
    pub fn subject_key(mut self, key: impl Into<String>) -> Self {
        self.subject_key = key.into();
        self
    }

    /// 附加规范领域会话引用（群或频道个人提醒时确保命中正确规范群）。
    #[must_use]
    pub fn conversation(mut self, conversation: crate::domain::ConversationRef) -> Self {
        self.conversation = Some(conversation);
        self
    }

    /// 序列化并附加插件自定义配置数据。
    ///
    /// # Errors
    /// 序列化失败时返回错误。
    pub fn data(mut self, data: impl Serialize) -> NuonoResult<Self> {
        self.data = serde_json::to_value(data)?;
        Ok(self)
    }

    /// 直接附加 JSON 值作为插件自定义数据。
    #[must_use]
    pub fn data_value(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

/// 查询订阅记录的过滤参数。
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SubscriptionQuery {
    pub topic: Option<String>,
    pub subject_key: Option<String>,
    pub scope: Option<SubscriptionScope>,
    pub group_id: Option<i64>,
    pub owner_user_id: Option<i64>,
    pub after_id: Option<i64>,
    pub limit: Option<u64>,
}

impl SubscriptionQuery {
    /// 构造按单个主题筛选的查询。
    #[must_use]
    pub fn for_topic(topic: impl Into<String>) -> Self {
        Self {
            topic: Some(topic.into()),
            ..Self::default()
        }
    }

    /// 按监听对象键过滤。
    #[must_use]
    pub fn subject_key(mut self, key: impl Into<String>) -> Self {
        self.subject_key = Some(key.into());
        self
    }

    /// 按作用域过滤（群共享或个人归属）。
    #[must_use]
    pub fn scope(mut self, scope: SubscriptionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// 按规范群 ID 过滤。
    #[must_use]
    pub fn group_id(mut self, group_id: i64) -> Self {
        self.group_id = Some(group_id);
        self
    }

    /// 按个人归属用户 ID 过滤。
    #[must_use]
    pub fn owner_user_id(mut self, owner_user_id: i64) -> Self {
        self.owner_user_id = Some(owner_user_id);
        self
    }

    /// 游标分页起点（仅返回 `id > after_id` 的记录）。
    #[must_use]
    pub fn after_id(mut self, after_id: i64) -> Self {
        self.after_id = Some(after_id);
        self
    }

    /// 限制返回条数。
    #[must_use]
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// 推进投递游标时的 CAS 旧值匹配条件。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CursorMatch {
    /// 不校验旧游标。
    Any,
    /// 要求当前游标必须为空。
    Unset,
    /// 要求当前游标精确等于指定字符串。
    Exact(String),
}

/// 投递失败时的自动暂停熔断策略。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DeliveryFailurePolicy {
    /// 连续失败达到此次数后自动暂停订阅；`None` 表示仅记录错误不暂停。
    pub auto_pause_after: Option<u32>,
    /// 触发自动暂停时写入的原因说明。
    pub pause_reason: Option<String>,
}

impl DeliveryFailurePolicy {
    /// 默认熔断策略：连续失败 3 次自动暂停。
    #[must_use]
    pub fn default_circuit_breaker() -> Self {
        Self {
            auto_pause_after: Some(3),
            pause_reason: Some("连续投递失败自动暂停".into()),
        }
    }

    /// 仅记录最近错误与失败次数，不自动暂停。
    #[must_use]
    pub fn record_only() -> Self {
        Self::default()
    }

    /// 命中不可恢复错误（例如凭据失效、群被解散或机器人被移出）时立即自动暂停。
    #[must_use]
    pub fn pause_immediately(reason: impl Into<String>) -> Self {
        Self {
            auto_pause_after: Some(1),
            pause_reason: Some(reason.into()),
        }
    }
}

/// 记录投递失败后的状态反馈。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeliveryFailureOutcome {
    pub updated: bool,
    pub consecutive_failures: i64,
    pub auto_paused: bool,
}

impl DeliveryFailureOutcome {
    /// 构造投递失败记录结果（供宿主实现与测试桩使用）。
    #[must_use]
    pub const fn new(updated: bool, consecutive_failures: i64, auto_paused: bool) -> Self {
        Self {
            updated,
            consecutive_failures,
            auto_paused,
        }
    }
}

/// 一条经宿主托管的订阅记录快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Subscription {
    pub id: i64,
    pub topic: String,
    pub subject_key: String,
    pub subject_label: String,
    pub group_id: Option<i64>,
    pub owner_user_id: Option<i64>,
    pub target: SubscriptionTarget,
    /// 宿主结合在线连接与群 Bot 映射动态解析出的可用投递目标；无在线路由时为 `None`。
    pub resolved_target: Option<RuntimeMessageTarget>,
    pub enabled: bool,
    pub pause_reason: Option<String>,
    pub data: Value,
    pub revision: i64,
    pub delivery_cursor: Option<String>,
    pub last_delivered_at_ms: Option<i64>,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl Subscription {
    /// 供宿主实现与测试桩构造订阅快照。
    #[allow(
        clippy::too_many_arguments,
        reason = "与持久化表结构字段一一对应的宿主构造入口"
    )]
    #[must_use]
    pub fn from_parts(
        id: i64,
        topic: String,
        subject_key: String,
        subject_label: String,
        group_id: Option<i64>,
        owner_user_id: Option<i64>,
        target: SubscriptionTarget,
        resolved_target: Option<RuntimeMessageTarget>,
        enabled: bool,
        pause_reason: Option<String>,
        data: Value,
        revision: i64,
        delivery_cursor: Option<String>,
        last_delivered_at_ms: Option<i64>,
        consecutive_failures: i64,
        last_error: Option<String>,
        created_at_ms: i64,
        updated_at_ms: i64,
    ) -> Self {
        Self {
            id,
            topic,
            subject_key,
            subject_label,
            group_id,
            owner_user_id,
            target,
            resolved_target,
            enabled,
            pause_reason,
            data,
            revision,
            delivery_cursor,
            last_delivered_at_ms,
            consecutive_failures,
            last_error,
            created_at_ms,
            updated_at_ms,
        }
    }

    /// 使用宿主解析好的在线路由发送推送消息。
    ///
    /// # Errors
    /// 当前无可用在线 Bot 路由或底层消息发送失败时返回错误。
    pub async fn send(
        &self,
        bot: &Bot,
        message: impl Into<SendableMessage>,
    ) -> NuonoResult<RuntimeActionReceipt> {
        let target = self.resolved_target.as_ref().ok_or_else(|| {
            NuonoError::MessageSend("当前无可用的在线 Bot 路由可投递该订阅".into())
        })?;
        bot.send_routed(target, message).await
    }

    /// 使用宿主解析好的在线路由主动发送推送通知（不等待平台回执，适合 OneBot 等异步通知场景）。
    ///
    /// # Errors
    /// 当前无可用在线 Bot 路由或底层消息发送失败时返回错误。
    pub async fn send_notify(
        &self,
        bot: &Bot,
        message: impl Into<SendableMessage>,
    ) -> NuonoResult<()> {
        let target = self.resolved_target.as_ref().ok_or_else(|| {
            NuonoError::MessageSend("当前无可用的在线 Bot 路由可投递该订阅".into())
        })?;
        bot.send_routed_notify(target, message).await
    }

    /// 反序列化插件自定义附加数据。
    ///
    /// # Errors
    /// JSON 与目标类型不匹配时返回反序列化错误。
    pub fn data_as<T: DeserializeOwned>(&self) -> NuonoResult<T> {
        Ok(serde_json::from_value(self.data.clone())?)
    }
}

/// 由宿主或测试框架实现的插件订阅底层能力端口。
#[async_trait::async_trait]
pub trait PluginSubscriptionsPort: Send + Sync {
    async fn subscribe(&self, request: SubscriptionRequest) -> NuonoResult<Subscription>;

    async fn unsubscribe_group(
        &self,
        topic: &str,
        subject_key: &str,
        target: &SubscriptionTarget,
        conversation: Option<&crate::domain::ConversationRef>,
    ) -> NuonoResult<bool>;

    async fn unsubscribe_user(
        &self,
        topic: &str,
        subject_key: &str,
        owner_user_id: Option<i64>,
        owner_identity: Option<&crate::domain::IdentityRef>,
        target: &SubscriptionTarget,
    ) -> NuonoResult<bool>;

    async fn remove_by_id(&self, id: i64) -> NuonoResult<bool>;

    async fn remove_by_subject(
        &self,
        topic: Option<&str>,
        subject_key: &str,
        owner_user_id: Option<i64>,
    ) -> NuonoResult<u64>;

    /// 返回经宿主策略门控与在线路由解析过滤后的当前可投递订阅列表。
    async fn deliverable(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>>;

    /// 返回当前插件名下全部订阅记录（含暂停或离线状态）。
    async fn list_all(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>>;

    async fn pause(&self, id: i64, reason: Option<String>) -> NuonoResult<Option<Subscription>>;

    async fn resume(&self, id: i64) -> NuonoResult<Option<Subscription>>;

    async fn mark_delivered(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: CursorMatch,
        next_cursor: Option<String>,
    ) -> NuonoResult<bool>;

    async fn mark_failed(
        &self,
        id: i64,
        expected_revision: i64,
        error_message: String,
        policy: DeliveryFailurePolicy,
    ) -> NuonoResult<DeliveryFailureOutcome>;
}

/// 供插件通过 `ctx.subscriptions()` 访问的宿主订阅能力句柄。
#[derive(Clone, Default)]
pub struct Subscriptions {
    port: Option<Arc<dyn PluginSubscriptionsPort>>,
}

impl std::fmt::Debug for Subscriptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscriptions")
            .field("configured", &self.port.is_some())
            .finish_non_exhaustive()
    }
}

impl Subscriptions {
    /// 由宿主或测试框架装配底层订阅端口。
    #[must_use]
    pub fn from_port(port: Arc<dyn PluginSubscriptionsPort>) -> Self {
        Self { port: Some(port) }
    }

    /// 宿主是否挂载了订阅能力端口。
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.port.is_some()
    }

    fn port(&self) -> NuonoResult<&dyn PluginSubscriptionsPort> {
        self.port
            .as_deref()
            .ok_or_else(|| NuonoError::NotImplemented("宿主未提供订阅管理能力".into()))
    }

    /// 登记或更新一条完整订阅请求。
    ///
    /// # Errors
    /// 参数校验失败、权限/身份无法解析或持久化写入失败时返回错误。
    pub async fn subscribe(&self, request: SubscriptionRequest) -> NuonoResult<Subscription> {
        self.port()?.subscribe(request).await
    }

    /// 快捷为当前群聊/频道订阅无对象参数的开关型主题。
    ///
    /// # Errors
    /// 当前事件不是群聊/频道或写入失败时返回错误。
    pub async fn subscribe_group(
        &self,
        topic: &str,
        event: &Event<'_>,
        data: impl Serialize,
    ) -> NuonoResult<Subscription> {
        let request = SubscriptionRequest::group(topic, event)?.data(data)?;
        self.subscribe(request).await
    }

    /// 快捷为当前群聊/频道订阅指定监听对象（如直播间、RSS 源）。
    ///
    /// # Errors
    /// 当前事件不是群聊/频道或写入失败时返回错误。
    pub async fn subscribe_group_subject(
        &self,
        topic: &str,
        subject_key: &str,
        subject_label: &str,
        event: &Event<'_>,
        data: impl Serialize,
    ) -> NuonoResult<Subscription> {
        let request = SubscriptionRequest::group(topic, event)?
            .subject(subject_key, subject_label)
            .data(data)?;
        self.subscribe(request).await
    }

    /// 快捷为当前发言用户登记一条个人归属订阅。
    ///
    /// # Errors
    /// 当前事件缺少用户身份或写入失败时返回错误。
    pub async fn subscribe_personal(
        &self,
        topic: &str,
        subject_key: &str,
        subject_label: &str,
        event: &Event<'_>,
        data: impl Serialize,
    ) -> NuonoResult<Subscription> {
        let request = SubscriptionRequest::personal(topic, event)?
            .subject(subject_key, subject_label)
            .data(data)?;
        self.subscribe(request).await
    }

    /// 取消当前群聊/频道的无对象开关型订阅。
    ///
    /// # Errors
    /// 当前事件不是群聊/频道或删除失败时返回错误。
    pub async fn unsubscribe_group(&self, topic: &str, event: &Event<'_>) -> NuonoResult<bool> {
        self.unsubscribe_group_subject(topic, "", event).await
    }

    /// 取消当前群聊/频道针对指定对象的订阅。
    ///
    /// # Errors
    /// 当前事件不是群聊/频道或删除失败时返回错误。
    pub async fn unsubscribe_group_subject(
        &self,
        topic: &str,
        subject_key: &str,
        event: &Event<'_>,
    ) -> NuonoResult<bool> {
        let target = SubscriptionTarget::from_event(event)?;
        if target.kind == SubscriptionTargetKind::Private {
            return Err(NuonoError::Validation(
                "群级共享订阅只能在群聊或频道中取消".into(),
            ));
        }
        self.port()?
            .unsubscribe_group(topic, subject_key, &target, event.conversation_ref())
            .await
    }

    /// 取消当前发言用户在当前会话的个人归属订阅。
    ///
    /// # Errors
    /// 事件缺少用户身份或删除失败时返回错误。
    pub async fn unsubscribe_personal(
        &self,
        topic: &str,
        subject_key: &str,
        event: &Event<'_>,
    ) -> NuonoResult<bool> {
        let target = SubscriptionTarget::from_event(event)?;
        let owner_identity = event.actor_identity();
        if owner_identity.is_none() {
            return Err(NuonoError::Validation(
                "当前事件缺少平台用户身份，无法取消个人订阅".into(),
            ));
        }
        self.port()?
            .unsubscribe_user(topic, subject_key, None, owner_identity, &target)
            .await
    }

    /// 按显式 `owner_user_id` 与目标取消个人订阅。
    ///
    /// # Errors
    /// 底层删除失败时返回错误。
    pub async fn unsubscribe_user(
        &self,
        topic: &str,
        subject_key: &str,
        owner_user_id: i64,
        target: &SubscriptionTarget,
    ) -> NuonoResult<bool> {
        self.port()?
            .unsubscribe_user(topic, subject_key, Some(owner_user_id), None, target)
            .await
    }

    /// 按主键删除当前插件的一条订阅。
    ///
    /// # Errors
    /// 底层删除失败时返回错误。
    pub async fn remove_by_id(&self, id: i64) -> NuonoResult<bool> {
        self.port()?.remove_by_id(id).await
    }

    /// 按对象键批量清理订阅（例如解绑账号/UID 时清理全部关联推送）。
    ///
    /// # Errors
    /// 底层删除失败时返回错误。
    pub async fn remove_by_subject(
        &self,
        topic: Option<&str>,
        subject_key: &str,
        owner_user_id: Option<i64>,
    ) -> NuonoResult<u64> {
        self.port()?
            .remove_by_subject(topic, subject_key, owner_user_id)
            .await
    }

    /// 获取指定主题下**经宿主门控校验且当前存在在线 Bot 路由**的全部可投递订阅。
    ///
    /// 已暂停、群已禁用、群权益过期、插件在该群关闭、私聊身份已换绑或当前无在线 Bot 的记录会被自动排除。
    ///
    /// # Errors
    /// 底层查询失败时返回错误。
    pub async fn deliverable(&self, topic: &str) -> NuonoResult<Vec<Subscription>> {
        self.deliverable_where(SubscriptionQuery::for_topic(topic))
            .await
    }

    /// 按自定义筛选条件获取当前可投递订阅。
    ///
    /// # Errors
    /// 底层查询失败时返回错误。
    pub async fn deliverable_where(
        &self,
        query: SubscriptionQuery,
    ) -> NuonoResult<Vec<Subscription>> {
        self.port()?.deliverable(query).await
    }

    /// 列出当前插件名下满足条件的全部订阅（含暂停态与离线目标）。
    ///
    /// # Errors
    /// 底层查询失败时返回错误。
    pub async fn list_all(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        self.port()?.list_all(query).await
    }

    /// 暂停指定订阅并可选记录原因。
    ///
    /// # Errors
    /// 底层更新失败时返回错误。
    pub async fn pause(&self, id: i64, reason: Option<&str>) -> NuonoResult<Option<Subscription>> {
        self.port()?.pause(id, reason.map(ToOwned::to_owned)).await
    }

    /// 恢复指定订阅为启用状态并清零失败计数。
    ///
    /// # Errors
    /// 底层更新失败时返回错误。
    pub async fn resume(&self, id: i64) -> NuonoResult<Option<Subscription>> {
        self.port()?.resume(id).await
    }

    /// 原子记录一次投递成功并按 CAS 条件推进游标。
    ///
    /// # Errors
    /// 参数非法或写入失败时返回错误。
    pub async fn mark_delivered(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: CursorMatch,
        next_cursor: Option<&str>,
    ) -> NuonoResult<bool> {
        self.port()?
            .mark_delivered(
                id,
                expected_revision,
                expected_cursor,
                next_cursor.map(ToOwned::to_owned),
            )
            .await
    }

    /// 记录一次投递失败；连续失败达到策略阈值时由宿主自动暂停订阅。
    ///
    /// # Errors
    /// 写入失败时返回错误。
    pub async fn mark_failed(
        &self,
        id: i64,
        expected_revision: i64,
        error_message: &str,
        policy: DeliveryFailurePolicy,
    ) -> NuonoResult<DeliveryFailureOutcome> {
        self.port()?
            .mark_failed(id, expected_revision, error_message.to_owned(), policy)
            .await
    }
}
