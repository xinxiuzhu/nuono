//! 入站运行时事件上下文与统一强类型出站回复构造。

use crate::core::{
    model::{FileSource, MessageSegment},
    runtime_outbound::{
        current_reply_target, fallback_bot_identity, private_target_for_native_user,
        send_runtime_action, send_transport_outbound_action,
    },
    transport::ActionTransport,
};
use crate::domain::{DomainEvent, NativeId, OutboundAction};
use std::sync::Arc;
use tracing::warn;

impl nuono_app::pipeline::StageContext for RuntimeEventContext {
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
/// 领域模型 `domain_event` 是平台无关的权威入站表示，所有出站动作统一通过单一的
/// `action_transport` 发送；`event` 仅保留给尚未完全脱离 JSON 访问器的插件与触发器读取。
pub struct RuntimeEventContext {
    /// 在事件入口处解析一次，后续所有运行时阶段共用同一份语言上下文。
    pub locale: nuono_app::localization::LocaleContext,
    pub bot_id: i64,
    pub event: serde_json::Value,
    pub action_transport: Option<Arc<dyn ActionTransport>>,
    pub domain_event: Option<DomainEvent>,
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
    /// 当前事件在已挂载运行时配置作用域内的前缀路由缓存，避免各阶段重复查表。
    pub cached_message_route: Option<crate::core::plugin_host::PluginMessageRoute>,
    /// 本条事件已评估的发言者权限快照，供 PluginHost 与 TriggerDispatch 共享，避免重复评估。
    pub cached_actor_permission: Option<crate::core::permission::ActorPermission>,
    /// 在入站群访问检查阶段已解析出的内部群主键 ID，供后续 AI 阶段直接复用。
    pub resolved_group_id: Option<i64>,
}

impl RuntimeEventContext {
    pub(crate) fn reply_context(&self) -> RuntimeEventContext {
        RuntimeEventContext {
            locale: self.locale,
            bot_id: self.bot_id,
            event: self.event.clone(),
            domain_event: self.domain_event.clone(),
            action_transport: self.action_transport.clone(),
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
            cached_message_route: None,
            cached_actor_permission: self.cached_actor_permission,
            resolved_group_id: self.resolved_group_id,
        }
    }

    /// 直接发送插件返回的结构化 JSON 动作包（免去字符串序列化与反序列化往返）。
    pub(crate) async fn send_action(&self, action: serde_json::Value, stage: &str) -> bool {
        use std::sync::atomic::Ordering;
        self.reply_attempts.fetch_add(1, Ordering::Relaxed);
        let ok = send_runtime_action(
            self.bot_id,
            self.action_transport.as_ref(),
            self.domain_event.as_ref(),
            &self.event,
            action,
            stage,
        )
        .await;
        if ok {
            self.reply_ok.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    async fn send_outbound(&self, outbound: OutboundAction, stage: &str) -> bool {
        use std::sync::atomic::Ordering;
        self.reply_attempts.fetch_add(1, Ordering::Relaxed);
        let ok = self.send_outbound_inner(outbound, stage).await;
        if ok {
            self.reply_ok.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    async fn send_outbound_inner(&self, outbound: OutboundAction, stage: &str) -> bool {
        let Some(action_transport) = &self.action_transport else {
            warn!(
                bot_id = %self.bot_id,
                stage,
                "运行时事件没有平台发送通道，跳过回复发送"
            );
            return false;
        };
        let Some(bot) = fallback_bot_identity(self.domain_event.as_ref(), &self.event, self.bot_id)
        else {
            warn!(
                bot_id = %self.bot_id,
                stage,
                "运行时事件无法解析机器人身份，跳过回复发送"
            );
            return false;
        };
        send_transport_outbound_action(action_transport.as_ref(), &bot, outbound, stage).await
    }

    fn current_reply_message_id(&self) -> Option<NativeId> {
        self.domain_event
            .as_ref()
            .and_then(DomainEvent::message)
            .map(|message| message.message_id.clone())
            .or_else(|| {
                let value = self.event.get("message_id")?;
                let id = match value {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Number(num) => num.to_string(),
                    _ => return None,
                };
                NativeId::new(id).ok()
            })
    }

    fn build_reply_outbound(
        &self,
        segments: Vec<MessageSegment>,
        quote: bool,
        stage: &str,
    ) -> Option<OutboundAction> {
        let bot = fallback_bot_identity(self.domain_event.as_ref(), &self.event, self.bot_id);
        let target =
            match current_reply_target(self.domain_event.as_ref(), bot.as_ref(), &self.event) {
                Ok(target) => target,
                Err(error) => {
                    warn!(bot_id = %self.bot_id, stage, error, "运行时回复缺少有效发送目标");
                    return None;
                }
            };
        let reply_to = quote.then(|| self.current_reply_message_id()).flatten();
        Some(OutboundAction::SendMessage {
            target,
            segments,
            reply_to,
        })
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
        let segment = if self.markdown_reply
            && stage == "AgentRuntime"
            && is_qq_official
            && !text.trim().is_empty()
        {
            MessageSegment::Unknown {
                kind: "markdown".to_owned(),
                data: serde_json::json!({ "content": text }),
            }
        } else {
            MessageSegment::text(text)
        };
        let Some(outbound) = self.build_reply_outbound(vec![segment], effective_quote, stage)
        else {
            self.reply_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        self.send_outbound(outbound, stage).await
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
        let segment = MessageSegment::Image {
            source: FileSource::Base64(format!(
                "base64://{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )),
            id: None,
        };
        let Some(outbound) = self.build_reply_outbound(vec![segment], effective_quote, stage)
        else {
            self.reply_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        self.send_outbound(outbound, stage).await
    }

    pub(crate) async fn send_reply_audio(&self, bytes: &[u8], stage: &str) -> bool {
        use base64::Engine;
        let segment = MessageSegment::Record {
            source: FileSource::Base64(format!(
                "base64://{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )),
        };
        let Some(outbound) = self.build_reply_outbound(vec![segment], false, stage) else {
            self.reply_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        self.send_outbound(outbound, stage).await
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
        let bot = fallback_bot_identity(self.domain_event.as_ref(), &self.event, self.bot_id);
        let target = match private_target_for_native_user(
            self.domain_event.as_ref(),
            bot.as_ref(),
            clean_uid,
        ) {
            Ok(target) => target,
            Err(error) => {
                warn!(bot_id = %self.bot_id, stage, error, "构造主动私聊目标失败");
                return false;
            }
        };
        self.send_outbound_inner(
            OutboundAction::SendMessage {
                target,
                segments: vec![MessageSegment::text(text)],
                reply_to: None,
            },
            stage,
        )
        .await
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

/// 由平台适配器或测试桩提供的出站动作发送接口。
pub use nuono_plugin::RuntimeActionSink;
