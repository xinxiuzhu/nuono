use crate::api::waiter::WaitManager;
use crate::core::event_bus::EventBus;
use crate::core::event_kernel::RuntimeActionSink;
use crate::core::onebot_client::ApiClient;
use crate::core::{
    HostLogLevel, HostLogRecord, RuntimeActionReceipt, RuntimeActionRouter, RuntimeBotRoute,
};
use crate::error::{NuonoError, Result};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
mod actions;
mod message;
#[path = "bot_rich.rs"]
mod rich;
#[cfg(test)]
mod tests;

pub use message::{MessageTarget, NativeMessage, SendableMessage, TargetSendParams};

/// 消息上下文 — 协议无关的目标信息
#[derive(Debug, Clone)]
pub struct MessageContext {
    pub self_id: i64,
    pub user_id: i64,
    pub group_id: Option<i64>,
    pub channel_id: Option<String>,
    pub message_id: String,
    pub raw_message: String,
    pub message_type: String,
    /// 平台原生字符串目标和被动回复字段。
    pub reply_context: Value,
}

impl MessageContext {
    fn json_id_to_string(v: Option<&Value>) -> Option<String> {
        v.and_then(|id| {
            id.as_str()
                .map(str::to_string)
                .or_else(|| id.as_i64().map(|id| id.to_string()))
                .or_else(|| id.as_u64().map(|id| id.to_string()))
        })
    }

    fn non_empty_json_id(v: Option<&Value>) -> Option<String> {
        Self::json_id_to_string(v).and_then(|id| {
            let trimmed = id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
    }

    /// 返回当前消息发送者在原平台的字符串身份标识。
    ///
    /// 依次读取 `reply_context` 中的 `openid`、`user_id`（忽略空白），均不存在时回退为 `self.user_id`。
    /// 适合直接传入 [`crate::MessageSegment::at_user`]，避免插件手写跨平台字段判断。
    #[must_use]
    pub fn native_sender_id(&self) -> String {
        self.reply_context
            .as_object()
            .and_then(|context| {
                Self::non_empty_json_id(context.get("openid"))
                    .or_else(|| Self::non_empty_json_id(context.get("user_id")))
            })
            .unwrap_or_else(|| self.user_id.to_string())
    }

    /// 从原始 JSON 构造（OneBot 格式）
    pub fn from_onebot_json(v: &Value) -> Option<Self> {
        let post_type = v.get("post_type").and_then(|p| p.as_str())?;
        if post_type != "message" {
            return None;
        }
        let mut reply_context = serde_json::Map::new();
        for key in [
            "route",
            "user_id",
            "group_id",
            "channel_id",
            "guild_id",
            "chat_id",
            "openid",
            "group_openid",
            "event_id",
            "qq_target_type",
        ] {
            if let Some(value) = v.get(key) {
                reply_context.insert(key.to_string(), value.clone());
            }
        }
        if let Some(context) = v.get("reply_context").and_then(Value::as_object) {
            reply_context.extend(context.clone());
        }
        Some(Self {
            self_id: v.get("self_id").and_then(|id| id.as_i64()).unwrap_or(0),
            user_id: v.get("user_id").and_then(|id| id.as_i64()).unwrap_or(0),
            group_id: v.get("group_id").and_then(|id| id.as_i64()),
            channel_id: Self::json_id_to_string(v.get("channel_id")),
            message_id: Self::json_id_to_string(v.get("message_id")).unwrap_or_default(),
            raw_message: v
                .get("raw_message")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string(),
            message_type: v
                .get("message_type")
                .and_then(|m| m.as_str())
                .unwrap_or("private")
                .to_string(),
            reply_context: Value::Object(reply_context),
        })
    }

    /// 从 onebot::Message 转换（兼容旧触发器系统）
    pub fn from_onebot_message(msg: &crate::onebot::Message) -> Self {
        match msg {
            crate::onebot::Message::GroupMessage(gm) => Self {
                self_id: gm.self_id,
                user_id: gm.user_id,
                group_id: Some(gm.group_id),
                channel_id: None,
                message_id: gm.message_id.to_string(),
                raw_message: gm.raw_message.clone(),
                message_type: "group".into(),
                reply_context: Value::Null,
            },
            crate::onebot::Message::PrivateMessage(pm) => Self {
                self_id: pm.self_id,
                user_id: pm.user_id,
                group_id: None,
                channel_id: None,
                message_id: pm.message_id.to_string(),
                raw_message: pm.raw_message.clone(),
                message_type: "private".into(),
                reply_context: Value::Null,
            },
        }
    }
}

/// Bot API 实例
#[derive(Clone)]
pub struct Bot {
    pub self_id: i64,
    pub event_bus: Arc<EventBus>,
    pub wait_manager: Arc<WaitManager>,
    pub api_client: Arc<ApiClient>,
    pub msg_tx: Option<tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>>,
    pub action_sink: Option<Arc<dyn RuntimeActionSink>>,
    pub action_router: Option<Arc<RuntimeActionRouter>>,
    /// 当前消息上下文
    pub current_message: Option<MessageContext>,
    wait_owner: Option<String>,
    wait_permission: Option<crate::core::command::PermissionLevel>,
}

impl std::fmt::Debug for Bot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bot")
            .field("self_id", &self.self_id)
            .field("has_msg_tx", &self.msg_tx.is_some())
            .field("has_action_sink", &self.action_sink.is_some())
            .field("has_action_router", &self.action_router.is_some())
            .field("current_message", &self.current_message)
            .field("wait_owner", &self.wait_owner)
            .field("wait_permission", &self.wait_permission)
            .finish_non_exhaustive()
    }
}

impl Bot {
    /// 回复生成的图片，不需要插件作者手工编码 base64 或拼平台上传参数。
    pub async fn send_image(&self, image: impl Into<crate::ImageSource>) -> Result<()> {
        let segment = image
            .into()
            .into_segment()
            .await
            .map_err(|e| NuonoError::MessageSend(e.to_string()))?;
        self.send(vec![segment]).await
    }

    /// 给指定会话主动发图，沿用普通主动发送的路由和回执。
    pub async fn send_image_routed(
        &self,
        target: &crate::RuntimeMessageTarget,
        image: impl Into<crate::ImageSource>,
    ) -> Result<RuntimeActionReceipt> {
        let segment = image
            .into()
            .into_segment()
            .await
            .map_err(|e| NuonoError::MessageSend(e.to_string()))?;
        self.send_routed(target, vec![segment]).await
    }
    /// 创建新的 Bot 实例
    pub fn new(
        self_id: i64,
        event_bus: Arc<EventBus>,
        wait_manager: Arc<WaitManager>,
        api_client: Arc<ApiClient>,
        msg_tx: Option<tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>>,
        action_sink: Option<Arc<dyn RuntimeActionSink>>,
    ) -> Self {
        Self {
            self_id,
            event_bus,
            wait_manager,
            api_client,
            msg_tx,
            action_sink,
            action_router: None,
            current_message: None,
            wait_owner: None,
            wait_permission: None,
        }
    }

    /// 附加进程级共享的精确字符串动作路由器，供插件跨平台主动调用 API。
    pub fn with_action_router(mut self, action_router: Arc<RuntimeActionRouter>) -> Self {
        self.action_router = Some(action_router);
        self
    }

    /// 设置由宿主注入的交互等待归属插件与权限要求（克隆给回调处理函数的 `Bot` 会继承此配置）。
    pub fn with_wait_owner(
        mut self,
        plugin: impl Into<String>,
        permission: Option<crate::core::command::PermissionLevel>,
    ) -> Self {
        self.wait_owner = Some(plugin.into());
        self.wait_permission = permission;
        self
    }

    /// 通过宿主的日志订阅器输出插件结构化日志。
    ///
    /// `fields` 通常应为 JSON 对象；若传入其他 JSON 类型也会原样记录，
    /// 确保插件日志绝不会因为字段结构不符而丢失或报错。
    pub fn host_log(
        &self,
        level: HostLogLevel,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        router.log(
            HostLogRecord::new(level, target, message)
                .with_plugin(self.wait_owner.clone())
                .with_fields(fields),
        );
        Ok(())
    }

    pub fn host_trace(
        &self,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        self.host_log(HostLogLevel::Trace, target, message, fields)
    }

    pub fn host_debug(
        &self,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        self.host_log(HostLogLevel::Debug, target, message, fields)
    }

    pub fn host_info(
        &self,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        self.host_log(HostLogLevel::Info, target, message, fields)
    }

    pub fn host_warn(
        &self,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        self.host_log(HostLogLevel::Warn, target, message, fields)
    }

    pub fn host_error(
        &self,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Value,
    ) -> Result<()> {
        self.host_log(HostLogLevel::Error, target, message, fields)
    }

    /// 返回当前已连接到宿主运行时的所有活跃 Bot 路由。
    pub fn connected_routes(&self) -> Result<Vec<RuntimeBotRoute>> {
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        Ok(router.connected_routes())
    }

    /// 按精确的平台原生 Bot 身份字符串路由一次“只发不取回执”（fire-and-forget）的平台动作。
    pub async fn notify_routed(&self, route: &RuntimeBotRoute, action: Value) -> Result<()> {
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        crate::core::action_log::scope(self.wait_owner.clone(), router.notify(route, action)).await
    }

    /// 按指定路由调用平台动作并返回适配器响应的原始 JSON。
    pub async fn call_routed(&self, route: &RuntimeBotRoute, action: Value) -> Result<Value> {
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        crate::core::action_log::scope(self.wait_owner.clone(), router.call(route, action)).await
    }

    /// 按指定路由调用平台动作，提取精确的平台原生消息 ID 列表并保留原始回包数据。
    pub async fn call_routed_receipt(
        &self,
        route: &RuntimeBotRoute,
        action: Value,
    ) -> Result<RuntimeActionReceipt> {
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        crate::core::action_log::scope(self.wait_owner.clone(), router.call_receipt(route, action))
            .await
    }

    /// 主动跨平台发送消息：不依赖当前消息上下文、不使用数字 ID、不让插件拼
    /// 适配器特定操作。
    ///
    /// 框架依据 `target.route.platform` 生成各 sink 能解析的规范 `send_msg` action，
    /// 走 [`Self::call_routed_receipt`] 路由到注册的 bot 实例。离线路由返回
    /// [`NuonoError::Connection`]；成功时 receipt 保留精确的字符串 message IDs 与
    /// 原始回包。
    pub async fn send_routed(
        &self,
        target: &crate::api::routed::RuntimeMessageTarget,
        message: impl Into<SendableMessage>,
    ) -> Result<RuntimeActionReceipt> {
        target.validate()?;
        let (message, degradations) = self.prepare_rich(Some(target), message.into()).await?;
        let action = crate::api::routed::build_send_msg_action_owned(
            &target.route.platform,
            target,
            message,
        )?;
        let mut receipt = self.call_routed_receipt(&target.route, action).await?;
        receipt.degradations.extend(degradations);
        Ok(receipt)
    }

    /// 主动发送消息但不等待平台回执：适合 OneBot 等只确认投递、未必返回
    /// `call_action` receipt 的适配器。发送动作仍由框架统一构造，不让插件拼平台字段。
    pub async fn send_routed_notify(
        &self,
        target: &crate::api::routed::RuntimeMessageTarget,
        message: impl Into<SendableMessage>,
    ) -> Result<()> {
        target.validate()?;
        let (message, _) = self.prepare_rich(Some(target), message.into()).await?;
        let action = crate::api::routed::build_send_msg_action_owned(
            &target.route.platform,
            target,
            message,
        )?;
        self.notify_routed(&target.route, action).await
    }

    /// 执行强类型领域动作，完整保留身份体系（scheme）与命名空间（namespace）。
    /// 由精确路由定位当前已注册的连接；鉴权、审计、适配器作用域校验和超时取消均走标准强类型动作通道。
    pub async fn call_native_routed(
        &self,
        route: &RuntimeBotRoute,
        action: crate::domain::OutboundAction,
    ) -> Result<RuntimeActionReceipt> {
        let (action, degradations) = self.prepare_native_rich(route, action).await?;
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        let bot = crate::core::runtime_transport::route_identity(route)
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let mut receipt = crate::core::action_log::scope(
            self.wait_owner.clone(),
            router.call_typed_routed(
                route,
                nuono_app::transport::TransportAction::new(bot, action),
            ),
        )
        .await?;
        receipt.degradations.extend(degradations);
        Ok(receipt)
    }

    /// 发送无需等待回执的强类型原生领域动作。
    pub async fn notify_native_routed(
        &self,
        route: &RuntimeBotRoute,
        action: crate::domain::OutboundAction,
    ) -> Result<()> {
        let (action, _) = self.prepare_native_rich(route, action).await?;
        let router = self
            .action_router
            .as_ref()
            .ok_or(NuonoError::MessageChannelNotSet)?;
        let bot = crate::core::runtime_transport::route_identity(route)
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
        crate::core::action_log::scope(
            self.wait_owner.clone(),
            router.notify_typed_routed(
                route,
                nuono_app::transport::TransportAction::new(bot, action),
            ),
        )
        .await
    }

    pub async fn send_native_routed(
        &self,
        route: &RuntimeBotRoute,
        target: &crate::domain::DeliveryTarget,
        message: impl Into<NativeMessage>,
    ) -> Result<RuntimeActionReceipt> {
        self.call_native_routed(
            route,
            crate::domain::OutboundAction::SendMessage {
                target: target.clone(),
                segments: message.into().into_segments(),
                reply_to: None,
            },
        )
        .await
    }

    pub async fn send_native_routed_notify(
        &self,
        route: &RuntimeBotRoute,
        target: &crate::domain::DeliveryTarget,
        message: impl Into<NativeMessage>,
    ) -> Result<()> {
        self.notify_native_routed(
            route,
            crate::domain::OutboundAction::SendMessage {
                target: target.clone(),
                segments: message.into().into_segments(),
                reply_to: None,
            },
        )
        .await
    }

    /// 发送消息（回复原消息源）
    pub async fn send(&self, message: impl Into<SendableMessage>) -> Result<()> {
        let (msg, _) = self.prepare_rich(None, message.into()).await?;
        let quote = self.should_quote_reply().await;
        let api_call_json = self.build_reply_api_call_with_quote(msg, quote)?;

        // 优先走宿主装配的统一出站通道（ActionTransport / RuntimeActionSink）；
        // 仅在独立单测或未装配 sink 时回退到原始 WebSocket 帧通道。
        if self.action_sink.is_some() {
            self.send_action_json(&api_call_json).await?;
        } else if let Some(tx) = &self.msg_tx {
            if let Err(e) = tx
                .send(nuono_app::transport::TransportFrame::Text(
                    api_call_json.clone(),
                ))
                .await
            {
                tracing::error!(
                    error = %e,
                    bot_id = %self.self_id,
                    "message send failed"
                );
                return Err(NuonoError::MessageSend(e.to_string()));
            }
            tracing::debug!(
                bot_id = %self.self_id,
                action = "send_message",
                "message sent"
            );
        } else {
            return Err(NuonoError::MessageChannelNotSet);
        }

        Ok(())
    }

    async fn send_action_json(&self, api_call_json: &str) -> Result<()> {
        let Some(action_sink) = &self.action_sink else {
            tracing::warn!(
                bot_id = %self.self_id,
                "message channel not set"
            );
            return Err(NuonoError::MessageChannelNotSet);
        };
        let action: Value = serde_json::from_str(api_call_json)?;
        crate::core::action_log::scope(self.wait_owner.clone(), action_sink.send_action(action))
            .await
    }

    async fn send_action_value(&self, action: &str, params: Value) -> Result<()> {
        let Some(action_sink) = &self.action_sink else {
            return Err(NuonoError::MessageChannelNotSet);
        };
        crate::core::action_log::scope(
            self.wait_owner.clone(),
            action_sink.send_action(json!({
                "action": action,
                "params": params,
            })),
        )
        .await
    }

    async fn call_action_value(&self, action: &str, params: Value) -> Result<Value> {
        let Some(action_sink) = &self.action_sink else {
            return Err(NuonoError::MessageChannelNotSet);
        };
        crate::core::action_log::scope(
            self.wait_owner.clone(),
            action_sink.call_action(json!({
                "action": action,
                "params": params,
            })),
        )
        .await
    }

    /// 触发型 action（无需返回值）的统一出口：优先走统一出站 sink，缺失时回退直连 WS。
    async fn fire(&self, action: &str, params: Value) -> Result<()> {
        if self.action_sink.is_some() {
            self.send_action_value(action, params).await
        } else if let Some(tx) = &self.msg_tx {
            crate::core::action_log::scope(
                self.wait_owner.clone(),
                self.api_client.send(action, params, tx),
            )
            .await
            .map_err(|e| NuonoError::MessageSend(e.to_string()))
        } else {
            Err(NuonoError::MessageChannelNotSet)
        }
    }

    /// 查询型 action（需要返回值）的统一出口：优先走统一出站 sink，缺失时回退直连 WS。
    async fn query(&self, action: &str, params: Value) -> Result<Value> {
        if self.action_sink.is_some() {
            self.call_action_value(action, params).await
        } else if let Some(tx) = &self.msg_tx {
            crate::core::action_log::scope(
                self.wait_owner.clone(),
                self.api_client.call(action, params, tx),
            )
            .await
            .map_err(|e| NuonoError::MessageSend(e.to_string()))
        } else {
            Err(NuonoError::MessageChannelNotSet)
        }
    }

    /// 列表型查询：返回值不是数组时降级为空列表，与既有列表方法一致。
    async fn query_list(&self, action: &str, params: Value) -> Result<Vec<Value>> {
        let resp = self.query(action, params).await?;
        Ok(resp.as_array().cloned().unwrap_or_default())
    }

    /// 构造回复消息的 API 调用
    #[cfg(test)]
    fn build_reply_api_call(&self, message: SendableMessage) -> Result<String> {
        self.build_reply_api_call_with_quote(message, true)
    }

    fn build_reply_api_call_with_quote(
        &self,
        message: SendableMessage,
        quote: bool,
    ) -> Result<String> {
        let ctx = self
            .current_message
            .as_ref()
            .ok_or(NuonoError::MessageContextNotSet)?;

        let msg = message.into_json();
        let mut params = serde_json::Map::with_capacity(6);
        let action = match ctx.message_type.as_str() {
            "group" => {
                params.insert("group_id".into(), json!(ctx.group_id.unwrap_or(0)));
                "send_group_msg"
            }
            "channel" => {
                params.insert(
                    "channel_id".into(),
                    json!(
                        ctx.channel_id
                            .clone()
                            .unwrap_or_else(|| ctx.user_id.to_string())
                    ),
                );
                "send_guild_channel_msg"
            }
            _ => {
                params.insert("user_id".into(), json!(ctx.user_id));
                "send_private_msg"
            }
        };
        params.insert("message".into(), msg);

        if let Some(channel_id) = &ctx.channel_id {
            params.insert("channel_id".into(), json!(channel_id));
        }
        if let Some(context) = ctx.reply_context.as_object() {
            for (key, value) in context {
                if key != "route" {
                    params.insert(key.clone(), value.clone());
                }
            }
        }
        params.insert("message_id".into(), json!(ctx.message_id));
        if let Some(mut context) = ctx.reply_context.as_object().cloned() {
            context.remove("route");
            params.insert("reply_context".into(), Value::Object(context));
        }

        let mut api_call = serde_json::Map::with_capacity(3);
        api_call.insert("action".into(), json!(action));
        api_call.insert("reply_current".into(), json!(quote));
        api_call.insert("params".into(), Value::Object(params));

        Ok(serde_json::to_string(&Value::Object(api_call))?)
    }

    /// 设置当前消息上下文
    pub fn set_current_message(&mut self, ctx: MessageContext) {
        self.current_message = Some(ctx);
    }

    /// 清除当前消息
    pub fn clear_current_message(&mut self) {
        self.current_message = None;
    }

    /// 设置消息发送通道
    pub fn set_msg_tx(
        &mut self,
        tx: tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    ) {
        self.msg_tx = Some(tx);
    }

    /// 发送到指定目标
    pub async fn send_to(
        &self,
        target: MessageTarget,
        message: impl Into<SendableMessage>,
    ) -> Result<()> {
        let rich_target = self.rich_reply_target().map(|mut route| {
            route.kind = match &target {
                MessageTarget::User(id) => crate::api::routed::RuntimeTargetKind::Private {
                    user_id: id.to_string(),
                },
                MessageTarget::Group(id) => crate::api::routed::RuntimeTargetKind::Group {
                    group_id: id.to_string(),
                },
                MessageTarget::Channel(guild, id) => {
                    crate::api::routed::RuntimeTargetKind::Channel {
                        channel_id: id.to_string(),
                        parent: Some(guild.to_string()),
                    }
                }
            };
            route
        });
        let (msg, _) = self
            .prepare_rich(rich_target.as_ref(), message.into())
            .await?;
        let msg = msg.into_json();
        let (action, params) = match target {
            MessageTarget::User(user_id) => (
                "send_private_msg",
                json!({
                    "user_id": user_id,
                    "message": msg
                }),
            ),
            MessageTarget::Group(group_id) => (
                "send_group_msg",
                json!({
                    "group_id": group_id,
                    "message": msg
                }),
            ),
            MessageTarget::Channel(guild_id, channel_id) => (
                "send_guild_channel_msg",
                json!({
                    "guild_id": guild_id,
                    "channel_id": channel_id,
                    "message": msg
                }),
            ),
        };

        self.fire(action, params).await
    }

    /// 等待用户回复
    pub async fn wait_for_reply(&self, timeout: Duration) -> Result<Value> {
        self.prepare_reply_wait(timeout, crate::api::waiter::ReplyWaitMode::Single)?
            .receive(timeout)
            .await
    }

    /// 等待回复并保留这条新消息的原生身份与语言快照；原始 JSON 不增加内部字段。
    pub async fn wait_for_reply_event(
        &self,
        timeout: Duration,
    ) -> Result<crate::api::waiter::WaitEvent> {
        self.prepare_reply_event_wait(timeout, crate::api::waiter::ReplyWaitMode::Single)?
            .receive(timeout)
            .await
    }

    /// 在发送交互提示消息前预先注册回复等待，避免因用户秒回而漏收消息。
    pub fn prepare_reply_wait(
        &self,
        timeout: Duration,
        mode: crate::api::waiter::ReplyWaitMode,
    ) -> Result<crate::api::waiter::WaitRegistration<Value>> {
        let mut waiter = self.reply_waiter()?;
        waiter.set_mode(mode);
        waiter.try_register(timeout)
    }

    /// 在发送交互提示消息前预先注册回复事件等待，保留新回复的原生领域身份与语言设置。
    /// 取消或丢弃该注册句柄只会撤销当前这一次等待，不会误伤后续新注册的等待。
    pub fn prepare_reply_event_wait(
        &self,
        timeout: Duration,
        mode: crate::api::waiter::ReplyWaitMode,
    ) -> Result<crate::api::waiter::WaitRegistration<crate::api::waiter::WaitEvent>> {
        let mut waiter = self.reply_waiter()?;
        waiter.set_mode(mode);
        waiter.try_register_event(timeout)
    }

    fn reply_waiter(&self) -> Result<crate::api::waiter::Waiter> {
        let plugin = self
            .wait_owner
            .as_ref()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| NuonoError::Other("等待回复需要宿主提供插件归属".into()))?;
        let ctx = self
            .current_message
            .as_ref()
            .ok_or(NuonoError::MessageContextNotSet)?;

        let native = ctx.reply_context.as_object();
        let user_id = native
            .and_then(|context| context.get("user_id").or_else(|| context.get("openid")))
            .and_then(|value| MessageContext::json_id_to_string(Some(value)))
            .unwrap_or_else(|| ctx.user_id.to_string());
        let group_id = native
            .and_then(|context| {
                context
                    .get("group_id")
                    .or_else(|| context.get("group_openid"))
            })
            .and_then(|value| MessageContext::json_id_to_string(Some(value)))
            .or_else(|| ctx.group_id.map(|id| id.to_string()))
            .or_else(|| {
                (ctx.message_type == "channel")
                    .then(|| ctx.channel_id.clone())
                    .flatten()
            });
        let session_id = match &group_id {
            Some(group_id) => format!("{}:{}:{}", self.self_id, group_id, user_id),
            None => format!("{}:private:{}", self.self_id, user_id),
        };

        Ok(
            crate::api::waiter::Waiter::new(session_id, self.wait_manager.clone()).with_scope(
                crate::api::waiter::WaitScope {
                    route: native
                        .and_then(|context| context.get("route"))
                        .cloned()
                        .and_then(|route| serde_json::from_value(route).ok()),
                    plugin_name: Some(plugin.clone()),
                    required_permission: self.wait_permission,
                    bot_id: self.self_id,
                    user_id,
                    group_id,
                    multiply: false,
                },
            ),
        )
    }
}
