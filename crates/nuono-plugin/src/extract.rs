//! 统一指令提取器（`FromCommandContext`）与声明式指令分组（`CommandGroup`）。
//!
//! 解决大型插件手写 `enum Action` + 元组表分发与重复前置鉴权的样板问题。
//! 任何普通 `async fn` 只要参数实现了 [`FromCommandContext`]，即可直接注册为指令处理器，
//! 无需手写 `#[async_trait]` 或生命周期标注。

use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::api::bot::SendableMessage;
use crate::api::{Bot, InboundFileRef, InboundImage};
use crate::core::command::{Command, CommandChatScope, CommandHandler, PermissionLevel};
use crate::core::trigger::{MatchData, Trigger, TriggerType};
use crate::domain::{DomainEvent, IdentityRef};
use crate::plugin::Event;

mod args;
pub use args::{ArgCursor, FromArg, FromCommandArgs, ParsedArgs, Rest};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 单次指令调用的只读上下文（用于 [`FromCommandContext`] 提取器和 [`CommandGuard`] 守卫）。
#[derive(Debug)]
pub struct CommandContext<'a> {
    bot: &'a Bot,
    event: &'a Event<'a>,
    match_data: &'a MatchData,
}

impl<'a> CommandContext<'a> {
    /// 构造指令提取上下文。
    pub fn new(bot: &'a Bot, event: &'a Event<'a>, match_data: &'a MatchData) -> Self {
        Self {
            bot,
            event,
            match_data,
        }
    }

    /// 绑定当前会话目标的 Bot 动作句柄。
    pub fn bot(&self) -> &'a Bot {
        self.bot
    }

    /// 原始入站事件包装器。
    pub fn event(&self) -> &'a Event<'a> {
        self.event
    }

    /// 跨平台强类型领域事件（若宿主已归一化提供）。
    pub fn domain_event(&self) -> Option<&'a DomainEvent> {
        self.event.domain_event()
    }

    /// 本次触发匹配的捕获结果与原始参数文本。
    pub fn match_data(&self) -> &'a MatchData {
        self.match_data
    }

    /// 提取已去除首尾空白的参数字符串。
    pub fn args_str(&self) -> &'a str {
        self.match_data.args.trim()
    }
}

/// 推荐的指令处理函数返回值：`Err(CommandRejection::reply(...))` 回复友好提示，
/// 通过 `?` 传播的 [`crate::NuonoError`] 或 [`anyhow::Error`] 一律走内部错误通道，绝不向聊天群泄露底层错误细节。
pub type CommandResult<T = ()> = std::result::Result<T, CommandRejection>;

/// 提取器或前置守卫拒绝执行时的处置结果。
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandRejection {
    /// 向当前会话回复用户友好提示并正常结束本次指令（不记为系统错误）。
    Reply(String),
    /// 静默终止本次指令执行（不回复也不报错）。
    Silent,
    /// 作为内部错误向上抛给宿主记录日志与诊断，绝不将原始错误文本直接发到聊天群。
    Error(anyhow::Error),
}

impl CommandRejection {
    /// 构造一条直接回复给用户的拒绝提示。
    pub fn reply(message: impl Into<String>) -> Self {
        Self::Reply(message.into())
    }
}

impl From<anyhow::Error> for CommandRejection {
    fn from(error: anyhow::Error) -> Self {
        Self::Error(error)
    }
}

impl From<crate::NuonoError> for CommandRejection {
    fn from(error: crate::NuonoError) -> Self {
        Self::Error(error.into())
    }
}

/// 指令参数提取器 Trait。
#[async_trait]
pub trait FromCommandContext<S: Send + Sync>: Sized + Send {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection>;
}

/// 将任意提取器转为可选提取器：业务拒绝（`Reply` / `Silent`）映射为 `Ok(None)`，
/// 内部系统错误（`Error`）仍原样向上透传，绝不静默掩盖底层故障。
#[async_trait]
impl<S, T> FromCommandContext<S> for Option<T>
where
    S: Send + Sync,
    T: FromCommandContext<S>,
{
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        match T::from_command_context(ctx, state).await {
            Ok(value) => Ok(Some(value)),
            Err(CommandRejection::Reply(_) | CommandRejection::Silent) => Ok(None),
            Err(CommandRejection::Error(error)) => Err(CommandRejection::Error(error)),
        }
    }
}

/// 从指令分组共享状态 `S` 投影子状态或能力句柄（与 Web 路由器按状态投影模式一致）。
///
/// 所有 `Clone` 类型默认可投影自身；大型插件可为自定义子存储或子服务类型实现此 Trait，
/// 让指令处理器直接提取所需子句柄而无需层层解包（热更新配置提取请实现 [`HasLiveConfig`]）。
pub trait FromCommandState<S> {
    fn from_command_state(state: &S) -> Self;
}

impl<T: Clone> FromCommandState<T> for T {
    fn from_command_state(state: &T) -> Self {
        state.clone()
    }
}

/// 注入插件共享状态 `T`（可直接取完整分组状态 `S`，或通过 [`FromCommandState`] 投影子状态）。
#[derive(Debug, Clone)]
pub struct CmdState<T>(pub T);

impl<T> Deref for CmdState<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S, T> FromCommandContext<S> for CmdState<T>
where
    S: Send + Sync,
    T: FromCommandState<S> + Send,
{
    async fn from_command_context(
        _ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(T::from_command_state(state)))
    }
}

/// 为插件共享状态声明可读取的热更新配置 [`crate::LiveConfig<T>`]，供 [`CmdConfig<T>`] 自动提取。
///
/// [`crate::LiveConfig<T>`] 自身已默认实现，且 [`Arc<S>`] 会自动透传；
/// 大型插件只需为自身 `AppState` 实现此 Trait，即可在 `CommandGroup::with_state(Arc<AppState>)`
/// 下的所有指令中直接声明 `CmdConfig(cfg): CmdConfig<MyConfig>`。
pub trait HasLiveConfig<T: crate::ConfigSchema> {
    fn live_config(&self) -> &crate::LiveConfig<T>;
}

impl<T: crate::ConfigSchema> HasLiveConfig<T> for crate::LiveConfig<T> {
    fn live_config(&self) -> &crate::LiveConfig<T> {
        self
    }
}

impl<S, T> HasLiveConfig<T> for Arc<S>
where
    S: HasLiveConfig<T> + ?Sized,
    T: crate::ConfigSchema,
{
    fn live_config(&self) -> &crate::LiveConfig<T> {
        (**self).live_config()
    }
}

/// 提取当前生效的热更新配置快照（自动复用 [`crate::LiveConfig::snapshot`] 的共享 `Arc<T>`）。
///
/// - 小型插件可直接用 `CommandGroup::with_state(ctx.live_config::<MyConfig>()?)`；
/// - 大型插件只需为 `AppState` 实现 [`HasLiveConfig<MyConfig>`]，
///   无论分组持有 `AppState` 还是 `Arc<AppState>`，均可直接声明 `CmdConfig(cfg): CmdConfig<MyConfig>`。
#[derive(Debug, Clone)]
pub struct CmdConfig<T>(pub Arc<T>);

impl<T> Deref for CmdConfig<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S, T> FromCommandContext<S> for CmdConfig<T>
where
    S: HasLiveConfig<T> + Send + Sync,
    T: crate::ConfigSchema + Send + Sync + 'static,
{
    async fn from_command_context(
        _ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(state.live_config().snapshot()?))
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for Bot {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(ctx.bot().clone())
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for MatchData {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(ctx.match_data().clone())
    }
}

/// 去除首尾空白的原始参数文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawArgs(pub String);

impl Deref for RawArgs {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for RawArgs {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(ctx.args_str().to_owned()))
    }
}

/// 按空白拆分的指令参数列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args(pub Vec<String>);

impl Args {
    /// 读取指定位置（0 起始）的原始参数词元。
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&str> {
        self.0.get(index).map(String::as_str)
    }

    /// 读取并解析必填位置参数；缺失或格式无效时返回面向用户的中文提示。
    pub fn required<T: FromStr>(&self, index: usize, name: &str) -> CommandResult<T> {
        let Some(raw) = self.get(index) else {
            return Err(CommandRejection::reply(format!("缺少参数：{name}")));
        };
        raw.parse::<T>()
            .map_err(|_| CommandRejection::reply(format!("参数「{name}」格式无效: {raw}")))
    }

    /// 读取并解析可选位置参数；缺失返回 `Ok(None)`，存在但格式无效时返回中文提示。
    pub fn optional<T: FromStr>(&self, index: usize, name: &str) -> CommandResult<Option<T>> {
        let Some(raw) = self.get(index) else {
            return Ok(None);
        };
        raw.parse::<T>()
            .map(Some)
            .map_err(|_| CommandRejection::reply(format!("参数「{name}」格式无效: {raw}")))
    }

    /// 以单空格拼接从 `start` 起的剩余全部参数词元（越界时返回空字符串）。
    #[must_use]
    pub fn rest(&self, start: usize) -> String {
        self.0
            .get(start..)
            .map(|tail| tail.join(" "))
            .unwrap_or_default()
    }
}

impl Deref for Args {
    type Target = [String];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for Args {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(
            ctx.args_str()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        ))
    }
}

/// 解析整个参数文本为强类型 `T`（实现 `FromStr`）；解析失败时回复友好提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArg<T>(pub T);

impl<T> Deref for ParsedArg<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S, T> FromCommandContext<S> for ParsedArg<T>
where
    S: Send + Sync,
    T: FromStr + Send,
{
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let raw = ctx.args_str();
        if raw.is_empty() {
            return Err(CommandRejection::reply("缺少必要参数"));
        }
        raw.parse::<T>()
            .map(Self)
            .map_err(|_| CommandRejection::reply(format!("参数格式无效: {raw}")))
    }
}

/// 跨平台发送者原生 ID（优先读取 `DomainEvent::actor`，兼容退回 JSON `user_id`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderId(pub String);

impl Deref for SenderId {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for SenderId {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        if let Some(actor) = ctx.domain_event().and_then(|d| d.actor.as_ref()) {
            return Ok(Self(actor.value().as_str().to_owned()));
        }
        if let Some(raw) = ctx.event().raw().get("user_id") {
            let id = match raw {
                Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(id) = id {
                return Ok(Self(id));
            }
        }
        Err(CommandRejection::reply("无法识别当前发送者身份"))
    }
}

/// 可选群/频道会话 ID（私聊时为 `None`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionalGroupId(pub Option<String>);

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for OptionalGroupId {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        if let Some(conv) = ctx.domain_event().and_then(|d| d.conversation.as_ref()) {
            let id = match conv {
                crate::domain::ConversationRef::Group { group } => {
                    Some(group.value().as_str().to_owned())
                }
                crate::domain::ConversationRef::Channel { channel, .. } => {
                    Some(channel.value().as_str().to_owned())
                }
                crate::domain::ConversationRef::Direct { .. } | _ => None,
            };
            return Ok(Self(id));
        }
        let id = ctx.event().raw().get("group_id").and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        Ok(Self(id))
    }
}

/// 仅限群聊/频道执行的会话 ID 提取器；私聊触发时自动回复提示并拒绝执行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupId(pub String);

impl Deref for GroupId {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for GroupId {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        match OptionalGroupId::from_command_context(ctx, state).await?.0 {
            Some(id) => Ok(Self(id)),
            None => Err(CommandRejection::reply("该指令仅支持在群聊或频道中使用")),
        }
    }
}

/// 轻量跨平台发送者信息提取器（无需克隆整份 `EventSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sender {
    /// 跨平台原生字符串用户 ID。
    pub id: String,
    /// 优先群名片、其次昵称、最后回退原生 ID 的展示名。
    pub display_name: String,
    /// 原始昵称（若存在且非空白）。
    pub nickname: Option<String>,
    /// 群名片（若存在且非空白）。
    pub card: Option<String>,
    /// 发送者群角色（如 `"owner"` / `"admin"` / `"member"`）。
    pub role: String,
    /// 宿主归一化的完整跨平台身份引用（存在时可直接调用 `db.resolve_identity`）。
    pub identity: Option<IdentityRef>,
}

impl Sender {
    /// 获取宿主归一化的完整跨平台身份引用；缺失时返回友好提示。
    pub fn require_identity(&self) -> CommandResult<&IdentityRef> {
        self.identity
            .as_ref()
            .ok_or_else(|| CommandRejection::reply("无法识别当前发送者的跨平台身份"))
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for Sender {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let SenderId(id) = SenderId::from_command_context(ctx, state).await?;
        let event = ctx.event();
        let card = event.sender_card().map(str::to_owned);
        let nickname = {
            let nick = event.sender_nick().trim();
            (!nick.is_empty()).then(|| nick.to_owned())
        };
        let display_name = card
            .clone()
            .or_else(|| nickname.clone())
            .unwrap_or_else(|| id.clone());
        let identity = if let Some(actor) = event.actor_identity() {
            Some(actor.clone())
        } else if event
            .raw()
            .get("domain_event")
            .is_some_and(|v| !v.is_null())
        {
            event
                .native_domain_event()
                .map_err(CommandRejection::Error)?
                .and_then(|domain| domain.actor.clone())
        } else {
            None
        };
        Ok(Self {
            id,
            display_name,
            nickname,
            card,
            role: event.sender_role().to_owned(),
            identity,
        })
    }
}

/// 仅限群聊或频道执行的会话上下文提取器；私聊触发时自动回复提示并拒绝执行。
///
/// 搭配 `Option<Group>` 可在群聊与私聊通用的指令中可选读取群聊上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Group {
    /// 群聊或频道的跨平台原生字符串 ID。
    pub id: String,
    /// 当前会话是否为频道（`false` 表示普通群聊）。
    pub is_channel: bool,
    /// 稳定的多平台多实例机器人隔离作用域（等同 [`Event::bot_scope`]）。
    pub bot_scope: String,
    /// 可用于主动推送或订阅保存的跨平台会话目标（当事件携带完整路由时有效）。
    pub target: Option<crate::RuntimeMessageTarget>,
}

impl Group {
    /// 取得可用于主动推送或订阅保存的会话目标；缺少路由时返回友好提示。
    pub fn require_target(&self) -> CommandResult<&crate::RuntimeMessageTarget> {
        self.target
            .as_ref()
            .ok_or_else(|| CommandRejection::reply("当前会话缺少可推送的机器人路由"))
    }
}

impl Deref for Group {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.id
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for Group {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let GroupId(id) = GroupId::from_command_context(ctx, state).await?;
        let event = ctx.event();
        let is_channel = matches!(
            ctx.domain_event().and_then(|d| d.conversation.as_ref()),
            Some(crate::domain::ConversationRef::Channel { .. })
        ) || event.message_type() == "channel";
        Ok(Self {
            id,
            is_channel,
            bot_scope: event.bot_scope(),
            target: event.message_target().ok(),
        })
    }
}

/// 稳定的多平台多实例机器人隔离作用域提取器（等同 [`Event::bot_scope`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotScope(pub String);

impl Deref for BotScope {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for BotScope {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(ctx.event().bot_scope()))
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for crate::Locale {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(ctx.event().locale())
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for crate::LocaleContext {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(ctx.event().locale_context())
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for crate::RuntimeBotRoute {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        ctx.event()
            .route()
            .ok_or_else(|| CommandRejection::reply("当前消息缺少机器人路由信息"))
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for crate::RuntimeMessageTarget {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        ctx.event()
            .message_target()
            .map_err(|_| CommandRejection::reply("当前会话不支持主动消息推送目标"))
    }
}

/// 跨平台原生 `@` 用户提及列表提取器（已按出现顺序去重并排除机器人自身）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionedUsers(pub Vec<IdentityRef>);

impl MentionedUsers {
    /// 是否没有任何被提及的用户。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 被提及的用户数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 第一位被提及的用户身份。
    #[must_use]
    pub fn first(&self) -> Option<&IdentityRef> {
        self.0.first()
    }

    /// 要求恰好 `@` 了一位用户；缺失或超过一人时返回友好提示。
    pub fn single(&self) -> CommandResult<&IdentityRef> {
        match self.0.as_slice() {
            [only] => Ok(only),
            [] => Err(CommandRejection::reply("请 @ 一位用户")),
            _ => Err(CommandRejection::reply("仅支持同时 @ 一位用户")),
        }
    }
}

impl Deref for MentionedUsers {
    type Target = [IdentityRef];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn event_has_unverified_mentions(event: &Event<'_>) -> bool {
    if event
        .message_segments()
        .iter()
        .any(|seg| matches!(seg, crate::domain::MessageSegment::At { .. }))
    {
        return true;
    }
    event
        .raw_event()
        .and_then(|raw| raw.get("mentions"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for MentionedUsers {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let event = ctx.event();
        // 缺少路由且消息中不存在任何提及段时直接返回空列表，避免简单文本事件或轻量单测误报错；
        // 一旦存在路由或未验证提及段，始终走完整的跨平台作用域鉴权逻辑。
        if event.route().is_none() && !event_has_unverified_mentions(event) {
            return Ok(Self(Vec::new()));
        }
        event
            .native_user_mentions()
            .map(Self)
            .map_err(CommandRejection::Error)
    }
}

/// 跨平台引用（回复）消息提取器；未引用消息时回复提示。
///
/// 搭配 `Option<ReplyMessage>` 即可在“可引用也可直接输入”的指令中按需读取引用消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyMessage {
    snapshot: crate::ReplySnapshot,
    route: Option<crate::RuntimeBotRoute>,
}

impl ReplyMessage {
    /// 获取底层跨平台引用快照引用。
    #[must_use]
    pub fn snapshot(&self) -> &crate::ReplySnapshot {
        &self.snapshot
    }

    /// 取出底层的 [`crate::ReplySnapshot`]。
    #[must_use]
    pub fn into_snapshot(self) -> crate::ReplySnapshot {
        self.snapshot
    }

    /// 提取被引用消息携带的全部图片附件（已绑定当前路由与被引用消息的原消息 ID）。
    #[must_use]
    pub fn inbound_images(&self) -> Vec<InboundImage> {
        let quoted_id =
            (!self.snapshot.message_id.trim().is_empty()).then(|| self.snapshot.message_id.clone());
        self.snapshot
            .images
            .iter()
            .filter_map(|source| {
                let raw = source.as_str().trim();
                (!raw.is_empty()).then(|| {
                    InboundImage::new(raw.to_owned(), None, self.route.clone(), quoted_id.clone())
                })
            })
            .collect()
    }
}

impl Deref for ReplyMessage {
    type Target = crate::ReplySnapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for ReplyMessage {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let snapshot = ctx
            .event()
            .reply_snapshot()
            .ok_or_else(|| CommandRejection::reply("请先引用一条消息再使用该指令"))?;
        Ok(Self {
            snapshot,
            route: ctx.event().route(),
        })
    }
}

/// 当前消息顶层携带的跨平台入站图片列表提取器（不含被引用消息里的图片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundImages(pub Vec<InboundImage>);

impl InboundImages {
    /// 是否未附带图片。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 图片数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 第一张图片引用。
    #[must_use]
    pub fn first(&self) -> Option<&InboundImage> {
        self.0.first()
    }

    /// 要求至少附带一张图片；为空时回复友好提示。
    pub fn require_non_empty(&self) -> CommandResult<&[InboundImage]> {
        if self.0.is_empty() {
            Err(CommandRejection::reply("请附带至少一张图片"))
        } else {
            Ok(&self.0)
        }
    }

    /// 要求恰好附带一张图片；缺失或多张时回复友好提示。
    pub fn single(&self) -> CommandResult<&InboundImage> {
        match self.0.as_slice() {
            [only] => Ok(only),
            [] => Err(CommandRejection::reply("请附带一张图片")),
            _ => Err(CommandRejection::reply("请只附带一张图片")),
        }
    }
}

impl Deref for InboundImages {
    type Target = [InboundImage];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for InboundImages {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(ctx.event().inbound_images()))
    }
}

/// 当前消息携带的跨平台入站文件列表提取器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundFiles(pub Vec<InboundFileRef>);

impl InboundFiles {
    /// 是否未附带文件。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 文件数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 第一个文件引用。
    #[must_use]
    pub fn first(&self) -> Option<&InboundFileRef> {
        self.0.first()
    }

    /// 要求恰好附带一个文件；缺失或多个时回复友好提示。
    pub fn single(&self) -> CommandResult<&InboundFileRef> {
        match self.0.as_slice() {
            [only] => Ok(only),
            [] => Err(CommandRejection::reply("请附带一个文件")),
            _ => Err(CommandRejection::reply("请只附带一个文件")),
        }
    }
}

impl Deref for InboundFiles {
    type Target = [InboundFileRef];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for InboundFiles {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self(ctx.event().inbound_files()))
    }
}

/// 持有拥有所有权的事件快照（供需要读取语言、元数据或领域事件的处理器使用）。
#[derive(Debug, Clone)]
pub struct EventSnapshot {
    pub raw: Value,
    pub domain: Option<DomainEvent>,
    pub locale: crate::LocaleContext,
    pub command_prefix: String,
    pub command_text: String,
}

impl EventSnapshot {
    /// 以只读借用视图 [`Event`] 访问原始载荷、领域事件、语言上下文及命令前缀信息。
    pub fn as_event(&self) -> Event<'_> {
        let event =
            Event::with_domain(&self.raw, self.domain.as_ref()).with_locale_context(self.locale);
        if self.command_prefix.is_empty() && self.command_text.is_empty() {
            event
        } else {
            event.with_command_context(&self.command_prefix, &self.command_text)
        }
    }

    /// 获取原始消息文本。
    pub fn text(&self) -> &str {
        self.raw
            .get("raw_message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }
}

#[async_trait]
impl<S: Send + Sync> FromCommandContext<S> for EventSnapshot {
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        Ok(Self {
            raw: ctx.event().raw().clone(),
            domain: ctx.domain_event().cloned(),
            locale: ctx.event().locale_context(),
            command_prefix: ctx.event().command_prefix().to_owned(),
            command_text: ctx.event().command_text().to_owned(),
        })
    }
}

/// 指令处理器成功执行后的可选自动回复输出。
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandOutput {
    /// 不自动发送额外回复（处理器已自行通过 `bot.send` 回复，或无需回复）。
    None,
    /// 自动通过当前会话 `bot.send(...)` 发送的回复消息。
    Reply(SendableMessage),
}

/// 可作为指令成功返回值的类型（如 `()`、`String`、`&'static str`、`SendableMessage` 及 `Option<T>`）。
pub trait IntoCommandOutput {
    fn into_command_output(self) -> CommandOutput;
}

impl IntoCommandOutput for () {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::None
    }
}

impl IntoCommandOutput for String {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::Reply(self.into())
    }
}

impl IntoCommandOutput for &'static str {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::Reply(self.into())
    }
}

impl IntoCommandOutput for SendableMessage {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::Reply(self)
    }
}

impl IntoCommandOutput for crate::MessageSegment {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::Reply(self.into())
    }
}

impl IntoCommandOutput for Vec<crate::MessageSegment> {
    fn into_command_output(self) -> CommandOutput {
        CommandOutput::Reply(self.into())
    }
}

impl<T: IntoCommandOutput> IntoCommandOutput for Option<T> {
    fn into_command_output(self) -> CommandOutput {
        match self {
            Some(output) => output.into_command_output(),
            None => CommandOutput::None,
        }
    }
}

/// 指令返回值转换 Trait（兼容 `()`、`String`、`&'static str`、`SendableMessage`、
/// `CommandResult<T>`、`NuonoResult<T>` 与 `anyhow::Result<T>`）。
pub trait IntoCommandOutcome {
    fn into_command_outcome(self) -> std::result::Result<CommandOutput, CommandRejection>;
}

macro_rules! impl_infallible_command_outcome {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl IntoCommandOutcome for $ty {
                fn into_command_outcome(self) -> std::result::Result<CommandOutput, CommandRejection> {
                    Ok(self.into_command_output())
                }
            }
        )+
    };
}

impl_infallible_command_outcome!(
    (),
    String,
    &'static str,
    SendableMessage,
    crate::MessageSegment,
    Vec<crate::MessageSegment>,
    Option<String>,
    Option<&'static str>,
    Option<SendableMessage>,
);

impl<T: IntoCommandOutput> IntoCommandOutcome for anyhow::Result<T> {
    fn into_command_outcome(self) -> std::result::Result<CommandOutput, CommandRejection> {
        self.map(IntoCommandOutput::into_command_output)
            .map_err(CommandRejection::Error)
    }
}

impl<T: IntoCommandOutput> IntoCommandOutcome for crate::NuonoResult<T> {
    fn into_command_outcome(self) -> std::result::Result<CommandOutput, CommandRejection> {
        self.map(IntoCommandOutput::into_command_output)
            .map_err(|e| CommandRejection::Error(e.into()))
    }
}

impl<T: IntoCommandOutput> IntoCommandOutcome for std::result::Result<T, CommandRejection> {
    fn into_command_outcome(self) -> std::result::Result<CommandOutput, CommandRejection> {
        self.map(IntoCommandOutput::into_command_output)
    }
}

/// 指令前置守卫 Trait（可挂载在 [`CommandGroup`] 上，对该分组下全部指令生效）。
#[async_trait]
pub trait CommandGuard<S: Send + Sync>: Send + Sync {
    async fn check(
        &self,
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<(), CommandRejection>;
}

/// 将异步闭包包装为 [`CommandGuard`]。
pub struct FnGuard<F>(F);

impl<F> std::fmt::Debug for FnGuard<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FnGuard").finish_non_exhaustive()
    }
}

/// 从异步函数或闭包构造 [`CommandGuard`]。
pub fn guard_fn<S, F, Fut>(f: F) -> FnGuard<F>
where
    S: Send + Sync,
    F: for<'a> Fn(&'a CommandContext<'a>, &'a S) -> Fut + Send + Sync,
    Fut: Future<Output = std::result::Result<(), CommandRejection>> + Send,
{
    FnGuard(f)
}

#[async_trait]
impl<S, F, Fut> CommandGuard<S> for FnGuard<F>
where
    S: Send + Sync,
    F: for<'a> Fn(&'a CommandContext<'a>, &'a S) -> Fut + Send + Sync,
    Fut: Future<Output = std::result::Result<(), CommandRejection>> + Send,
{
    async fn check(
        &self,
        ctx: &CommandContext<'_>,
        state: &S,
    ) -> std::result::Result<(), CommandRejection> {
        (self.0)(ctx, state).await
    }
}

/// 类型安全指令处理器 Trait，自动为 0–10 个提取器参数的异步函数实现。
pub trait TypedCommandHandler<S: Send + Sync, Extractors>: Clone + Send + Sync + 'static {
    fn invoke<'a>(
        &'a self,
        ctx: &'a CommandContext<'a>,
        state: &'a S,
    ) -> BoxFuture<'a, std::result::Result<CommandOutput, CommandRejection>>;
}

impl<S, F, Fut, Out> TypedCommandHandler<S, ()> for F
where
    S: Send + Sync + 'static,
    F: Fn() -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Out> + Send + 'static,
    Out: IntoCommandOutcome,
{
    fn invoke<'a>(
        &'a self,
        _ctx: &'a CommandContext<'a>,
        _state: &'a S,
    ) -> BoxFuture<'a, std::result::Result<CommandOutput, CommandRejection>> {
        let fut = (self)();
        Box::pin(async move { fut.await.into_command_outcome() })
    }
}

macro_rules! impl_typed_command_handler {
    ($($ty:ident),+) => {
        impl<S, F, Fut, Out, $($ty),+> TypedCommandHandler<S, ($($ty,)+)> for F
        where
            S: Send + Sync + 'static,
            F: Fn($($ty),+) -> Fut + Clone + Send + Sync + 'static,
            Fut: Future<Output = Out> + Send + 'static,
            Out: IntoCommandOutcome,
            $($ty: FromCommandContext<S> + 'static,)+
        {
            #[expect(non_snake_case, reason = "宏复用泛型类型名作为提取后的局部变量名")]
            fn invoke<'a>(
                &'a self,
                ctx: &'a CommandContext<'a>,
                state: &'a S,
            ) -> BoxFuture<'a, std::result::Result<CommandOutput, CommandRejection>> {
                Box::pin(async move {
                    $(
                        let $ty = $ty::from_command_context(ctx, state).await?;
                    )+
                    (self)($($ty),+).await.into_command_outcome()
                })
            }
        }
    };
}

impl_typed_command_handler!(T1);
impl_typed_command_handler!(T1, T2);
impl_typed_command_handler!(T1, T2, T3);
impl_typed_command_handler!(T1, T2, T3, T4);
impl_typed_command_handler!(T1, T2, T3, T4, T5);
impl_typed_command_handler!(T1, T2, T3, T4, T5, T6);
impl_typed_command_handler!(T1, T2, T3, T4, T5, T6, T7);
impl_typed_command_handler!(T1, T2, T3, T4, T5, T6, T7, T8);
impl_typed_command_handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9);
impl_typed_command_handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10);

struct ExtractedCommandHandler<S, H, E> {
    state: S,
    guards: Vec<Arc<dyn CommandGuard<S>>>,
    handler: H,
    _marker: std::marker::PhantomData<fn() -> E>,
}

#[async_trait]
impl<S, H, E> CommandHandler for ExtractedCommandHandler<S, H, E>
where
    S: Send + Sync + 'static,
    H: TypedCommandHandler<S, E>,
    E: Send + Sync + 'static,
{
    async fn handle(&self, bot: &Bot, event: &Event<'_>, data: MatchData) -> anyhow::Result<()> {
        let ctx = CommandContext::new(bot, event, &data);
        for guard in &self.guards {
            if let Err(rejection) = guard.check(&ctx, &self.state).await {
                return handle_rejection(bot, rejection).await;
            }
        }
        match self.handler.invoke(&ctx, &self.state).await {
            Ok(CommandOutput::None) => Ok(()),
            Ok(CommandOutput::Reply(message)) => {
                bot.send(message).await?;
                Ok(())
            }
            Err(rejection) => handle_rejection(bot, rejection).await,
        }
    }
}

async fn handle_rejection(bot: &Bot, rejection: CommandRejection) -> anyhow::Result<()> {
    match rejection {
        CommandRejection::Reply(message) => {
            bot.send(message).await?;
            Ok(())
        }
        CommandRejection::Silent => Ok(()),
        CommandRejection::Error(error) => Err(error),
    }
}

/// 声明式指令与跨平台触发规则分组构造器：共享状态、功能分组、默认权限/调度配置与前置守卫。
///
/// 组级声明的 `group`、`permission`、`priority`、`block`、`to_me` 与 `guard` 对组内指令和
/// 非指令触发器一致生效；单条回调（`command_with` / `keyword_with` / `regex_with` / `trigger_with`）
/// 中的显式设置始终优先覆写组默认值。面向全员的被动监听规则应放在独立分组中，或在回调内显式
/// 覆写 `.permission(PermissionLevel::Everyone)`，避免误继承管理员组权限与守卫。
pub struct CommandGroup<S = ()> {
    state: S,
    group: Option<String>,
    default_permission: PermissionLevel,
    default_chat_scope: CommandChatScope,
    default_priority: i32,
    default_block: Option<bool>,
    default_to_me: bool,
    default_strip_prefix: bool,
    guards: Vec<Arc<dyn CommandGuard<S>>>,
    commands: Vec<Command>,
    triggers: Vec<Trigger>,
}

impl<S> std::fmt::Debug for CommandGroup<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandGroup")
            .field("group", &self.group)
            .field("default_permission", &self.default_permission)
            .field("default_chat_scope", &self.default_chat_scope)
            .field("default_priority", &self.default_priority)
            .field("default_block", &self.default_block)
            .field("default_to_me", &self.default_to_me)
            .field("default_strip_prefix", &self.default_strip_prefix)
            .field("guard_count", &self.guards.len())
            .field("command_count", &self.commands.len())
            .field("trigger_count", &self.triggers.len())
            .finish_non_exhaustive()
    }
}

impl Default for CommandGroup<()> {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandGroup<()> {
    /// 创建无状态无名指令分组。
    pub fn new() -> Self {
        Self::with_state(())
    }

    /// 创建无状态命名指令分组（等价于 `CommandGroup::new().group(name)`）。
    pub fn named(name: impl Into<String>) -> Self {
        Self::new().group(name)
    }
}

impl<S: Clone + Send + Sync + 'static> CommandGroup<S> {
    /// 创建共享状态 `S` 的指令分组。
    pub fn with_state(state: S) -> Self {
        Self {
            state,
            group: None,
            default_permission: PermissionLevel::Everyone,
            default_chat_scope: CommandChatScope::All,
            default_priority: 0,
            default_block: None,
            default_to_me: false,
            default_strip_prefix: true,
            guards: Vec::new(),
            commands: Vec::new(),
            triggers: Vec::new(),
        }
    }

    /// 为本分组下所有后续指令与触发器设置功能分组名；空白字符串视为未分组。
    pub fn group(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.group = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// 为本分组下所有后续指令与非指令触发器设置默认最低聊天权限等级。
    ///
    /// 如需对全员开放被动监听（如违禁词检测），请单独建组或在回调内显式覆写
    /// `.permission(PermissionLevel::Everyone)`。
    pub fn permission(mut self, level: PermissionLevel) -> Self {
        self.default_permission = level;
        self
    }

    /// 为本分组下所有后续指令设置默认允许触发的聊天场景（`All` / `GroupOnly` / `PrivateOnly`）。
    pub fn chat_scope(mut self, scope: CommandChatScope) -> Self {
        self.default_chat_scope = scope;
        self
    }

    /// 为本分组下所有后续指令与触发器设置默认优先级（数值越小越先执行）。
    pub fn priority(mut self, priority: i32) -> Self {
        self.default_priority = priority;
        self
    }

    /// 为本分组下所有后续指令与触发器设置默认命中阻断行为。
    pub fn block(mut self, block: bool) -> Self {
        self.default_block = Some(block);
        self
    }

    /// 为本分组下所有后续指令与触发器设置默认是否要求 @ 机器人。
    pub fn to_me(mut self, to_me: bool) -> Self {
        self.default_to_me = to_me;
        self
    }

    /// 为本分组下所有后续指令设置默认是否剥离命令前缀。
    pub fn strip_prefix(mut self, strip_prefix: bool) -> Self {
        self.default_strip_prefix = strip_prefix;
        self
    }

    /// 挂载前置守卫（按添加顺序依次执行，对本分组内所有指令与非指令触发器一致生效）。
    pub fn guard(mut self, guard: impl CommandGuard<S> + 'static) -> Self {
        self.guards.push(Arc::new(guard));
        self
    }

    fn apply_command_defaults(&self, mut command: Command) -> Command {
        command = command
            .permission(self.default_permission)
            .chat_scope(self.default_chat_scope)
            .priority(self.default_priority)
            .block(self.default_block.unwrap_or(true))
            .to_me(self.default_to_me)
            .strip_prefix(self.default_strip_prefix);
        if let Some(group) = &self.group {
            command = command.group(group.clone());
        }
        command
    }

    fn apply_trigger_defaults(&self, mut trigger: Trigger) -> Trigger {
        trigger = trigger
            .priority(self.default_priority)
            .permission(self.default_permission)
            .block(self.default_block.unwrap_or(false))
            .to_me(self.default_to_me);
        if let Some(group) = &self.group {
            trigger = trigger.group(group.clone());
        }
        trigger
    }

    /// 构造一条已继承本分组默认分组名、权限、优先级与调度选项的底层 [`Command`]（便于在动态循环中逐条定制）。
    pub fn build_command(
        &self,
        pattern: impl Into<String>,
        handler: Arc<dyn crate::core::command::CommandHandler>,
    ) -> Command {
        self.apply_command_defaults(Command::new(pattern, handler))
    }

    /// 注册一条手写 [`CommandHandler`] 指令，自动继承本分组的默认分组名、权限与调度选项。
    pub fn raw_command(
        self,
        pattern: impl Into<String>,
        handler: Arc<dyn crate::core::command::CommandHandler>,
    ) -> Self {
        self.raw_command_with(pattern, handler, |cmd| cmd)
    }

    /// 注册一条手写 [`CommandHandler`] 指令并通过回调定制单条属性（回调中显式设置优先生效）。
    pub fn raw_command_with(
        mut self,
        pattern: impl Into<String>,
        handler: Arc<dyn crate::core::command::CommandHandler>,
        configure: impl FnOnce(Command) -> Command,
    ) -> Self {
        let command = self.build_command(pattern, handler);
        self.commands.push(configure(command));
        self
    }

    /// 注册一条指令。
    pub fn command<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.command_with(pattern, handler, |cmd| cmd)
    }

    /// 注册一条指令并通过回调自定义别名、描述、用法、权限或匹配方式。
    pub fn command_with<H, E>(
        mut self,
        pattern: impl Into<String>,
        handler: H,
        configure: impl FnOnce(Command) -> Command,
    ) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        let wrapped = Arc::new(ExtractedCommandHandler {
            state: self.state.clone(),
            guards: self.guards.clone(),
            handler,
            _marker: std::marker::PhantomData,
        });
        let command = self.apply_command_defaults(Command::new(pattern, wrapped));
        self.commands.push(configure(command));
        self
    }

    /// 注册跨平台非指令触发规则（支持关键词、正则、前缀、后缀、完全匹配、文件或任意消息）。
    pub fn trigger_with<H, E>(
        mut self,
        trigger_type: TriggerType,
        pattern: impl Into<String>,
        handler: H,
        configure: impl FnOnce(Trigger) -> Trigger,
    ) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        let wrapped = Arc::new(ExtractedCommandHandler {
            state: self.state.clone(),
            guards: self.guards.clone(),
            handler,
            _marker: std::marker::PhantomData,
        });
        let trigger = self.apply_trigger_defaults(Trigger::new(
            trigger_type,
            pattern,
            "",
            false,
            false,
            wrapped,
        ));
        self.triggers.push(configure(trigger));
        self
    }

    /// 注册跨平台关键词触发规则（默认不阻断，继承本分组的权限与守卫）。
    pub fn keyword<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.keyword_with(pattern, handler, |t| t)
    }

    /// 注册跨平台关键词触发规则并通过回调覆写阻断、权限或优先级等属性。
    pub fn keyword_with<H, E>(
        self,
        pattern: impl Into<String>,
        handler: H,
        configure: impl FnOnce(Trigger) -> Trigger,
    ) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::Keyword, pattern, handler, configure)
    }

    /// 注册跨平台正则触发规则（捕获组可通过 `MatchData` 读取，默认不阻断，继承本分组的权限与守卫）。
    pub fn regex<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.regex_with(pattern, handler, |t| t)
    }

    /// 注册跨平台正则触发规则并通过回调覆写阻断、权限或优先级等属性。
    pub fn regex_with<H, E>(
        self,
        pattern: impl Into<String>,
        handler: H,
        configure: impl FnOnce(Trigger) -> Trigger,
    ) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::Regex, pattern, handler, configure)
    }

    /// 注册跨平台前缀触发规则。
    pub fn prefix<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::Prefix, pattern, handler, |t| t)
    }

    /// 注册跨平台后缀触发规则。
    pub fn suffix<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::Suffix, pattern, handler, |t| t)
    }

    /// 注册跨平台完全匹配触发规则。
    pub fn fullmatch<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::FullMatch, pattern, handler, |t| t)
    }

    /// 注册跨平台文件扩展名触发规则（如 `"json"`、`"png"`）。
    pub fn file<H, E>(self, pattern: impl Into<String>, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.file_with(pattern, handler, |t| t)
    }

    /// 注册跨平台文件扩展名触发规则并通过回调覆写属性。
    pub fn file_with<H, E>(
        self,
        pattern: impl Into<String>,
        handler: H,
        configure: impl FnOnce(Trigger) -> Trigger,
    ) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::File, pattern, handler, configure)
    }

    /// 注册跨平台任意消息触发规则。
    pub fn on_message<H, E>(self, handler: H) -> Self
    where
        H: TypedCommandHandler<S, E>,
        E: Send + Sync + 'static,
    {
        self.trigger_with(TriggerType::Message, "", handler, |t| t)
    }

    /// 合并另一个分组生成的指令列表。
    pub fn extend(mut self, commands: impl IntoIterator<Item = Command>) -> Self {
        self.commands.extend(commands);
        self
    }

    /// 合并另一个分组生成的跨平台触发规则列表。
    pub fn extend_triggers(mut self, triggers: impl IntoIterator<Item = Trigger>) -> Self {
        self.triggers.extend(triggers);
        self
    }

    /// 产出所有注册完成的 [`Command`]。
    pub fn build(self) -> Vec<Command> {
        self.commands
    }

    /// 产出所有注册完成的跨平台 [`Trigger`]。
    pub fn build_triggers(self) -> Vec<Trigger> {
        self.triggers
    }

    /// 同时产出全部指令与跨平台触发规则（便于在 `Plugin::mount` 中一次性挂载）。
    pub fn build_parts(self) -> (Vec<Command>, Vec<Trigger>) {
        (self.commands, self.triggers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::WaitManager;
    use crate::core::event_bus::EventBus;
    use crate::core::onebot_client::ApiClient;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct TestState {
        calls: Arc<AtomicUsize>,
    }

    struct MustHaveArg;

    #[async_trait]
    impl FromCommandContext<TestState> for MustHaveArg {
        async fn from_command_context(
            ctx: &CommandContext<'_>,
            _state: &TestState,
        ) -> std::result::Result<Self, CommandRejection> {
            if ctx.args_str().is_empty() {
                Err(CommandRejection::Silent)
            } else {
                Ok(Self)
            }
        }
    }

    #[tokio::test]
    async fn command_group_invokes_extractors_and_guards() {
        async fn handler(
            CmdState(state): CmdState<TestState>,
            _must: MustHaveArg,
            SenderId(sender): SenderId,
            ParsedArg(num): ParsedArg<i64>,
        ) -> anyhow::Result<()> {
            assert_eq!(sender, "10001");
            assert_eq!(num, 42);
            state.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        let state = TestState::default();
        let commands = CommandGroup::with_state(state.clone())
            .group("demo")
            .command_with("calc", handler, |cmd| cmd.aliases(["c"]))
            .build();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].group.as_deref(), Some("demo"));
        assert_eq!(commands[0].aliases, vec!["c"]);

        let bot = Bot::new(
            1,
            Arc::new(EventBus::new()),
            Arc::new(WaitManager::new()),
            Arc::new(ApiClient::new()),
            None,
            None,
        );
        let raw = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 10001,
            "raw_message": "calc 42"
        });
        let event = Event::new(&raw);

        // 参数为空时静默拒绝执行
        commands[0]
            .handler
            .as_ref()
            .expect("command handler")
            .handle(&bot, &event, MatchData::new("calc".into()))
            .await
            .unwrap();
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);

        // 参数为 "42" 时正常执行
        commands[0]
            .handler
            .as_ref()
            .expect("command handler")
            .handle(
                &bot,
                &event,
                MatchData::new("calc 42".into()).with_args("42".into()),
            )
            .await
            .unwrap();
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn nuono_error_routes_to_internal_error_without_sending_chat_reply() {
        use std::sync::Mutex;

        struct RecordingSink(Mutex<Vec<Value>>);

        #[async_trait]
        impl crate::RuntimeActionSink for RecordingSink {
            async fn send_action(&self, action: Value) -> crate::NuonoResult<()> {
                self.0.lock().expect("锁未中毒").push(action);
                Ok(())
            }
        }

        async fn failing_handler() -> CommandResult {
            Err(crate::NuonoError::DatabaseQuery(
                "SELECT * FROM secret_credentials failed".into(),
            ))?;
            Ok(())
        }

        let sink = Arc::new(RecordingSink(Mutex::new(Vec::new())));
        let mut bot = Bot::new(
            1,
            Arc::new(EventBus::new()),
            Arc::new(WaitManager::new()),
            Arc::new(ApiClient::new()),
            None,
            Some(sink.clone()),
        );
        let raw = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 1,
            "group_id": 20002,
            "user_id": 10001,
            "raw_message": "fail"
        });
        bot.set_current_message(
            crate::api::bot::MessageContext::from_onebot_json(&raw).expect("valid message context"),
        );

        let commands = CommandGroup::new().command("fail", failing_handler).build();
        let err = commands[0]
            .handler
            .as_ref()
            .expect("command handler")
            .handle(&bot, &Event::new(&raw), MatchData::new("fail".into()))
            .await
            .expect_err("内部错误必须返回给宿主而非吞掉");
        assert!(err.to_string().contains("secret_credentials"));
        assert!(
            sink.0.lock().expect("锁未中毒").is_empty(),
            "NuonoError 转换为 CommandRejection 时绝不能向聊天群发送底层错误文本"
        );
    }

    #[test]
    fn trigger_inherits_group_permission_and_supports_per_trigger_override() {
        async fn noop() -> CommandResult {
            Ok(())
        }

        let (_, triggers) = CommandGroup::named("群务管理")
            .permission(PermissionLevel::GroupAdmin)
            .priority(5)
            .keyword("管理日志", noop)
            .keyword_with("违禁词", noop, |t| {
                t.permission(PermissionLevel::Everyone).block(true)
            })
            .file("json", noop)
            .build_parts();

        assert_eq!(triggers.len(), 3);
        assert_eq!(triggers[0].group.as_deref(), Some("群务管理"));
        assert_eq!(
            triggers[0].required_permission,
            Some(PermissionLevel::GroupAdmin)
        );
        assert!(!triggers[0].block);

        assert_eq!(triggers[1].pattern, "违禁词");
        assert_eq!(
            triggers[1].required_permission,
            Some(PermissionLevel::Everyone)
        );
        assert!(triggers[1].block);

        assert_eq!(triggers[2].trigger_type, TriggerType::File);
        assert_eq!(triggers[2].pattern, "json");
    }

    #[tokio::test]
    async fn rich_extractors_optional_wrapper_config_and_direct_reply_outputs_work() {
        use std::sync::Mutex;

        struct RecordingSink(Mutex<Vec<Value>>);

        #[async_trait]
        impl crate::RuntimeActionSink for RecordingSink {
            async fn send_action(&self, action: Value) -> crate::NuonoResult<()> {
                self.0.lock().expect("锁未中毒").push(action);
                Ok(())
            }
        }

        #[derive(Debug, Clone)]
        struct DemoCfg {
            tag: String,
        }

        impl crate::ConfigSchema for DemoCfg {
            fn get_schema() -> Vec<crate::PluginConfigField> {
                vec![crate::PluginConfigField::text(
                    "tag",
                    "标签",
                    "测试标签",
                    "v1",
                )]
            }

            fn decode_value(value: Value) -> crate::NuonoResult<Self> {
                Ok(Self {
                    tag: value
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("v1")
                        .to_owned(),
                })
            }
        }

        #[derive(Clone)]
        struct RichState {
            cfg: crate::LiveConfig<DemoCfg>,
        }

        impl HasLiveConfig<DemoCfg> for RichState {
            fn live_config(&self) -> &crate::LiveConfig<DemoCfg> {
                &self.cfg
            }
        }

        #[expect(clippy::too_many_arguments, reason = "覆盖 9 个提取器参数组合")]
        async fn inspect(
            CmdConfig(cfg): CmdConfig<DemoCfg>,
            sender: Sender,
            group: Option<Group>,
            BotScope(scope): BotScope,
            locale: crate::Locale,
            mentions: MentionedUsers,
            reply: Option<ReplyMessage>,
            images: InboundImages,
            ParsedArgs((day, count, note)): ParsedArgs<(u32, u32, Option<Rest>)>,
        ) -> CommandResult<String> {
            let group_id = group.as_deref().unwrap_or("private");
            let quoted = reply
                .as_ref()
                .and_then(|r| r.text.as_deref())
                .unwrap_or("-");
            let quoted_imgs = reply
                .as_ref()
                .map(|r| r.inbound_images().len())
                .unwrap_or(0);
            let note = note.as_deref().unwrap_or("-");
            Ok(format!(
                "{}|{}|{}|{}|{}|m={}|q={}|qi={}|i={}|{}:{}:{}",
                cfg.tag,
                sender.display_name,
                group_id,
                scope,
                locale.as_str(),
                mentions.len(),
                quoted,
                quoted_imgs,
                images.len(),
                day,
                count,
                note
            ))
        }

        let live = crate::LiveConfig::<DemoCfg>::default();
        live.bind_handle(crate::PluginConfigHandle::new(json!({ "tag": "live" })))
            .unwrap();
        let state = Arc::new(RichState { cfg: live });
        let commands = CommandGroup::with_state(state)
            .chat_scope(CommandChatScope::GroupOnly)
            .command("inspect", inspect)
            .build();
        assert_eq!(commands[0].chat_scope, CommandChatScope::GroupOnly);

        let sink = Arc::new(RecordingSink(Mutex::new(Vec::new())));
        let mut bot = Bot::new(
            10000,
            Arc::new(EventBus::new()),
            Arc::new(WaitManager::new()),
            Arc::new(ApiClient::new()),
            None,
            Some(sink.clone()),
        );
        let raw = json!({
            "post_type": "message",
            "platform": "onebot",
            "message_type": "group",
            "self_id": 10000,
            "group_id": 20002,
            "user_id": 10001,
            "message_id": "m-2",
            "raw_message": "inspect 3 9 hello world",
            "sender": { "user_id": 10001, "nickname": "原昵称", "card": "群名片", "role": "admin" },
            "route": { "platform": "onebot", "instance_id": "main", "bot_self_id": "10000" },
            "message": [
                {
                    "type": "reply",
                    "data": {
                        "id": "m-1",
                        "text": "原消息",
                        "images": ["https://example.com/quoted.png"]
                    }
                },
                { "type": "at", "data": { "qq": "30003" } },
                { "type": "image", "data": { "url": "https://example.com/top.png" } },
                { "type": "text", "data": { "text": "inspect 3 9 hello world" } }
            ]
        });
        bot.set_current_message(
            crate::api::bot::MessageContext::from_onebot_json(&raw).expect("valid message context"),
        );

        let event = Event::new(&raw).with_locale_context(crate::LocaleContext {
            locale: crate::Locale::En,
            source: crate::LocaleSource::User,
        });
        commands[0]
            .handler
            .as_ref()
            .expect("command handler")
            .handle(
                &bot,
                &event,
                MatchData::new("inspect".into()).with_args("3 9 hello world".into()),
            )
            .await
            .unwrap();

        let actions = sink.0.lock().expect("锁未中毒");
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0]["params"]["message"][0]["data"]["text"],
            "live|群名片|20002|onebot:main:10000|en|m=1|q=原消息|qi=1|i=1|3:9:hello world"
        );
    }

    #[tokio::test]
    async fn option_extractor_turns_reply_rejection_into_none_but_propagates_internal_errors() {
        #[derive(Debug)]
        struct InternalErrorExtractor;

        #[async_trait]
        impl FromCommandContext<()> for InternalErrorExtractor {
            async fn from_command_context(
                _ctx: &CommandContext<'_>,
                _state: &(),
            ) -> std::result::Result<Self, CommandRejection> {
                Err(CommandRejection::Error(anyhow::anyhow!("internal boom")))
            }
        }

        let bot = Bot::new(
            1,
            Arc::new(EventBus::new()),
            Arc::new(WaitManager::new()),
            Arc::new(ApiClient::new()),
            None,
            None,
        );
        let raw = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 10001,
            "raw_message": "hi"
        });
        let event = Event::new(&raw);
        let data = MatchData::new("hi".into());
        let ctx = CommandContext::new(&bot, &event, &data);

        let group = Option::<Group>::from_command_context(&ctx, &())
            .await
            .expect("私聊拒绝应转为 None");
        assert!(group.is_none());

        let err = Option::<InternalErrorExtractor>::from_command_context(&ctx, &())
            .await
            .expect_err("内部错误不能被 Option 静默吞掉");
        assert!(matches!(err, CommandRejection::Error(_)));
    }
}
