use super::message_log::{
    LoggingActionTransport, event_bot_id, inbound_summary, log_receive, web_chat_inbound_summary,
};
use super::runtime_stages::{
    AgentRuntimeStage, CoreCommandsRuntimeStage, EventPublishRuntimeStage, FilterRuntimeStage,
    PluginHostRuntimeStage, TriggerDispatchRuntimeStage, WaitSessionRuntimeStage,
};
use crate::core::transport::ActionTransport;
use crate::core::{
    event_bus::EventBus,
    filter::FilterHandler,
    handler::EventHandler,
    permission::PermissionManager,
    platform::{PlatformAdapter, UnifiedEvent},
    plugin_host::{PluginHost, PluginMessageRoute},
    task_executor::TaskExecutor,
};
use crate::db::Database;
use crate::domain::DomainEvent;
use crate::error::Result;
use nuono_app::transport::TransportFrame;
use nuono_plugin::api::waiter::WaitManager;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::warn;

#[cfg(test)]
#[path = "../../tests/unit/core/localization_tests.rs"]
mod localization_tests;

#[path = "interaction_runtime.rs"]
mod interaction_runtime;

mod context;
mod routing;
use routing::is_bot_left_group_event;
#[cfg(test)]
mod tests;

pub use context::{RuntimeActionSink, RuntimeEventContext};

#[async_trait::async_trait]
impl nuono_app::pipeline::StageExecutor<RuntimeEventContext> for EventKernel {
    async fn execute_stage(
        &self,
        stage: RuntimeEventStage,
        ctx: &mut RuntimeEventContext,
    ) -> std::result::Result<(), nuono_app::pipeline::StageFailure> {
        if super::interaction::is_command() && !super::interaction::is_current() {
            ctx.blocked = true;
            return Ok(());
        }
        // 未通过服务权益门禁、仅放行服务插件自助指令的请求，严禁落入核心指令、等待会话、AI 或事件总线。
        if ctx.service_only
            && matches!(
                stage,
                RuntimeEventStage::WaitSession
                    | RuntimeEventStage::CoreCommands
                    | RuntimeEventStage::AgentRuntime
                    | RuntimeEventStage::EventPublish
            )
        {
            return Ok(());
        }
        // 带有已校验签名的指令按钮点击事件直接归属到对应插件，即使该插件配置了空指令前缀也不会被当作普通文本误触发。
        if super::interaction::is_command()
            && matches!(
                stage,
                RuntimeEventStage::WaitSession
                    | RuntimeEventStage::CoreCommands
                    | RuntimeEventStage::AgentRuntime
            )
        {
            return Ok(());
        }
        // 显式插件命令拥有自己的命名空间，等待中的其他会话及全局兜底不能抢占。
        // 这是路由选择，不是消费消息；继续保留目标插件自己的 block 和最终发布语义。
        if ctx.is_message
            && matches!(
                stage,
                RuntimeEventStage::WaitSession | RuntimeEventStage::AgentRuntime
            )
        {
            let route = self.scoped_message_route(ctx).await;
            if route.is_explicit()
                && !(stage == RuntimeEventStage::AgentRuntime
                    && route == PluginMessageRoute::FrameworkAgent)
            {
                return Ok(());
            }
        }
        let result = match stage {
            RuntimeEventStage::WaitSession => self.wait_session_runtime_stage.handle(ctx).await,
            RuntimeEventStage::Filter => self.filter_runtime_stage.handle(ctx).await,
            RuntimeEventStage::CoreCommands => {
                let command_text = Self::command_route_text(ctx);
                // Web 控制台 32 位绑定口令由 `CoreCommandId::Bind` 直接认领，避免在分支 B 提前懒建废弃占位账号。
                let is_webui_binding = ctx.web_chat_account_id.is_none() && {
                    let snapshot = self.config.snapshot().await;
                    crate::core_commands::is_webui_binding_command(
                        command_text,
                        &snapshot.core_commands,
                    )
                };
                let should_resolve = !is_webui_binding
                    && (Self::is_private_message(&ctx.event)
                        || Self::looks_like_core_or_explicit_command(command_text));
                if should_resolve && !self.ensure_interactive_user_resolved(ctx).await {
                    return Ok(());
                }
                let result = self.core_commands_runtime_stage.handle(ctx).await;
                if result.is_ok() && !ctx.blocked {
                    let route = self.scoped_message_route(ctx).await;
                    if let Some(message) = route.conflict_message() {
                        warn!(bot_id = %ctx.bot_id, route = ?route, "插件消息前缀冲突，拒绝分发");
                        ctx.send_reply_text(message, "PluginRouting").await;
                        ctx.blocked = true;
                    }
                }
                result
            }
            RuntimeEventStage::PluginHost => {
                let should_resolve = ctx.is_message
                    && (Self::is_private_message(&ctx.event)
                        || super::interaction::is_command()
                        || self.scoped_message_route(ctx).await.is_explicit());
                if should_resolve && !self.ensure_interactive_user_resolved(ctx).await {
                    return Ok(());
                }
                self.plugin_host_runtime_stage.handle(ctx).await
            }
            RuntimeEventStage::TriggerDispatch => {
                let should_resolve = Self::is_private_message(&ctx.event)
                    || super::interaction::is_command()
                    || self.scoped_message_route(ctx).await.is_explicit();
                if should_resolve && !self.ensure_interactive_user_resolved(ctx).await {
                    return Ok(());
                }
                self.trigger_dispatch_runtime_stage.handle(ctx).await
            }
            RuntimeEventStage::AgentRuntime => {
                if let Some(account_id) = ctx.web_chat_account_id {
                    self.assistant.handle_web_chat_event(ctx, account_id).await;
                    ctx.blocked = true;
                    Ok(())
                } else {
                    let will_trigger_ai =
                        Self::is_private_message(&ctx.event) || Self::is_group_ai_trigger(ctx);
                    if will_trigger_ai && !self.ensure_interactive_user_resolved(ctx).await {
                        return Ok(());
                    }
                    if self.assistant.handle_event(ctx).await {
                        ctx.blocked = true;
                        Ok(())
                    } else {
                        self.agent_runtime_stage.handle(ctx).await
                    }
                }
            }
            RuntimeEventStage::EventPublish => self.event_publish_runtime_stage.handle(ctx).await,
        };
        result.map_err(|error| {
            let message_preview = super::message_log::diagnostic_event_preview(&ctx.event, 200);
            warn!(
                bot_id = %ctx.bot_id,
                error = %error,
                stage = %stage,
                message_preview = message_preview.as_deref(),
                "runtime stage 执行失败"
            );
            nuono_app::pipeline::StageFailure::new(error.kind())
        })
    }
}

pub use nuono_app::pipeline::{RuntimeEventPipeline, RuntimeEventProcessResult, RuntimeEventStage};

/// 入站运行时阶段处理器。
#[async_trait::async_trait]
pub trait RuntimeEventStageHandler: Send + Sync {
    fn stage(&self) -> RuntimeEventStage;

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()>;
}

/// 阶段化事件处理内核。
pub struct EventKernel {
    legacy_adapter: Arc<dyn PlatformAdapter>,
    api_client: Arc<crate::core::ApiClient>,
    wait_delivery: super::wait_delivery::WaitDelivery,
    locales: nuono_app::localization::LocaleService,
    pub agent_runtime: crate::agent::AgentRuntime,
    pub assistant: crate::service::assistant::Assistant,
    /// 等待会话运行时阶段
    wait_session_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 过滤运行时阶段
    filter_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 具有独立启停设置的框架指令。
    core_commands_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 插件宿主运行时阶段
    plugin_host_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 触发器分发运行时阶段
    trigger_dispatch_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// Agent Runtime 阶段
    agent_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 事件发布运行时阶段
    event_publish_runtime_stage: Arc<dyn RuntimeEventStageHandler>,
    /// 数据库
    db: Database,
    /// 权限管理器
    permission_manager: Arc<PermissionManager>,
    /// 插件宿主
    plugin_host: Arc<PluginHost>,
    /// 热更新运行时配置，用于消息日志开关与预览长度。
    config: Arc<crate::config::ConfigManager>,
    /// 实例级会话入站活跃序号表，供 AI 自动引用判断思考期间是否有人插话。
    session_activity: Arc<crate::agent::output::SessionActivityTracker>,
    business_gate: nuono_app::business_runtime::BusinessGate,
}

/// 运行时管线持有的阶段处理器集合。
pub struct EventKernelPipeline {
    pub filter_handler: Arc<FilterHandler>,
    pub wait_manager: Arc<WaitManager>,
    pub event_handler: Arc<EventHandler>,
    pub adapter: Arc<dyn PlatformAdapter>,
    pub core_commands: Arc<crate::core_commands::CoreCommands>,
}

impl EventKernel {
    pub(crate) fn wait_registration_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.plugin_host.wait_manager.subscribe_changes()
    }
    /// 当串行执行的业务回调正挂起等待回复时，有界 OneBot 派发器可直接将匹配的回复投递给等待通道，
    /// 并沿用与 WaitSession 阶段相同的安全校验与归属检查。
    pub(crate) async fn try_deliver_waiting_post_event(
        &self,
        bot_id: i64,
        raw_text: &str,
        event: &serde_json::Value,
        route: Option<&super::RuntimeBotRoute>,
    ) -> bool {
        if !self.business_is_running() {
            return false;
        }
        if event.get("post_type").and_then(serde_json::Value::as_str) == Some("interaction") {
            let mut event = event.clone();
            super::runtime_projection::inject_runtime_route(&mut event, route);
            return self.try_deliver_interaction_reply(bot_id, &event).await;
        }
        if event.get("post_type").and_then(serde_json::Value::as_str) != Some("message") {
            return false;
        }
        // 无任何活跃等待会话时直接短路，避免克隆整个事件 JSON 并拼装路由。
        if self.plugin_host.wait_manager.wait_count() == 0 {
            return false;
        }
        let mut event = event.clone();
        super::runtime_projection::inject_runtime_route(&mut event, route);
        if self
            .plugin_host
            .wait_manager
            .snapshot_for_event(bot_id, &event)
            .is_none()
        {
            return false;
        }
        let exact_route = route.cloned().unwrap_or_else(|| {
            super::RuntimeBotRoute::new("onebot", bot_id.to_string(), bot_id.to_string())
        });
        let mut domain = self
            .legacy_adapter
            .parse_incoming(raw_text)
            .ok()
            .and_then(|event| {
                super::runtime_transport::route_identity(&exact_route)
                    .ok()
                    .and_then(|bot| {
                        crate::domain::DomainEventNormalizer::new(bot)
                            .normalize(&event, crate::clock::db_now())
                            .ok()
                    })
            });
        super::inbound_enrichment::enrich_inbound_message(
            &self.action_router(),
            None,
            bot_id,
            &mut event,
            &mut domain,
        )
        .await;
        let locale =
            crate::localization::resolve_event_or_default(&self.locales, &event, domain.as_ref())
                .await;
        let consumed = self
            .wait_delivery
            .deliver(bot_id, &event, domain.as_ref(), locale)
            .await;
        if consumed {
            self.record_received_metadata(bot_id, &event, domain.as_ref())
                .await;
            if let Some(event) = domain.as_ref() {
                self.db
                    .record_activity(event, "", nuono_storage::activity::ActivityKind::Message);
            }
            let config = self.config.snapshot().await;
            if config.log.show_receive
                && let Some(summary) = inbound_summary(&event, config.log.message_preview_chars)
            {
                log_receive(&event_bot_id(&event, bot_id), &summary);
            }
        }
        consumed
    }

    /// 在有界平台工作协程抢占常规业务槽位之前，先尝试匹配并投递待处理的回复会话。
    /// 指令按钮与自定义回调仍走常规派发；选项按钮点击绑定在当初注册的等待批次号上，不会误命中后续替换的新等待会话。
    pub async fn try_deliver_waiting_unified_event(
        &self,
        platform: &str,
        event: &UnifiedEvent,
        _sink: Option<Arc<dyn RuntimeActionSink>>,
        route: Option<&super::RuntimeBotRoute>,
    ) -> Result<bool> {
        if !self.business_is_running() {
            return Ok(false);
        }
        let Some(bot_id) = event.self_id() else {
            return Ok(false);
        };
        let runtime_event = super::runtime_projection::unified_event_to_runtime_json_with_route(
            platform, event, route,
        );
        if runtime_event
            .get("post_type")
            .and_then(serde_json::Value::as_str)
            == Some("interaction")
        {
            return Ok(self
                .try_deliver_interaction_reply(bot_id, &runtime_event)
                .await);
        }
        if !event.is_message() {
            return Ok(false);
        }
        if self.plugin_host.wait_manager.wait_count() == 0 {
            return Ok(false);
        }
        let exact_route = route
            .cloned()
            .unwrap_or_else(|| super::RuntimeBotRoute::new(platform, platform, bot_id.to_string()));
        let domain = super::runtime_transport::route_identity(&exact_route)
            .ok()
            .and_then(|bot| {
                crate::domain::DomainEventNormalizer::new(bot)
                    .normalize(event, crate::clock::db_now())
                    .ok()
            });
        let locale = crate::localization::resolve_event_or_default(
            &self.locales,
            &runtime_event,
            domain.as_ref(),
        )
        .await;
        let consumed = self
            .wait_delivery
            .deliver(bot_id, &runtime_event, domain.as_ref(), locale)
            .await;
        if consumed {
            self.record_received_metadata(bot_id, &runtime_event, domain.as_ref())
                .await;
            if let Some(event) = domain.as_ref() {
                self.db
                    .record_activity(event, "", nuono_storage::activity::ActivityKind::Message);
            }
            let config = self.config.snapshot().await;
            if config.log.show_receive
                && let Some(summary) =
                    inbound_summary(&runtime_event, config.log.message_preview_chars)
            {
                log_receive(&event_bot_id(&runtime_event, bot_id), &summary);
            }
        }
        Ok(consumed)
    }

    /// 创建新的 EventKernel
    pub fn new(
        db: Database,
        event_bus: Arc<EventBus>,
        permission_manager: Arc<PermissionManager>,
        plugin_host: Arc<PluginHost>,
        _task_executor: Arc<TaskExecutor>,
        config: Arc<crate::config::ConfigManager>,
        pipeline: EventKernelPipeline,
    ) -> Self {
        let EventKernelPipeline {
            filter_handler,
            wait_manager,
            event_handler,
            adapter,
            core_commands,
        } = pipeline;
        let agent_runtime = plugin_host.bind_runtime(db.clone(), config.clone());
        let wait_delivery = super::wait_delivery::WaitDelivery::new(
            wait_manager.clone(),
            filter_handler.clone(),
            event_handler.clone(),
            plugin_host.clone(),
            core_commands.clone(),
        );
        let api_client = event_handler.api_client.clone();
        let session_activity = Arc::new(crate::agent::output::SessionActivityTracker::new());
        Self {
            business_gate: nuono_app::business_runtime::BusinessGate::running(),
            legacy_adapter: adapter.clone(),
            api_client,
            wait_delivery: wait_delivery.clone(),
            locales: crate::localization::service(db.clone(), config.clone()),
            agent_runtime: agent_runtime.clone(),
            assistant: crate::service::assistant::Assistant::new(
                db.clone(),
                config.clone(),
                agent_runtime.clone(),
                plugin_host.paths(),
            ),
            wait_session_runtime_stage: Arc::new(
                WaitSessionRuntimeStage::new(wait_manager.clone()).with_admission(wait_delivery),
            ),
            filter_runtime_stage: Arc::new(FilterRuntimeStage::new(filter_handler)),
            core_commands_runtime_stage: Arc::new(CoreCommandsRuntimeStage::new(core_commands)),
            plugin_host_runtime_stage: Arc::new(PluginHostRuntimeStage::new(
                plugin_host.clone(),
                wait_manager,
                permission_manager.clone(),
            )),
            trigger_dispatch_runtime_stage: Arc::new(TriggerDispatchRuntimeStage::new(
                db.clone(),
                event_handler,
            )),
            agent_runtime_stage: Arc::new(AgentRuntimeStage::with_runtime_and_activity(
                agent_runtime,
                db.clone(),
                config.clone(),
                session_activity.clone(),
            )),
            event_publish_runtime_stage: Arc::new(EventPublishRuntimeStage::new(
                db.clone(),
                event_bus,
            )),
            db,
            permission_manager,
            plugin_host,
            config,
            session_activity,
        }
    }

    pub(crate) fn with_business_gate(
        mut self,
        gate: nuono_app::business_runtime::BusinessGate,
    ) -> Self {
        self.business_gate = gate;
        self
    }

    /// 平台适配器与所有入站入口共用的业务运行许可。
    pub fn business_is_running(&self) -> bool {
        self.business_gate.is_running()
    }

    /// 返回供平台运行时注册主动发送能力的进程级路由器。
    pub fn action_router(&self) -> Arc<super::RuntimeActionRouter> {
        self.plugin_host.action_router()
    }

    pub async fn send_agent_run_reply(
        &self,
        reply: &nuono_agent::run::AgentRunReply,
    ) -> Result<()> {
        use crate::domain::{DeliveryTarget, MessageSegment, OutboundAction};
        if let Some(native) = &reply.context.native {
            let target = match &native.conversation {
                Some(conversation) => DeliveryTarget::Conversation {
                    conversation: conversation.clone(),
                },
                None => DeliveryTarget::Actor {
                    actor: native.actor.clone(),
                },
            };
            let delivery = self
                .config
                .snapshot()
                .await
                .ai
                .output
                .resolve_delivery(&reply.context);
            let quote = delivery.quote_reply != nuono_app::agent::output::QuoteReplyMode::Never
                || native.bot.platform() == &crate::domain::Platform::QqOfficial;
            let segment = if delivery.markdown_enabled && !reply.content.trim().is_empty() {
                MessageSegment::Markdown {
                    content: reply.content.clone(),
                }
            } else {
                MessageSegment::Text {
                    text: reply.content.clone(),
                }
            };
            let action = OutboundAction::SendMessage {
                target,
                segments: vec![segment],
                reply_to: quote
                    .then(|| {
                        reply
                            .context
                            .message_id
                            .as_deref()
                            .and_then(|id| crate::domain::NativeId::new(id).ok())
                    })
                    .flatten(),
            };
            self.action_router()
                .notify_typed(
                    nuono_app::transport::TransportAction::new(native.bot.clone(), action)
                        .with_authority(nuono_app::action::ActionAuthority::Runtime {
                            stage: "AgentRuntimeResume".into(),
                        }),
                )
                .await
        } else {
            let route = self
                .action_router()
                .connected_routes()
                .into_iter()
                .find(|route| {
                    route.platform == reply.context.platform
                        && route.bot_self_id == reply.context.bot_id.to_string()
                })
                .ok_or_else(|| {
                    crate::error::NuonoError::Connection("Agent 回复目标已断开".into())
                })?;
            let params = match reply.context.group_id {
                Some(group_id) => {
                    serde_json::json!({"message_type":"group","group_id":group_id,"message":reply.content})
                }
                None => {
                    serde_json::json!({"message_type":"private","user_id":reply.context.user_id,"message":reply.content})
                }
            };
            self.action_router()
                .notify_action(&route, "send_msg", params)
                .await
        }
    }

    /// 处理真实入站 OneBot WebSocket 事件。
    ///
    /// `ConnectionManager` 已在调用前截走带 `echo` 的 API 回包，因此这里面对的是带
    /// `post_type` 的上报事件。缺少 `post_type` 时按非事件静默忽略，不进入任何阶段。
    pub fn config(&self) -> &Arc<crate::config::ConfigManager> {
        &self.config
    }

    pub(crate) fn retain_queued_receipt(
        &self,
        received_at: std::time::Instant,
    ) -> super::plugin_host::trigger_control::QueuedReceipt {
        self.plugin_host.retain_queued_receipt(received_at)
    }

    pub async fn process_runtime_post_event(
        &self,
        bot_id: i64,
        raw_text: &str,
        event: serde_json::Value,
        bot_sender: mpsc::Sender<TransportFrame>,
    ) -> Result<RuntimeEventProcessResult> {
        self.process_runtime_post_event_with_route(bot_id, raw_text, event, bot_sender, None)
            .await
    }

    pub async fn process_runtime_post_event_with_route(
        &self,
        bot_id: i64,
        raw_text: &str,
        mut event: serde_json::Value,
        bot_sender: mpsc::Sender<TransportFrame>,
        route: Option<&super::RuntimeBotRoute>,
    ) -> Result<RuntimeEventProcessResult> {
        let Some(post_type) = event.get("post_type").and_then(|p| p.as_str()) else {
            return Ok(RuntimeEventProcessResult::default());
        };
        let is_message = post_type == "message";
        let is_notice = post_type == "notice";
        super::runtime_projection::inject_runtime_route(&mut event, route);

        let exact_route = route.cloned().unwrap_or_else(|| {
            super::RuntimeBotRoute::new("onebot", bot_id.to_string(), bot_id.to_string())
        });
        let domain_event = self
            .legacy_adapter
            .parse_incoming(raw_text)
            .ok()
            .and_then(|event| {
                super::runtime_transport::route_identity(&exact_route)
                    .ok()
                    .and_then(|bot| {
                        crate::domain::DomainEventNormalizer::new(bot)
                            .normalize(&event, crate::clock::db_now())
                            .ok()
                    })
            });
        if let Some(kind) = domain_event.as_ref().and_then(DomainEvent::notice)
            && let Some(obj) = event.as_object_mut()
        {
            obj.entry("notice_kind".to_owned())
                .or_insert_with(|| serde_json::json!(kind));
        }
        let action_transport = super::runtime_transport::SinkTransport::new(
            &exact_route,
            0,
            Arc::new(super::runtime_transport::OneBotChannelSink::new(
                bot_sender,
                self.api_client.clone(),
            )),
        )
        .map(|transport| {
            Arc::new(
                transport
                    .with_audit(Arc::new(self.db.clone()))
                    .with_message_policy_source(self.action_router().message_policy_source()),
            ) as Arc<dyn ActionTransport>
        })
        .ok();
        let mut ctx = RuntimeEventContext {
            locale: nuono_app::localization::LocaleContext::default(),
            bot_id,
            event,
            action_transport,
            domain_event,
            resolved_user_id: None,
            resolved_identity_id: None,
            web_chat_account_id: None,
            blocked: false,
            is_message,
            is_notice,
            service_only: false,
            quote_reply: true,
            command_quote_reply: false,
            markdown_reply: false,
            reply_attempts: std::sync::atomic::AtomicUsize::new(0),
            reply_ok: std::sync::atomic::AtomicUsize::new(0),
            cached_message_route: None,
            cached_actor_permission: None,
            resolved_group_id: None,
        };

        Ok(self.process_runtime_context(&mut ctx).await)
    }

    /// 处理协议无关的入站事件。
    ///
    /// 当前阶段先把 `UnifiedEvent` 有损投影为兼容现有插件/触发器的 OneBot 形状 JSON，
    /// 并复用同一套 runtime stage。无 sink 的调用仍会运行处理逻辑，但任何回复只能被
    /// 记录为发送失败；生产跨平台入口应使用 [`Self::process_unified_event_with_sink`]。
    pub async fn process_unified_event(
        &self,
        platform: &str,
        event: UnifiedEvent,
    ) -> Result<RuntimeEventProcessResult> {
        self.process_unified_event_with_sink(platform, event, None)
            .await
    }

    pub async fn process_unified_event_with_sink(
        &self,
        platform: &str,
        event: UnifiedEvent,
        action_sink: Option<Arc<dyn RuntimeActionSink>>,
    ) -> Result<RuntimeEventProcessResult> {
        self.process_unified_event_with_route(platform, event, action_sink, None)
            .await
    }

    pub async fn process_unified_event_with_route(
        &self,
        platform: &str,
        event: UnifiedEvent,
        action_sink: Option<Arc<dyn RuntimeActionSink>>,
        route: Option<&super::RuntimeBotRoute>,
    ) -> Result<RuntimeEventProcessResult> {
        self.process_unified_event_inner(platform, event, action_sink, route, None)
            .await
    }

    /// 处理已登录账号的网页对话事件：复用完整插件与核心指令管线，透传服务端核验账号角色，
    /// 未命中指令或插件时转入该账号的个人助手（角色卡、跨端记忆与额度控制）。
    pub async fn process_web_chat_event(
        &self,
        account_id: i64,
        event: UnifiedEvent,
        action_sink: Option<Arc<dyn RuntimeActionSink>>,
        route: Option<&super::RuntimeBotRoute>,
    ) -> Result<RuntimeEventProcessResult> {
        let is_active = self
            .db
            .find_user_by_id(account_id)
            .await?
            .is_some_and(|user| user.status == crate::db::STATUS_ACTIVE);
        if !is_active {
            return Ok(RuntimeEventProcessResult {
                blocked: true,
                is_message: event.is_message(),
            });
        }
        self.process_unified_event_inner("onebot", event, action_sink, route, Some(account_id))
            .await
    }

    async fn process_unified_event_inner(
        &self,
        platform: &str,
        event: UnifiedEvent,
        action_sink: Option<Arc<dyn RuntimeActionSink>>,
        route: Option<&super::RuntimeBotRoute>,
        web_chat_account_id: Option<i64>,
    ) -> Result<RuntimeEventProcessResult> {
        let Some(bot_id) = event.self_id() else {
            return Ok(RuntimeEventProcessResult::default());
        };
        let runtime_event = super::runtime_projection::unified_event_to_runtime_json_with_route(
            platform, &event, route,
        );
        let is_message = event.is_message();
        let is_notice = runtime_event
            .get("post_type")
            .and_then(serde_json::Value::as_str)
            == Some("notice");

        let route = route.cloned().unwrap_or_else(|| {
            super::RuntimeBotRoute::new(
                platform,
                platform,
                event.self_id().unwrap_or(0).to_string(),
            )
        });
        let domain_event = super::runtime_transport::route_identity(&route)
            .ok()
            .and_then(|bot| {
                crate::domain::DomainEventNormalizer::new(bot)
                    .normalize(&event, crate::clock::db_now())
                    .ok()
            });
        let action_transport = action_sink
            .and_then(|sink| super::runtime_transport::SinkTransport::new(&route, 0, sink).ok())
            .map(|transport| {
                let transport: Arc<dyn ActionTransport> = Arc::new(
                    transport
                        .with_audit(Arc::new(self.db.clone()))
                        .with_message_policy_source(self.action_router().message_policy_source()),
                );
                if web_chat_account_id.is_none() {
                    Arc::new(LoggingActionTransport::new(transport, self.config.clone()))
                        as Arc<dyn ActionTransport>
                } else {
                    transport
                }
            });
        let mut ctx = RuntimeEventContext {
            locale: nuono_app::localization::LocaleContext::default(),
            bot_id,
            event: runtime_event,
            action_transport,
            domain_event,
            resolved_user_id: web_chat_account_id,
            resolved_identity_id: None,
            web_chat_account_id,
            blocked: false,
            is_message,
            is_notice,
            service_only: false,
            quote_reply: true,
            command_quote_reply: false,
            markdown_reply: false,
            reply_attempts: std::sync::atomic::AtomicUsize::new(0),
            reply_ok: std::sync::atomic::AtomicUsize::new(0),
            cached_message_route: None,
            cached_actor_permission: None,
            resolved_group_id: None,
        };

        let result = match web_chat_account_id {
            Some(account_id) => {
                nuono_plugin::permission::with_authenticated_account(
                    account_id,
                    self.process_runtime_context(&mut ctx),
                )
                .await
            }
            None => self.process_runtime_context(&mut ctx).await,
        };
        Ok(result)
    }

    /// 处理以字符串原生身份为权威的领域事件。
    ///
    /// 旧插件仍接收显式兼容投影；typed transport 只在可转换的回复/action 边界使用。
    pub async fn process_domain_event_with_transport(
        &self,
        event: DomainEvent,
        action_transport: Arc<dyn ActionTransport>,
    ) -> Result<RuntimeEventProcessResult> {
        let runtime_event = crate::domain::project_legacy_runtime_event(
            &event,
            &format!(
                "{}_{}",
                action_transport.protocol().family,
                action_transport.protocol().version
            ),
        );
        let is_message = event.message().is_some();
        let is_notice = event.notice().is_some();
        let bot_id = event
            .bot
            .account_id
            .value()
            .as_str()
            .parse::<i64>()
            .unwrap_or(0);
        let action_transport: Arc<dyn ActionTransport> = Arc::new(LoggingActionTransport::new(
            action_transport,
            self.config.clone(),
        ));
        let mut ctx = RuntimeEventContext {
            locale: nuono_app::localization::LocaleContext::default(),
            bot_id,
            event: runtime_event,
            action_transport: Some(action_transport),
            domain_event: Some(event),
            resolved_user_id: None,
            resolved_identity_id: None,
            web_chat_account_id: None,
            blocked: false,
            is_message,
            is_notice,
            service_only: false,
            quote_reply: true,
            command_quote_reply: false,
            markdown_reply: false,
            reply_attempts: std::sync::atomic::AtomicUsize::new(0),
            reply_ok: std::sync::atomic::AtomicUsize::new(0),
            cached_message_route: None,
            cached_actor_permission: None,
            resolved_group_id: None,
        };
        Ok(self.process_runtime_context(&mut ctx).await)
    }

    async fn process_runtime_context(
        &self,
        ctx: &mut RuntimeEventContext,
    ) -> RuntimeEventProcessResult {
        if !self.business_is_running() {
            return RuntimeEventProcessResult {
                blocked: true,
                is_message: ctx.is_message,
            };
        }
        let platform = ctx
            .domain_event
            .as_ref()
            .map(|event| event.bot.platform().as_str())
            .unwrap_or("onebot");
        let config_snapshot = self.config.snapshot().await;
        ctx.quote_reply = config_snapshot.ai.output.default_quote_reply(platform)
            != nuono_app::agent::output::QuoteReplyMode::Never;
        // 统计各会话的入站消息序号，供 AI 智能自动引用判断思考期间群内是否有人插话。
        if ctx.is_message {
            let session_key = ctx
                .domain_event
                .as_ref()
                .and_then(nuono_app::agent::AgentContext::from_domain_event)
                .or_else(|| {
                    nuono_app::agent::AgentContext::from_runtime_event(ctx.bot_id, &ctx.event)
                })
                .map(|agent_ctx| agent_ctx.session_id());
            if let Some(session_key) = session_key {
                self.session_activity.record(&session_key);
            }
        }
        let route_key = ctx
            .event
            .get("route")
            .and_then(|v| serde_json::from_value::<super::RuntimeBotRoute>(v.clone()).ok())
            .unwrap_or_else(|| {
                let bot_str = ctx
                    .domain_event
                    .as_ref()
                    .map(|event| event.bot.account_id.value().as_str().to_owned())
                    .unwrap_or_else(|| ctx.bot_id.to_string());
                super::RuntimeBotRoute::new(platform, bot_str.clone(), bot_str)
            });
        ctx.command_quote_reply = config_snapshot
            .message_interactions
            .resolve(
                &route_key.platform,
                &route_key.instance_id,
                &route_key.bot_self_id,
            )
            .effective_quote_reply(&route_key.platform);
        if ctx
            .event
            .get("post_type")
            .and_then(serde_json::Value::as_str)
            == Some("notice")
        {
            self.plugin_host.invalidate_platform_role_proofs();
        }
        let mut resolved_group_id: Option<i64> = None;
        if let Some(domain_event) = ctx.domain_event.as_ref()
            && let Some(conversation) = domain_event.conversation.as_ref()
        {
            let hinted_name = ctx
                .event
                .get("group_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let bot_platform = domain_event.bot.account_id.platform().as_str();
            let bot_id = domain_event.bot.account_id.value().as_str();
            // 机器人退群/被踢事件：自动摘除该机器人在群记录，不再写入在群关系，也不为已删群重建群档。
            if is_bot_left_group_event(&ctx.event, domain_event) {
                if let Err(error) = self
                    .db
                    .remove_group_bot_for_conversation(conversation, bot_platform, bot_id)
                    .await
                {
                    warn!(%error, bot_platform, bot_id, "清理退群机器人归属失败");
                }
                if let Ok(Some(group)) = self.db.group_for_conversation(conversation).await
                    && !group.enabled
                {
                    return RuntimeEventProcessResult {
                        blocked: true,
                        is_message: ctx.is_message,
                    };
                }
            } else {
                match self
                    .db
                    .conversation_access_with_context(
                        conversation,
                        hinted_name,
                        Some((bot_platform, bot_id)),
                    )
                    .await
                {
                    Ok(nuono_storage::groups::ConversationAccess::Allowed { group_id }) => {
                        resolved_group_id = group_id;
                    }
                    Ok(nuono_storage::groups::ConversationAccess::Disabled) => {
                        return RuntimeEventProcessResult {
                            blocked: true,
                            is_message: ctx.is_message,
                        };
                    }
                    Ok(nuono_storage::groups::ConversationAccess::EntitlementDenied {
                        group_id,
                        decision,
                    }) => {
                        if self.targets_service_plugin(ctx).await {
                            ctx.service_only = true;
                            resolved_group_id = Some(group_id);
                        } else {
                            if let Some(reply) = decision.reply_message()
                                && self.is_explicit_group_interaction(ctx).await
                            {
                                ctx.send_reply_text(reply.to_owned(), "ServiceEntitlement")
                                    .await;
                            }
                            return RuntimeEventProcessResult {
                                blocked: true,
                                is_message: ctx.is_message,
                            };
                        }
                    }
                    Err(error) => {
                        warn!(error_kind = error.kind(), "群服务状态不可用，拒绝分发");
                        return RuntimeEventProcessResult {
                            blocked: true,
                            is_message: ctx.is_message,
                        };
                    }
                }
            }
        }
        // 私聊个人权益检查：纯开源模式未注册策略提供者时直接短路，零开销；
        // 注册了部署级权益策略时，服务插件显式自助指令可豁免，其余按用户权益放行、静默拒绝或回复引导。
        if ctx.is_message
            && !ctx.service_only
            && Self::is_private_message(&ctx.event)
            && ctx.web_chat_account_id.is_none()
            && nuono_app::entitlement::has_entitlement_provider()
        {
            if self.targets_service_plugin(ctx).await {
                ctx.service_only = true;
            } else {
                if !self.ensure_interactive_user_resolved(ctx).await {
                    return RuntimeEventProcessResult {
                        blocked: true,
                        is_message: ctx.is_message,
                    };
                }
                if let Some(user_id) = ctx.resolved_user_id {
                    let query = nuono_app::entitlement::UserEntitlementQuery::for_user(user_id)
                        .with_feature(nuono_app::entitlement::FEATURE_USER_PRIVATE_BOT);
                    let decision = nuono_app::entitlement::check_user_entitlement(&query).await;
                    if !decision.is_allowed() {
                        if let Some(reply) = decision.reply_message() {
                            ctx.send_reply_text(reply.to_owned(), "ServiceEntitlement")
                                .await;
                        }
                        return RuntimeEventProcessResult {
                            blocked: true,
                            is_message: ctx.is_message,
                        };
                    }
                }
            }
        }
        ctx.resolved_group_id = resolved_group_id;
        let scope = match match resolved_group_id {
            Some(group_id) => {
                self.plugin_host
                    .event_configuration_scope_for_target(
                        crate::service::plugin_configuration::ScopeTarget::Group(group_id),
                    )
                    .await
            }
            None => {
                self.plugin_host
                    .event_configuration_scope(ctx.domain_event.as_ref())
                    .await
            }
        } {
            Ok(scope) => scope,
            Err(error) => {
                warn!(error_kind = error.kind(), "事件配置对象不可用，拒绝分发");
                return RuntimeEventProcessResult {
                    blocked: true,
                    is_message: ctx.is_message,
                };
            }
        };
        nuono_plugin::config::with_runtime_configurations(
            scope,
            self.process_runtime_context_scoped(ctx),
        )
        .await
    }

    async fn process_runtime_context_scoped(
        &self,
        ctx: &mut RuntimeEventContext,
    ) -> RuntimeEventProcessResult {
        // 进入带作用域配置的新处理阶段时清空旧路由与权限缓存，确保后续阶段只算一次。
        ctx.cached_message_route = None;
        ctx.cached_actor_permission = None;
        if ctx.is_message {
            super::inbound_enrichment::enrich_runtime_context(&self.action_router(), ctx).await;
        }
        if ctx.is_message
            && let Some(event) = ctx.domain_event.as_ref()
        {
            self.db
                .record_activity(event, "", nuono_storage::activity::ActivityKind::Message);
        }
        let command_owner = if ctx
            .event
            .get("post_type")
            .and_then(serde_json::Value::as_str)
            == Some("interaction")
        {
            if !self.ensure_interactive_user_resolved(ctx).await {
                return RuntimeEventProcessResult {
                    blocked: true,
                    is_message: ctx.is_message,
                };
            }
            match self.dispatch_runtime_interaction(ctx).await {
                interaction_runtime::InteractionDispatch::Command(plugin, epoch) => {
                    Some((plugin, epoch))
                }
                interaction_runtime::InteractionDispatch::Finished(result) => return result,
            }
        } else {
            None
        };
        ctx.locale = crate::localization::resolve_event_or_default(
            &self.locales,
            &ctx.event,
            ctx.domain_event.as_ref(),
        )
        .await;
        if ctx.is_message {
            let config = self.config.snapshot().await;
            if let Some(account_id) = ctx.web_chat_account_id {
                if config.log.show_receive
                    && let Some(summary) = web_chat_inbound_summary(
                        &ctx.event,
                        account_id,
                        config.log.message_preview_chars,
                    )
                {
                    log_receive("web", &summary);
                }
            } else {
                let bot_id = event_bot_id(&ctx.event, ctx.bot_id);
                if config.log.show_receive
                    && let Some(summary) =
                        inbound_summary(&ctx.event, config.log.message_preview_chars)
                {
                    log_receive(&bot_id, &summary);
                }
            }
        }

        let pipeline = RuntimeEventPipeline::default();
        super::interaction::with_command_owner(
            command_owner,
            super::plugin_host::trigger_control::with_message_admission(
                nuono_app::pipeline::process_event(self, &pipeline, ctx, |stage, _| {
                    if stage == RuntimeEventStage::TriggerDispatch {
                        super::plugin_host::trigger_control::finish_message_admission();
                    }
                }),
            ),
        )
        .await;

        // EventPublish 阶段维持原有行为，仅持久化未被消费的消息。
        // 此处仅利用路由元数据为已被消费或拦截的消息补计一次入站活跃度，不会将消息正文落库。
        if ctx.is_message && ctx.blocked {
            self.record_received_metadata(ctx.bot_id, &ctx.event, ctx.domain_event.as_ref())
                .await;
        }

        RuntimeEventProcessResult {
            blocked: ctx.blocked,
            is_message: ctx.is_message,
        }
    }
}
