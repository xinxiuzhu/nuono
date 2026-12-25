//! 入站运行时事件上下文与统一出站回复构造。

use crate::core::{
    platform::UnifiedEvent, runtime_outbound::send_transport_runtime_action,
    transport::ActionTransport,
};
use crate::domain::DomainEvent;
use nuono_app::transport::TransportFrame;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::warn;

impl nuono_app::pipeline::StageContext for RuntimeEventContext<'_> {
    fn processing_state(&self) -> nuono_app::pipeline::ProcessingState {
        nuono_app::pipeline::ProcessingState {
            is_message: self.is_message,
            is_notice: self.is_notice,
            consumed: self.blocked,
        }
    }
}

/// 当前入站运行时事件上下文。
///
/// `event` 始终是供既有插件/触发器消费的 OneBot 形状 JSON：OneBot 入站时它基本是
/// 原包，其他平台则是有损兼容投影；原平台负载保存在 `UnifiedEvent::raw`，并同时写入
/// 兼容 JSON 的 `raw` 字段。`bot_sender` 与 `action_sink` 互斥地表示两种出站方式：前者
/// 把 OneBot action 写回同一 WebSocket，后者交给平台专用 sink 翻译并调用 HTTP API。
pub struct RuntimeEventContext<'a> {
    /// 在事件入口处解析一次，后续所有运行时阶段共用同一份语言上下文。
    pub locale: nuono_app::localization::LocaleContext,
    pub bot_id: i64,
    pub raw_text: &'a str,
    pub event: serde_json::Value,
    pub bot_sender: Option<mpsc::Sender<TransportFrame>>,
    pub action_sink: Option<Arc<dyn RuntimeActionSink>>,
    pub action_transport: Option<Arc<dyn ActionTransport>>,
    pub domain_event: Option<DomainEvent>,
    pub unified_event: Option<UnifiedEvent>,
    /// 交互懒创建解析出的内部用户 ID（群聊被动闲聊未触发交互时保持为 `None`）。
    pub resolved_user_id: Option<i64>,
    /// 交互懒创建解析出的平台身份主键 ID（`nuono_platform_identities.id`）。
    pub resolved_identity_id: Option<i64>,
    /// 经服务端核验的网页对话所属站点账号 ID（仅限已登录账号的网页私聊会话，测试沙盒与外部平台保持 `None`）。
    pub web_chat_account_id: Option<i64>,
    /// 消费语义，不是错误语义。置位后后续消息阶段不再运行；阶段返回 `Err` 本身不会
    /// 自动置位，runtime 调度器会记录错误并按 fail-open 方式继续。
    pub blocked: bool,
    pub is_message: bool,
    pub is_notice: bool,
    /// 当前会话被部署级服务准入策略拒绝，但消息命中了 `PluginRole::Service` 服务插件显式前缀，
    /// 仅允许该服务插件执行自助管理指令（如申请激活、查询状态），其他阶段与普通插件一律屏蔽。
    pub service_only: bool,
    /// 是否在 AI 自动回复时引用原消息（QQ 官机因平台协议限制始终保留关联）。
    pub quote_reply: bool,
    /// 插件与系统指令回复时是否引用原消息（由平台/单机消息策略决定，OneBot 默认关闭）。
    pub command_quote_reply: bool,
    /// 是否以平台原生 Markdown 发送 AI 回复（当前仅 QQ 官机生效）。
    pub markdown_reply: bool,
    /// 本消息累计的回复发送尝试与成功次数，不参与消费语义。
    pub reply_attempts: std::sync::atomic::AtomicUsize,
    pub reply_ok: std::sync::atomic::AtomicUsize,
}

impl RuntimeEventContext<'_> {
    pub(crate) fn reply_context(&self) -> RuntimeEventContext<'static> {
        RuntimeEventContext {
            locale: self.locale,
            bot_id: self.bot_id,
            raw_text: "",
            event: self.event.clone(),
            domain_event: self.domain_event.clone(),
            bot_sender: self.bot_sender.clone(),
            action_sink: self.action_sink.clone(),
            action_transport: self.action_transport.clone(),
            unified_event: None,
            resolved_user_id: self.resolved_user_id,
            resolved_identity_id: self.resolved_identity_id,
            web_chat_account_id: self.web_chat_account_id,
            blocked: false,
            is_message: true,
            is_notice: false,
            service_only: false,
            quote_reply: self.quote_reply,
            command_quote_reply: self.command_quote_reply,
            markdown_reply: self.markdown_reply,
            reply_attempts: std::sync::atomic::AtomicUsize::new(0),
            reply_ok: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) async fn send_text(&self, text: String, stage: &str) -> bool {
        use std::sync::atomic::Ordering;
        self.reply_attempts.fetch_add(1, Ordering::Relaxed);
        let ok = self.send_text_inner(text, stage).await;
        if ok {
            self.reply_ok.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    fn should_quote_reply(&self, stage: &str) -> bool {
        let is_qq_official = self
            .domain_event
            .as_ref()
            .is_some_and(|event| event.bot.platform() == &crate::domain::Platform::QqOfficial);
        if is_qq_official {
            return true;
        }
        if matches!(stage, "AgentRuntime" | "Assistant") {
            self.quote_reply
        } else {
            self.command_quote_reply
        }
    }

    pub(crate) async fn send_reply_text(&self, text: String, stage: &str) -> bool {
        let quote = self.should_quote_reply(stage);
        self.send_reply_text_with_quote(text, stage, quote).await
    }

    /// 按显式指定的引用决定发送回复文本（QQ 官机受平台协议限制仍强制关联）。
    pub(crate) async fn send_reply_text_with_quote(
        &self,
        text: String,
        stage: &str,
        quote: bool,
    ) -> bool {
        let is_qq_official = self
            .domain_event
            .as_ref()
            .is_some_and(|event| event.bot.platform() == &crate::domain::Platform::QqOfficial);
        let effective_quote = quote || is_qq_official;
        if self.markdown_reply
            && stage == "AgentRuntime"
            && is_qq_official
            && !text.trim().is_empty()
        {
            let mut action =
                self.build_text_reply_action_with_quote(String::new(), effective_quote);
            action["params"]["message"] = serde_json::json!([{
                "type": "markdown",
                "data": {"content": text}
            }]);
            return self.send_text(action.to_string(), stage).await;
        }
        self.send_text(
            self.build_text_reply_action_with_quote(text, effective_quote)
                .to_string(),
            stage,
        )
        .await
    }

    pub(crate) async fn send_reply_image(&self, bytes: &[u8], stage: &str) -> bool {
        let quote = self.should_quote_reply(stage);
        self.send_reply_image_with_quote(bytes, stage, quote).await
    }

    /// 按显式引用标志发送回复图片（紧跟正文发出的表情包可关闭引用，避免群聊重复出现引用条）。
    pub(crate) async fn send_reply_image_with_quote(
        &self,
        bytes: &[u8],
        stage: &str,
        quote: bool,
    ) -> bool {
        use base64::Engine;
        let is_qq_official = self
            .domain_event
            .as_ref()
            .is_some_and(|event| event.bot.platform() == &crate::domain::Platform::QqOfficial);
        let effective_quote = quote || is_qq_official;
        let mut action = self.build_text_reply_action_with_quote(String::new(), effective_quote);
        action["params"]["message"] = serde_json::json!([{
            "type": "image",
            "data": {"file": format!("base64://{}", base64::engine::general_purpose::STANDARD.encode(bytes))}
        }]);
        self.send_text(action.to_string(), stage).await
    }
    pub(crate) async fn send_reply_audio(&self, bytes: &[u8], stage: &str) -> bool {
        use base64::Engine;
        let mut action = self.build_text_reply_action_with_quote(String::new(), false);
        action["params"]["message"] = serde_json::json!([{
            "type": "record",
            "data": {"file": format!("base64://{}", base64::engine::general_purpose::STANDARD.encode(bytes))}
        }]);
        self.send_text(action.to_string(), stage).await
    }

    /// 通过当前机器人向指定平台原生用户 ID 发送主动私聊文本（用于站长异常告警，不复用原群聊引用上下文，也不计入触发回复计数）。
    pub(crate) async fn send_private_text_to(
        &self,
        native_user_id: &str,
        text: String,
        stage: &str,
    ) -> bool {
        let clean_uid = native_user_id.trim();
        if clean_uid.is_empty() || text.trim().is_empty() {
            return false;
        }
        let user_id_value = clean_uid
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(clean_uid.to_owned()));
        let action = serde_json::json!({
            "action": "send_private_msg",
            "reply_current": false,
            "params": {
                "message_type": "private",
                "user_id": user_id_value,
                "message": text,
            }
        });
        self.send_text_inner(action.to_string(), stage).await
    }

    async fn send_text_inner(&self, text: String, stage: &str) -> bool {
        if let (Some(action_transport), Some(domain_event)) =
            (&self.action_transport, &self.domain_event)
        {
            let action = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .filter(|value| value.get("action").is_some())
                .unwrap_or_else(|| self.build_text_reply_action(text));
            return send_transport_runtime_action(
                action_transport.as_ref(),
                &domain_event.bot,
                Some(domain_event),
                action,
                stage,
            )
            .await;
        }

        if let Some(sender) = &self.bot_sender {
            let action = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .filter(|value| value.get("action").is_some())
                .map(|mut value| {
                    self.apply_reply_context(&mut value);
                    value.to_string()
                })
                .unwrap_or(text);
            return sender.send(TransportFrame::Text(action)).await.is_ok();
        }

        let Some(action_sink) = &self.action_sink else {
            warn!(
                bot_id = %self.bot_id,
                stage,
                "运行时事件没有平台发送通道，跳过回复发送"
            );
            return false;
        };

        let action = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .filter(|value| value.get("action").is_some())
            .map(|mut value| {
                self.apply_reply_context(&mut value);
                value
            })
            .unwrap_or_else(|| self.build_text_reply_action(text));

        match action_sink.send_action(action).await {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    bot_id = %self.bot_id,
                    stage,
                    error = %e,
                    "运行时事件发送失败"
                );
                false
            }
        }
    }

    fn build_text_reply_action(&self, text: String) -> serde_json::Value {
        self.build_text_reply_action_with_quote(text, true)
    }

    fn build_text_reply_action_with_quote(&self, text: String, quote: bool) -> serde_json::Value {
        let message_type = self
            .event
            .get("message_type")
            .and_then(|m| m.as_str())
            .unwrap_or("private");
        let mut params = if message_type == "group" || message_type == "channel" {
            serde_json::json!({
                "message_type": message_type,
                "group_id": self.event.get("group_id").cloned().unwrap_or_else(|| serde_json::json!(0)),
                "message": text,
            })
        } else {
            serde_json::json!({
                "message_type": "private",
                "user_id": self.event.get("user_id").cloned().unwrap_or_else(|| serde_json::json!(0)),
                "message": text,
            })
        };
        if let Some(params_object) = params.as_object_mut() {
            Self::copy_reply_context_fields(&self.event, params_object, quote);
        }
        serde_json::json!({
            "action": "send_msg",
            "reply_current": quote,
            "params": params,
        })
    }

    pub(super) fn apply_reply_context(&self, action: &mut serde_json::Value) {
        let reply_current = action
            .get("reply_current")
            .and_then(serde_json::Value::as_bool);
        let Some(params) = action
            .get_mut("params")
            .and_then(|value| value.as_object_mut())
        else {
            return;
        };
        let has_explicit_target = [
            "user_id",
            "group_id",
            "channel_id",
            "guild_id",
            "chat_id",
            "openid",
            "group_openid",
        ]
        .iter()
        .any(|key| params.contains_key(*key));
        if reply_current.unwrap_or(!has_explicit_target) {
            Self::copy_reply_context_fields(&self.event, params, true);
        }
    }

    pub(crate) fn copy_reply_context_fields(
        event: &serde_json::Value,
        params: &mut serde_json::Map<String, serde_json::Value>,
        reply_current: bool,
    ) {
        for key in [
            "message_type",
            "user_id",
            "group_id",
            "channel_id",
            "guild_id",
            "chat_id",
        ] {
            if let Some(value) = event.get(key) {
                params
                    .entry(key.to_string())
                    .or_insert_with(|| value.clone());
            }
        }
        if !reply_current {
            return;
        }
        for key in ["openid", "group_openid", "event_id", "qq_target_type"] {
            if let Some(value) = event.get(key) {
                params
                    .entry(key.to_string())
                    .or_insert_with(|| value.clone());
            }
        }
        if let Some(message_id) = event.get("message_id") {
            params
                .entry("message_id".to_string())
                .or_insert_with(|| message_id.clone());
        }
        if let Some(context) = event.get("reply_context") {
            params
                .entry("reply_context".to_string())
                .or_insert_with(|| context.clone());
        }
    }
}

/// 非 OneBot 平台的出站边界。
///
/// runtime 内部仍生成 OneBot 兼容 action；sink 负责恢复平台原生目标 ID、接受必要的
/// 有损消息段降级，并把调用失败返回给当前阶段。该失败只影响发送结果，不会反向撤销
/// 已产生的插件、数据库或等待会话副作用。
pub use nuono_plugin::RuntimeActionSink;
