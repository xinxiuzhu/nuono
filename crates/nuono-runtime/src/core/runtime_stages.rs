//! 生产入站链路的 runtime 阶段实现。
//!
//! 阶段顺序由 [`super::event_kernel::RuntimeEventPipeline`] 定义；每个阶段通过
//! `RuntimeEventContext.blocked` 表达消费语义。

use crate::agent::{AgentRuntime, ToolRegistry};
use crate::core::{
    event_bus::{Event, EventBus, EventType},
    filter::{FilterHandler, FilterResponse},
    handler::EventHandler,
    permission::PermissionManager,
    plugin_host::{PluginFilterContext, PluginHost},
};
use crate::db::Database;
use crate::error::Result;
use crate::plugin::PluginResponse;
use nuono_plugin::api::waiter::WaitManager;
use std::sync::Arc;
use tracing::{debug, trace, warn};

use super::event_kernel::{RuntimeEventContext, RuntimeEventStage, RuntimeEventStageHandler};
use super::runtime_outbound::{runtime_identity, send_runtime_action};

/// 等待会话拦截阶段。
///
/// 插件发起 `WaitReply` 后，下一条属于同一会话的消息应直接回到等待中的
/// 插件回调，而不是继续进入普通消息触发链。
pub struct WaitSessionRuntimeStage {
    wait_manager: Arc<WaitManager>,
    admission: Option<super::wait_delivery::WaitDelivery>,
}

impl WaitSessionRuntimeStage {
    pub fn new(wait_manager: Arc<WaitManager>) -> Self {
        Self {
            wait_manager,
            admission: None,
        }
    }
    pub(crate) fn with_admission(mut self, admission: super::wait_delivery::WaitDelivery) -> Self {
        self.admission = Some(admission);
        self
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for WaitSessionRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::WaitSession
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        if !ctx.is_message {
            return Ok(());
        }
        if let Some(admission) = &self.admission {
            ctx.blocked |= admission
                .deliver(
                    ctx.bot_id,
                    &ctx.event,
                    ctx.domain_event.as_ref(),
                    ctx.locale,
                )
                .await;
            return Ok(());
        }
        // 系统前缀由核心入口处理，不能成为插件等待会话的回复；仍继续经过 Filter。
        if ctx.is_message
            && ctx
                .event
                .get("raw_message")
                .and_then(serde_json::Value::as_str)
                .is_some_and(crate::core_commands::is_core_command)
        {
            return Ok(());
        }
        let Some(wait) = self.wait_manager.snapshot_for_event(ctx.bot_id, &ctx.event) else {
            return Ok(());
        };
        if self.wait_manager.respond_if_current(
            &wait,
            nuono_plugin::api::waiter::WaitEvent {
                raw: ctx.event.clone(),
                domain: ctx.domain_event.clone(),
                locale: ctx.locale,
            },
        ) {
            ctx.blocked = true;
            trace!(session_id = %wait.session_id, stage = "WaitManager", "消息已交给等待会话，停止后续分发");
        }
        Ok(())
    }
}

/// 全局过滤阶段。
///
/// 命中黑名单、禁用群、白名单限制或过滤规则时阻断；安全配置或数据库读取失败时
/// 同样阻断，避免运行时统一的 fail-open 策略绕过访问控制。
pub struct FilterRuntimeStage {
    filter_handler: Arc<FilterHandler>,
}

impl FilterRuntimeStage {
    pub fn new(filter_handler: Arc<FilterHandler>) -> Self {
        Self { filter_handler }
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for FilterRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::Filter
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        let decision = if ctx.service_only {
            self.filter_handler
                .handle_event_for_service_only(&ctx.event)
                .await
        } else {
            self.filter_handler.handle_event(&ctx.event).await
        };
        match decision {
            Ok(FilterResponse::Stop) => {
                ctx.blocked = true;
                debug!(stage = "Filter", "消息被过滤规则拦截");
            }
            Ok(FilterResponse::Continue) => {
                trace!(stage = "Filter", "过滤通过");
            }
            Err(e) => {
                warn!(stage = "Filter", error = %e, "消息过滤失败");
            }
        }
        Ok(())
    }
}

/// 框架指令的固定入口；指令启停由运行设置控制，不随插件生命周期变化。
pub struct CoreCommandsRuntimeStage {
    commands: Arc<crate::core_commands::CoreCommands>,
}

impl CoreCommandsRuntimeStage {
    pub fn new(commands: Arc<crate::core_commands::CoreCommands>) -> Self {
        Self { commands }
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for CoreCommandsRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::CoreCommands
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        self.commands.handle(ctx).await
    }
}

/// Native 插件宿主阶段。
///
/// 保持原有 PluginHost 行为：插件可 Continue、Stop、Reply 或进入 WaitReply；
/// WaitReply 会注册等待会话，并在用户下一次回复时分发回原插件回调。
pub struct PluginHostRuntimeStage {
    plugin_host: Arc<PluginHost>,
    wait_manager: Arc<WaitManager>,
    permission_manager: Arc<PermissionManager>,
}

impl PluginHostRuntimeStage {
    pub fn new(
        plugin_host: Arc<PluginHost>,
        wait_manager: Arc<WaitManager>,
        permission_manager: Arc<PermissionManager>,
    ) -> Self {
        Self {
            plugin_host,
            wait_manager,
            permission_manager,
        }
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for PluginHostRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::PluginHost
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        let user_id = if ctx.is_message {
            runtime_identity(&ctx.event, "user_id").ok_or_else(|| {
                crate::error::NuonoError::PermissionValidation(
                    "message event has no usable user identity".to_string(),
                )
            })?
        } else {
            runtime_identity(&ctx.event, "user_id")
                .or_else(|| runtime_identity(&ctx.event, "operator_id"))
                .unwrap_or_default()
        };
        // 系统级通知（如群名变更、无操作人事件）可能不含 user_id，不能按消息缺失发送者走封禁兜底；
        // 只要携带了 user_id，仍严格走完整封禁与权限评估，并将结果缓存在事件上下文中供后续触发器阶段复用。
        let actor_permission = if !ctx.is_message && user_id.is_empty() {
            crate::core::permission::ActorPermission::everyone()
        } else if let Some(cached) = ctx.cached_actor_permission {
            cached
        } else {
            let evaluated = self.permission_manager.evaluate(&ctx.event).await;
            ctx.cached_actor_permission = Some(evaluated);
            evaluated
        };
        if actor_permission.is_banned() {
            ctx.blocked = true;
            return Ok(());
        }
        let group_id = runtime_identity(&ctx.event, "group_id");
        let msg_type = ctx
            .event
            .get("message_type")
            .and_then(|m| m.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if group_id.is_some() {
                    "group".to_string()
                } else if runtime_identity(&ctx.event, "channel_id").is_some() {
                    "channel".to_string()
                } else if !ctx.is_message {
                    "private".to_string()
                } else {
                    "unknown".to_string()
                }
            });
        let filter_ctx = PluginFilterContext {
            user_id,
            group_id,
            msg_type,
            actor_permission,
        };

        let process_result = self
            .plugin_host
            .process_message_with_context(
                &ctx.event,
                &filter_ctx,
                ctx.domain_event.as_ref(),
                ctx.locale,
            )
            .await;

        self.apply_response(ctx, process_result).await
    }
}

impl PluginHostRuntimeStage {
    /// 回调交互共享普通插件响应和等待会话处理。
    pub(crate) async fn apply_response(
        &self,
        ctx: &mut RuntimeEventContext,
        process_result: crate::core::plugin_host::PluginProcessResult,
    ) -> Result<()> {
        match process_result.response {
            PluginResponse::Stop => {
                ctx.blocked = true;
                trace!(
                    plugin = process_result.plugin_name.as_deref(),
                    stage = "PluginHost",
                    "插件已接管消息，停止后续分发"
                );
            }
            PluginResponse::Reply(mut reply_pkt) => {
                ctx.blocked = true;
                if let Some(owner) = &process_result.plugin_name {
                    prepare_plugin_response(
                        &self.plugin_host,
                        ctx.bot_id,
                        &ctx.event,
                        owner,
                        &mut reply_pkt,
                        false,
                    )
                    .await?;
                }
                ctx.send_action(reply_pkt, "PluginHost").await;
                ctx.blocked = true;
                trace!(
                    plugin = process_result.plugin_name.as_deref(),
                    stage = "PluginHost",
                    "插件返回回复，停止后续分发"
                );
            }
            PluginResponse::WaitReply {
                mut reply_message,
                session_id,
                timeout_secs,
                callback_id,
                ..
            } => {
                ctx.blocked = true;
                let Some(owner) = process_result.plugin_name else {
                    return Ok(());
                };
                let Some(invocation) = process_result.wait_invocation else {
                    return Ok(());
                };
                let Some(tasks) = self.plugin_host.wait_reply_scope(&invocation).await else {
                    return Ok(());
                };
                let mut scope =
                    nuono_plugin::api::waiter::WaitScope::from_event(ctx.bot_id, &ctx.event);
                scope.plugin_name = Some(owner.clone());
                let duration = std::time::Duration::from_secs(timeout_secs as u64);
                // 在发送提问提示前先注册等待会话；若后续提示发送失败，丢弃接收端会自动注销本次等待批次。
                let rx = self.wait_manager.try_register_scoped_event_wait(
                    session_id.clone(),
                    duration,
                    scope,
                )?;
                // 在发送提问提示前先申请受管后台任务槽位；若调用方在准备或发送提示期间被取消，该 oneshot 通道断开也会通知后台任务一并取消。
                let (mut prompt_sent, prompt_ready) = tokio::sync::oneshot::channel();
                let plugin_host = self.plugin_host.clone();
                let task_owner = owner.clone();
                let mut cbid = callback_id;
                let mut sid = session_id.clone();
                let mut duration = duration;
                let mut receiver = rx;
                let bot_id = ctx.bot_id;
                let command_quote_reply = ctx.command_quote_reply;
                let action_transport = ctx.action_transport.clone();
                let wait_manager = self.wait_manager.clone();
                let transport_closed = action_transport.clone();
                if !tasks.try_spawn("wait_reply", async move {
                    let work = async {
                        tokio::select! {
                            biased;
                            _ = receiver.cancelled() => return,
                            ready = prompt_ready => if ready.is_err() { return; },
                        }
                        let owner = task_owner;
                        loop {
                            let Ok(event) = receiver.receive(duration).await else {
                                break;
                            };
                            let response = plugin_host
                                .dispatch_to_plugin_with_context(
                                    &owner,
                                    &event.raw,
                                    &sid,
                                    &cbid,
                                    event.domain.as_ref(),
                                    event.locale,
                                )
                                .await;
                            let (mut reply_pkt, next) = match response {
                                PluginResponse::Reply(reply) => (reply, None),
                                PluginResponse::WaitReply {
                                    reply_message,
                                    session_id,
                                    timeout_secs,
                                    callback_id,
                                    ..
                                } => {
                                    let mut scope =
                                        nuono_plugin::api::waiter::WaitScope::from_event(
                                            bot_id, &event.raw,
                                        );
                                    scope.plugin_name = Some(owner.clone());
                                    let timeout =
                                        std::time::Duration::from_secs(timeout_secs as u64);
                                    let next = match wait_manager.try_register_scoped_event_wait(
                                        session_id.clone(),
                                        timeout,
                                        scope,
                                    ) {
                                        Ok(next) => next,
                                        Err(error) => {
                                            warn!(plugin=%owner,error=%error,"后续等待回复登记失败");
                                            break;
                                        }
                                    };
                                    if action_transport
                                        .as_ref()
                                        .is_some_and(|transport| transport.is_closed())
                                    {
                                        break;
                                    }
                                    (
                                        reply_message,
                                        Some((next, session_id, timeout, callback_id)),
                                    )
                                }
                                PluginResponse::Stop | PluginResponse::Continue | _ => break,
                            };
                            if let Some(params) = reply_pkt
                                .get_mut("params")
                                .and_then(|value| value.as_object_mut())
                            {
                                RuntimeEventContext::copy_reply_context_fields(
                                    &event.raw, params, true,
                                );
                                reply_pkt["reply_current"] = serde_json::json!(command_quote_reply);
                            }
                            let publish = async {
                                if let Err(error) = prepare_plugin_response(
                                    &plugin_host,
                                    bot_id,
                                    &event.raw,
                                    &owner,
                                    &mut reply_pkt,
                                    next.is_some(),
                                )
                                .await
                                {
                                    warn!(plugin=%owner,error=%error,"等待回复的富消息准备失败");
                                    return false;
                                }
                                send_runtime_action(
                                    bot_id,
                                    action_transport.as_ref(),
                                    event.domain.as_ref(),
                                    &event.raw,
                                    reply_pkt,
                                    "PluginHostWaitReply",
                                )
                                .await
                            };
                            let sent = if let Some((next, ..)) = &next {
                                tokio::select! {
                                    biased;
                                    _ = next.cancelled() => break,
                                    sent = publish => sent,
                                }
                            } else {
                                publish.await
                            };
                            let Some((next, next_sid, next_duration, next_callback)) = next else {
                                break;
                            };
                            if !sent {
                                break;
                            }
                            receiver = next;
                            sid = next_sid;
                            duration = next_duration;
                            cbid = next_callback;
                        }
                    };
                    // 在整个多轮等待对话期间持续绑定当前插件实例的批次句柄（invocation），确保挂起等待或传输期间插件重载/停用能精确感知。
                    let work = invocation.run(work);
                    if let Some(transport) = transport_closed {
                        tokio::select! { biased; _ = transport.closed() => {}, _ = work => {} }
                    } else {
                        work.await;
                    }
                }) {
                    return Err(crate::error::NuonoError::Overloaded(
                        "插件等待回复后台任务容量已满或插件已停用".into(),
                    ));
                }
                let publish = async {
                    prepare_plugin_response(
                        &self.plugin_host,
                        ctx.bot_id,
                        &ctx.event,
                        &owner,
                        &mut reply_message,
                        true,
                    )
                    .await?;
                    Ok::<_, crate::error::NuonoError>(
                        ctx.send_action(reply_message, "PluginHost").await,
                    )
                };
                let sent = tokio::select! {
                    biased;
                    _ = prompt_sent.closed() => return Ok(()),
                    sent = publish => sent?,
                };
                if sent {
                    let _ = prompt_sent.send(());
                }
                ctx.blocked = true;
                trace!(session_id = %session_id, stage = "PluginHost", "已登记等待回复，停止后续分发");
            }
            PluginResponse::Continue | _ => {
                trace!(stage = "PluginHost", "继续分发消息");
            }
        }

        Ok(())
    }
}

/// 仅对插件返回的消息正文做按钮签名与交互转换；原始 API 动作与原生目标字段保持不变。
/// 等待会话由外层调用方先完成注册，之后用户点击的自动选项才能被正确路由为回复。
async fn prepare_plugin_response(
    host: &Arc<PluginHost>,
    bot_id: i64,
    event: &serde_json::Value,
    owner: &str,
    packet: &mut serde_json::Value,
    waiting: bool,
) -> Result<()> {
    use nuono_plugin::SendableMessage;
    use nuono_plugin::api::{Bot, MessageContext, button::ButtonAction};
    let Some(message) = packet
        .get_mut("params")
        .and_then(|params| params.get_mut("message"))
    else {
        return Ok(());
    };
    let Some(rich) = nuono_app::rich_message::RichMessage::from_segments(message)? else {
        return Ok(());
    };
    let registered_buttons = rich
        .buttons
        .iter()
        .flatten()
        .filter(|button| button.action != ButtonAction::Jump)
        .collect::<Vec<_>>();
    if !registered_buttons.is_empty()
        && registered_buttons.iter().all(|button| {
            button
                .token
                .as_deref()
                .is_some_and(|token| host.owns_interaction_token(owner, token, event))
        })
    {
        let route = event
            .get("route")
            .cloned()
            .and_then(|route| serde_json::from_value::<crate::core::RuntimeBotRoute>(route).ok())
            .unwrap_or_else(|| {
                crate::core::RuntimeBotRoute::new("onebot", bot_id.to_string(), bot_id.to_string())
            });
        let policy = match host.action_router().interaction_port() {
            Some(port) => port.message_policy(&route).await?,
            None => Default::default(),
        };
        *message = serde_json::json!(
            nuono_app::rich_message::plan(&route.platform, &policy, message)?.segments
        );
        return Ok(());
    }
    let mut prepared_message = nuono_app::rich_message::segments(message)?;
    if waiting {
        for item in &mut prepared_message {
            if item["type"] != "buttons" {
                continue;
            }
            let data = &item["data"];
            let mut rows: Vec<Vec<nuono_plugin::api::button::ButtonOne>> =
                serde_json::from_value(data.get("buttons").unwrap_or(data).clone())?;
            for button in rows.iter_mut().flatten() {
                if button.action == ButtonAction::Auto {
                    button.action = ButtonAction::Reply;
                }
            }
            item["data"]["buttons"] = serde_json::json!(rows);
        }
    }
    let mut current = event.clone();
    current["post_type"] = serde_json::json!("message");
    let mut bot = Bot::new(
        bot_id,
        Arc::new(EventBus::new()),
        host.wait_manager.clone(),
        Arc::new(crate::core::ApiClient::new()),
        None,
        None,
    )
    .with_action_router(host.action_router())
    .with_wait_owner(owner, None);
    if let Some(context) = MessageContext::from_onebot_json(&current) {
        bot.set_current_message(context);
    }
    let (prepared, _) = bot
        .prepare_message(SendableMessage::Json(
            serde_json::json!(prepared_message).to_string(),
        ))
        .await?;
    *message = prepared;
    Ok(())
}

/// 触发器分发阶段。
///
/// 保持原有 `EventHandler` 行为：匹配成功后记录日志，并按 handler 返回值
/// 决定是否阻断后续 AI / Publish 阶段。
pub struct TriggerDispatchRuntimeStage {
    event_handler: Arc<EventHandler>,
}

impl TriggerDispatchRuntimeStage {
    pub fn new(_db: Database, event_handler: Arc<EventHandler>) -> Self {
        Self { event_handler }
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for TriggerDispatchRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::TriggerDispatch
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        trace!(
            bot_id = ctx.bot_id,
            stage = "EventHandler",
            "开始匹配触发器"
        );
        // 直接传递已解析的 `ctx.event` 引用与已评估权限，避免 JSON 往返和重复权限评估。
        match self
            .event_handler
            .handle_event_with_context_and_permission(
                ctx.bot_id,
                &ctx.event,
                ctx.action_transport.clone(),
                ctx.domain_event.as_ref(),
                ctx.locale,
                ctx.cached_actor_permission,
            )
            .await
        {
            Ok(result) => {
                trace!(
                    bot_id = %ctx.bot_id,
                    matched = result.matched,
                    propagation_stopped = result.blocked,
                    "触发器分发结束"
                );
                ctx.blocked = result.blocked;
            }
            Err(e) => {
                warn!(bot_id = %ctx.bot_id, error = %e, "EventHandler 执行失败");
            }
        }
        Ok(())
    }
}

struct BurstPayload {
    reply_context: RuntimeEventContext,
    policy: nuono_app::agent::output::OutputPolicy,
    quote_plan: crate::agent::output::QuoteDeliveryPlan,
    alert_meta: crate::agent::output::DeliveryAlertMeta,
}

/// Agent Runtime 阶段。
///
/// 保持原有触发策略：私聊默认触发；群聊需要 @Bot 或 `/ai ` 前缀。
/// 命中后按平台连发合并窗口或直接提交 Agent 任务并释放入站管线；后台任务保留原生回复 transport。
pub struct AgentRuntimeStage {
    agent_runtime: AgentRuntime,
    db: Database,
    config: Arc<crate::config::ConfigManager>,
    debouncer: Arc<crate::agent::debounce::BurstDebouncer<BurstPayload>>,
    alert_throttle: Arc<crate::agent::alerts::OwnerAlertThrottle>,
    session_activity: Arc<crate::agent::output::SessionActivityTracker>,
}

impl AgentRuntimeStage {
    pub fn with_runtime(
        agent_runtime: AgentRuntime,
        db: Database,
        config: Arc<crate::config::ConfigManager>,
    ) -> Self {
        Self::with_runtime_and_activity(
            agent_runtime,
            db,
            config,
            Arc::new(crate::agent::output::SessionActivityTracker::new()),
        )
    }

    pub(crate) fn with_runtime_and_activity(
        agent_runtime: AgentRuntime,
        db: Database,
        config: Arc<crate::config::ConfigManager>,
        session_activity: Arc<crate::agent::output::SessionActivityTracker>,
    ) -> Self {
        Self {
            agent_runtime,
            db,
            config,
            debouncer: Arc::new(crate::agent::debounce::BurstDebouncer::default()),
            alert_throttle: Arc::new(crate::agent::alerts::OwnerAlertThrottle::default()),
            session_activity,
        }
    }
    pub fn new(
        db: Database,
        config: Arc<crate::config::ConfigManager>,
        tool_registry: Arc<ToolRegistry>,
    ) -> Self {
        let agent_runtime =
            AgentRuntime::with_tool_registry(db.clone(), config.clone(), tool_registry);
        Self::with_runtime(agent_runtime, db, config)
    }
}

fn build_reply_context(
    ctx: &RuntimeEventContext,
    resolved_delivery: &nuono_app::agent::output::ResolvedDelivery,
    reply_message_type: &str,
) -> RuntimeEventContext {
    let mut reply_context = ctx.reply_context();
    reply_context.quote_reply =
        resolved_delivery.quote_reply != nuono_app::agent::output::QuoteReplyMode::Never;
    reply_context.markdown_reply = resolved_delivery.markdown_enabled;
    if ctx.is_notice
        && let Some(obj) = reply_context.event.as_object_mut()
    {
        obj.entry("message_type".to_owned())
            .or_insert_with(|| serde_json::json!(reply_message_type));
    }
    reply_context
}

async fn submit_context_for_delivery(
    agent_runtime: &AgentRuntime,
    context: nuono_app::agent::AgentContext,
    policy: &nuono_app::agent::output::OutputPolicy,
) -> Result<
    Option<(
        nuono_agent::run::AgentRunTask,
        tokio::sync::watch::Receiver<nuono_app::agent::output::OutputProgress>,
    )>,
> {
    let observe = policy.mode == nuono_app::agent::output::OutputMode::Native
        && crate::agent::output::supports_native(&context);
    let (progress, receiver) = tokio::sync::watch::channel(Default::default());
    let submitted = if observe {
        agent_runtime
            .submit_text_with_output(context, progress)
            .await
    } else {
        drop(progress);
        agent_runtime.submit_text(context).await
    };
    Ok(submitted?.map(|task| (task, receiver)))
}

/// 从入站事件上下文中提取发言人的平台身份，用于映射所属站点账号的 AI 准入状态。
fn sender_identity_from_context(ctx: &RuntimeEventContext) -> Option<nuono_domain::IdentityRef> {
    if let Some(event) = &ctx.domain_event {
        return event
            .actor
            .clone()
            .or_else(|| event.message().map(|message| message.sender.clone()));
    }
    let user_id = ctx.event.get("user_id").and_then(|value| {
        value
            .as_i64()
            .filter(|id| *id > 0)
            .map(|id| id.to_string())
            .or_else(|| {
                value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    })?;
    nuono_domain::IdentityRef::new(
        nuono_domain::Platform::OneBot,
        nuono_domain::IdentityKind::User,
        nuono_domain::IdentityScheme::Native,
        user_id,
        None::<String>,
    )
    .ok()
}

/// 从入站事件上下文解析内部群对象 ID（`nuono_groups.id`），用于判断该群是否被暂停 AI 自动回复。
async fn group_id_from_context(db: &Database, ctx: &RuntimeEventContext) -> Option<i64> {
    if let Some(event) = &ctx.domain_event {
        let conversation = event.conversation.as_ref()?;
        return db
            .group_for_conversation(conversation)
            .await
            .ok()
            .flatten()
            .map(|group| group.id);
    }
    if ctx.event.get("message_type").and_then(|v| v.as_str()) != Some("group") {
        return None;
    }
    let native_group_id = ctx.event.get("group_id").and_then(|value| {
        value
            .as_i64()
            .filter(|id| *id > 0)
            .map(|id| id.to_string())
            .or_else(|| {
                value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    })?;
    db.group_for_onebot(&native_group_id)
        .await
        .ok()
        .flatten()
        .map(|group| group.id)
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for AgentRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::AgentRuntime
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        let config_snapshot = self.config.snapshot().await;
        let ai_cfg = &config_snapshot.ai;
        // 全局 AI 回复停用时直接短路，避免在常规群聊热路径上执行无意义的身份与角色卡数据库查询。
        if !ai_cfg.reply_active() && !ai_cfg.assistant_active() {
            return Ok(());
        }
        let context = if ctx.is_notice && !ctx.is_message {
            nuono_app::agent::AgentContext::from_poke_event(
                ctx.bot_id,
                &ctx.event,
                ctx.domain_event.as_ref(),
            )
        } else if let Some(event) = &ctx.domain_event {
            nuono_app::agent::AgentContext::from_domain_event(event)
        } else {
            nuono_app::agent::AgentContext::from_runtime_event(ctx.bot_id, &ctx.event)
        };
        let Some(mut context) = context else {
            return Ok(());
        };
        if !context.enabled_in(ai_cfg) {
            return Ok(());
        }
        let sender_identity = sender_identity_from_context(ctx);
        let (resolved_account_id, resolved_group_id) = tokio::join!(
            async {
                match sender_identity.as_ref() {
                    Some(identity) => self
                        .db
                        .account_for_platform_identity(identity)
                        .await
                        .ok()
                        .flatten(),
                    None => None,
                }
            },
            async {
                if let Some(group_id) = ctx.resolved_group_id {
                    Some(group_id)
                } else {
                    group_id_from_context(&self.db, ctx).await
                }
            },
        );
        if let Some(account_id) = resolved_account_id
            && ai_cfg.is_account_blocked(account_id)
        {
            return Ok(());
        }
        if let Some(group_id) = resolved_group_id
            && ai_cfg.is_group_blocked(group_id)
        {
            return Ok(());
        }
        // 在解析回复方式与引用策略前先确定生效角色，确保角色专属表达方式优先于全局默认。
        if context.account_chat.is_none() && context.persona.is_none() {
            let bound = match nuono_app::persona::PersonaBindingKey::from_context(&context) {
                Some(key) => self.db.resolve_ai_persona(&key).await.ok().flatten(),
                None => None,
            };
            context.persona = match bound {
                Some(found) => Some(found),
                None => self
                    .db
                    .resolve_default_ai_persona(matches!(
                        context.message_type.as_str(),
                        "group" | "channel"
                    ))
                    .await
                    .ok()
                    .flatten(),
            };
        }
        let reply_message_type = context.message_type.clone();
        let session_id = context.session_id();
        let is_group = matches!(reply_message_type.as_str(), "group" | "channel");
        let user_replied_to_history = context.reply_to_message_id.is_some();
        let trigger_seq = self.session_activity.current(&session_id);
        let triggered_at = tokio::time::Instant::now();
        context.quota_account_id = resolved_account_id;
        context.quota_group_id = resolved_group_id;
        let resolved_delivery = self.agent_runtime.delivery_policy(&context).await;
        let policy = resolved_delivery.policy.clone();
        let quote_plan = crate::agent::output::QuoteDeliveryPlan {
            mode: resolved_delivery.quote_reply,
            session_id,
            trigger_seq,
            triggered_at,
            is_group,
            user_replied_to_history,
            activity: self.session_activity.clone(),
        };
        let alert_meta = crate::agent::output::DeliveryAlertMeta {
            db: self.db.clone(),
            config: self.config.clone(),
            throttle: self.alert_throttle.clone(),
            platform: context.platform.clone(),
            bot_id: context.bot_id,
            group_id: context.group_id,
            user_id: context.user_id,
            persona_name: context.persona.as_ref().map(|p| p.name.clone()),
            error_reply: context
                .persona
                .as_ref()
                .and_then(|p| p.error_reply_text())
                .map(ToOwned::to_owned),
        };
        // 同会话同发言人连发防抖：若已有待冲刷窗口，直接把补充消息/图片并入同一轮次并刷新引用锚点。
        if !ctx.is_notice && context.account_chat.is_none() {
            let burst_key = crate::agent::debounce::BurstKey::from_context(&context);
            if self.debouncer.try_merge(&burst_key, &context, |payload| {
                payload.reply_context =
                    build_reply_context(ctx, &resolved_delivery, &reply_message_type);
                payload.quote_plan.trigger_seq = trigger_seq;
                payload.quote_plan.triggered_at = triggered_at;
                payload.quote_plan.user_replied_to_history |= user_replied_to_history;
            }) {
                ctx.blocked = true;
                return Ok(());
            }
            if policy.debounce_ms > 0 && self.agent_runtime.should_start_burst(&context).await {
                let debounce_ms = policy.debounce_ms;
                let reply_context =
                    build_reply_context(ctx, &resolved_delivery, &reply_message_type);
                let payload = BurstPayload {
                    reply_context,
                    policy,
                    quote_plan,
                    alert_meta: alert_meta.clone(),
                };
                if let Some(waiter) = self.debouncer.start_or_merge(
                    burst_key,
                    context,
                    payload,
                    debounce_ms,
                    |existing, incoming| {
                        existing.reply_context = incoming.reply_context;
                        existing.quote_plan.trigger_seq = incoming.quote_plan.trigger_seq;
                        existing.quote_plan.triggered_at = incoming.quote_plan.triggered_at;
                        existing.quote_plan.user_replied_to_history |=
                            incoming.quote_plan.user_replied_to_history;
                    },
                ) {
                    let agent_runtime = self.agent_runtime.clone();
                    let db = self.db.clone();
                    let config = self.config.clone();
                    let spawn_result = self
                        .agent_runtime
                        .spawn_reply(async move {
                            let Some((merged_context, payload)) = waiter.wait().await else {
                                return;
                            };
                            match submit_context_for_delivery(
                                &agent_runtime,
                                merged_context,
                                &payload.policy,
                            )
                            .await
                            {
                                Ok(Some((task, receiver))) => {
                                    crate::agent::output::deliver(
                                        payload.reply_context,
                                        task,
                                        receiver,
                                        payload.policy,
                                        payload.quote_plan,
                                        payload.alert_meta,
                                    )
                                    .await;
                                }
                                Ok(None) => {}
                                Err(nuono_error::NuonoError::PermissionDenied(message)) => {
                                    payload
                                        .reply_context
                                        .send_reply_text(message, "AgentRuntime")
                                        .await;
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "连发合并后 Agent 任务提交失败");
                                    if let Some(fallback) = payload
                                        .alert_meta
                                        .error_reply
                                        .as_deref()
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        payload
                                            .reply_context
                                            .send_reply_text(fallback.to_owned(), "AgentRuntime")
                                            .await;
                                    }
                                    crate::agent::alerts::notify_owner_ai_error(
                                        &payload.alert_meta.throttle,
                                        &db,
                                        &config,
                                        &payload.reply_context,
                                        payload.alert_meta.build_alert(
                                            "failed",
                                            None,
                                            format!("Agent 任务提交失败：{error}"),
                                        ),
                                    )
                                    .await;
                                }
                            }
                        })
                        .await;
                    if let Err(error) = spawn_result {
                        tracing::warn!(%error, "Agent 连发防抖后台任务派发失败");
                        if let Some(fallback) = alert_meta
                            .error_reply
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            ctx.send_reply_text(fallback.to_owned(), "AgentRuntime")
                                .await;
                        }
                        crate::agent::alerts::notify_owner_ai_error(
                            &self.alert_throttle,
                            &self.db,
                            &self.config,
                            ctx,
                            alert_meta.build_alert(
                                "failed",
                                None,
                                format!("Agent 回复任务派发失败：{error}"),
                            ),
                        )
                        .await;
                    }
                }
                ctx.blocked = true;
                return Ok(());
            }
        }
        let (task, receiver) =
            match submit_context_for_delivery(&self.agent_runtime, context, &policy).await {
                Ok(Some(submitted)) => submitted,
                Ok(None) => return Ok(()),
                Err(nuono_error::NuonoError::PermissionDenied(message)) => {
                    ctx.send_reply_text(message, "AgentRuntime").await;
                    ctx.blocked = true;
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(%error, "Agent 任务提交失败");
                    if let Some(fallback) = alert_meta
                        .error_reply
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        ctx.send_reply_text(fallback.to_owned(), "AgentRuntime")
                            .await;
                    }
                    crate::agent::alerts::notify_owner_ai_error(
                        &self.alert_throttle,
                        &self.db,
                        &self.config,
                        ctx,
                        alert_meta.build_alert(
                            "failed",
                            None,
                            format!("Agent 任务提交失败：{error}"),
                        ),
                    )
                    .await;
                    ctx.blocked = true;
                    return Ok(());
                }
            };
        // 提取并保留原生传输通道或旧版发送端供后台回复任务使用，同时立即释放入站事件循环。
        let reply_context = build_reply_context(ctx, &resolved_delivery, &reply_message_type);
        let delivery_alert_meta = alert_meta.clone();
        let delivery = self
            .agent_runtime
            .spawn_reply(async move {
                crate::agent::output::deliver(
                    reply_context,
                    task,
                    receiver,
                    policy,
                    quote_plan,
                    delivery_alert_meta,
                )
                .await;
            })
            .await;
        if let Err(error) = delivery {
            tracing::warn!(%error, "Agent 回复后台任务派发失败");
            if let Some(fallback) = alert_meta
                .error_reply
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                ctx.send_reply_text(fallback.to_owned(), "AgentRuntime")
                    .await;
            }
            crate::agent::alerts::notify_owner_ai_error(
                &self.alert_throttle,
                &self.db,
                &self.config,
                ctx,
                alert_meta.build_alert("failed", None, format!("Agent 回复任务派发失败：{error}")),
            )
            .await;
        }
        ctx.blocked = true;
        Ok(())
    }
}

/// 事件发布阶段。
///
/// 保存入站消息历史，并向事件总线发布 `MessageReceived`。
pub struct EventPublishRuntimeStage {
    db: Database,
    event_bus: Arc<EventBus>,
}

impl EventPublishRuntimeStage {
    pub fn new(db: Database, event_bus: Arc<EventBus>) -> Self {
        Self { db, event_bus }
    }
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for EventPublishRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        RuntimeEventStage::EventPublish
    }

    async fn handle(&self, ctx: &mut RuntimeEventContext) -> Result<()> {
        if ctx.is_notice && !ctx.is_message {
            self.event_bus
                .publish(Event::new(
                    EventType::NoticeReceived,
                    ctx.bot_id,
                    ctx.event.clone(),
                ))
                .await;
            return Ok(());
        }
        let bid = ctx
            .domain_event
            .as_ref()
            .map(|event| event.bot.account_id.value().to_string())
            .unwrap_or_else(|| ctx.bot_id.to_string());
        let mut history_event = ctx.event.clone();
        if let Some(domain_event) = ctx.domain_event.as_ref()
            && let Some(obj) = history_event.as_object_mut()
        {
            obj.entry("platform".to_owned())
                .or_insert_with(|| serde_json::json!(domain_event.bot.platform().as_str()));
            let instance_id = domain_event.bot.instance_id.as_str();
            if !instance_id.is_empty() {
                obj.entry("bot_instance_id".to_owned())
                    .or_insert_with(|| serde_json::json!(instance_id));
            }
        }
        // 采用同步有界通道尽力入队（try_send），队列满时的丢弃计数由写入端统计；
        // 绝不能在这里 spawn 异步任务等待入队，否则通道满时会演变成无上限的后台任务积压。
        let _ = self
            .db
            .save_message_history(&bid, &history_event, "inbound")
            .await;
        self.event_bus
            .publish(Event::new(
                EventType::MessageReceived,
                ctx.bot_id,
                ctx.event.clone(),
            ))
            .await;

        Ok(())
    }
}
