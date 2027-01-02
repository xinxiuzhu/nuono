//! Agent 多轮推理与工具批次并发执行主循环。

use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    pin::Pin,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use nuono_app::ai::{ChatMessage, ChatRequest, ChatToolCall};
use nuono_error::{NuonoError, Result};
use serde_json::json;
use tokio::sync::watch;

use crate::{
    AgentContext, AutonomyLevel,
    children::{DELEGATE_TOOL, delegation_tool},
    execution::ToolExecutionService,
    input::{append_reply_context, trim_history_images},
    runtime::{AgentRuntime, ProviderRouteScenario},
    store::AgentRunRecord,
    tool::{
        ToolExecution, ToolExecutionStatus, ToolPlan, ToolRegistry, append_tool_result,
        trim_tool_images,
    },
};

use super::{
    guard::{RunGuard, SteeringInput},
    model::{
        AgentRunErrorInfo, AgentRunReply, Checkpoint, RunDiagnostics, RunTraceStep,
        assistant_readonly_subset, autonomy_code, checkpoint_used_memory, effective_run_autonomy,
        history_session, is_active, push_trace_step, tool_status_code, truncate_trace_text,
    },
};

/// 根据会话来源生成面向前台聊天对象的异常兜底文本：
/// Web 个人助手保留温和提示；外接聊天平台严格按角色卡 `error_reply` 回复，留空则静默，绝不暴露底层技术报错。
fn user_facing_error_reply(ctx: &AgentContext) -> String {
    if ctx.account_chat.is_some() {
        return "模型暂时不可用，请稍后再试。".into();
    }
    ctx.persona
        .as_ref()
        .and_then(|persona| persona.error_reply_text())
        .unwrap_or_default()
        .to_owned()
}

/// 从待执行工具队列头部提取一批可并行且资源无冲突的连续调用前缀，保持模型原始调用顺序。
fn plan_tool_wave(
    registry: &ToolRegistry,
    context: &AgentContext,
    pending: &VecDeque<ChatToolCall>,
    remaining_calls: u32,
) -> Vec<(ChatToolCall, ToolPlan)> {
    let mut wave: Vec<(ChatToolCall, ToolPlan)> = Vec::new();
    for call in pending
        .iter()
        .take(registry.concurrency_limit().min(remaining_calls as usize))
    {
        let plan = registry.plan(&call.name, context, &call.arguments);
        if !wave.is_empty()
            && (!plan.permits_parallel_dispatch()
                || wave
                    .iter()
                    .any(|(_, previous)| previous.scheduling.conflicts_with(&plan.scheduling)))
        {
            break;
        }
        let parallel = plan.permits_parallel_dispatch();
        wave.push((call.clone(), plan));
        if !parallel {
            break;
        }
    }
    wave
}

/// 在当前任务内并发轮询同一批次的工具调用（不通过 `tokio::spawn` 分离后台任务）。
/// 若外层 Future 被丢弃，所有进行中的工具调用会在写入终态检查点前一并取消；返回结果严格保持模型调用顺序。
async fn execute_tool_wave(
    service: &ToolExecutionService,
    context: &AgentContext,
    autonomy: AutonomyLevel,
    run_id: &str,
    wave: Vec<(ChatToolCall, ToolPlan)>,
) -> Vec<Result<ToolExecution>> {
    let mut futures = wave
        .into_iter()
        .map(|(call, plan)| {
            Some(Box::pin(service.execute_planned_for_run(
                context.clone(),
                autonomy,
                plan,
                call.arguments,
                run_id,
            ))
                as Pin<
                    Box<dyn Future<Output = Result<ToolExecution>> + Send + '_>,
                >)
        })
        .collect::<Vec<_>>();
    let mut results = (0..futures.len()).map(|_| None).collect::<Vec<_>>();
    poll_fn(move |cx| {
        for (index, future) in futures.iter_mut().enumerate() {
            if let Some(task) = future
                && let Poll::Ready(result) = task.as_mut().poll(cx)
            {
                results[index] = Some(result);
                *future = None;
            }
        }
        if futures.iter().all(Option::is_none) {
            Poll::Ready(
                std::mem::take(&mut results)
                    .into_iter()
                    .map(|result| result.expect("completed tool wave"))
                    .collect(),
            )
        } else {
            Poll::Pending
        }
    })
    .await
}

impl AgentRuntime {
    pub(crate) fn drive_run<'a>(
        &'a self,
        run: AgentRunRecord,
        state: Checkpoint,
        guard: &'a RunGuard,
    ) -> Pin<Box<dyn Future<Output = Result<AgentRunReply>> + Send + 'a>> {
        self.drive_run_with_output(run, state, guard, None)
    }

    pub(super) fn drive_run_with_output<'a>(
        &'a self,
        mut run: AgentRunRecord,
        mut state: Checkpoint,
        guard: &'a RunGuard,
        progress: Option<&'a watch::Sender<crate::output::OutputProgress>>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentRunReply>> + Send + 'a>> {
        Box::pin(async move {
            let started = Instant::now();
            let previously_active = state.active_ms;
            let mut cancel = guard.control.cancel.subscribe();
            let limits = state.limits.clone().unwrap_or_else(|| self.limits.clone());
            let _child_slot = if run.parent_id.is_some() && !*cancel.borrow() {
                let remaining = limits
                    .timeout
                    .saturating_sub(Duration::from_millis(state.active_ms));
                tokio::select! {
                    biased;
                    _ = cancel.changed() => None,
                    acquired = tokio::time::timeout(remaining, self.child_slots.clone().acquire_owned()) => match acquired {
                        Ok(Ok(permit)) => Some(permit),
                        _ => {
                            state.active_ms = previously_active.saturating_add(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                            return self.finish_run(&mut run, &mut state, "timed_out", "子任务等待名额超时".into()).await;
                        },
                    },
                }
            } else {
                None
            };
            let mut context_overflow_retried = false;
            loop {
                state.active_ms = previously_active
                    .saturating_add(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                if *cancel.borrow() {
                    return self
                        .finish_run(&mut run, &mut state, "cancelled", "任务已取消".into())
                        .await;
                }
                let remaining = limits
                    .timeout
                    .saturating_sub(Duration::from_millis(state.active_ms));
                if remaining.is_zero()
                    || state.tokens >= limits.max_tokens
                    || (state.tool_calls >= limits.max_tool_calls && state.delegation.is_none())
                {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "budget_exceeded",
                            "任务达到执行预算，已停止后续步骤".into(),
                        )
                        .await;
                }
                let cfg = self.config.ai_settings().await;
                if !cfg.agent_memory_enabled && checkpoint_used_memory(&state) {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "cancelled",
                            "长期记忆已关闭，当前任务已结束，请重新发送消息。".into(),
                        )
                        .await;
                }
                if cfg.agent_memory_enabled {
                    state.memory_enabled = Some(true);
                }
                let policy = self.load_policy(&cfg);
                if let Some(parent_id) = &run.parent_id
                    && !self
                        .db
                        .get_agent_run(parent_id)
                        .await?
                        .is_some_and(|parent| is_active(&parent.status))
                {
                    return self
                        .finish_run(&mut run, &mut state, "cancelled", "父任务已停止".into())
                        .await;
                }
                if !state.context.enabled_in(&cfg)
                    || policy.context_rejection(&state.context).is_some()
                {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "rejected",
                            "当前配置已停止该任务".into(),
                        )
                        .await;
                }
                if !state.pending.is_empty() {
                    // 派发前先保持该调用留在队列头部，以便检查点与子任务准备流程读取；若提前弹出则会破坏恢复状态。
                    #[expect(
                        clippy::manual_pop_if,
                        reason = "delegation preparation and its checkpoint must see the queued call before rejection consumes it"
                    )]
                    if state
                        .pending
                        .front()
                        .is_some_and(|call| call.name == DELEGATE_TOOL)
                    {
                        if state.delegation.is_none() {
                            state.tool_calls += 1;
                            if !self.checkpoint(&mut run, &state).await? {
                                return Err(NuonoError::Conflict("任务状态已变化".into()));
                            }
                            if let Err(error) = self
                                .prepare_delegation(&mut run, &mut state, &cfg, &policy)
                                .await
                            {
                                let call = state.pending.pop_front().expect("delegation call");
                                let result = ToolExecution {
                                    tool_name: call.name,
                                    risk_level: Some(crate::tool::ToolRiskLevel::LowRisk),
                                    status: ToolExecutionStatus::Rejected,
                                    input: call.arguments,
                                    output: json!({"error":error.to_string()}),
                                    images: Vec::new(),
                                    elapsed_ms: 0,
                                };
                                let service = ToolExecutionService::new(
                                    self.db.clone(),
                                    self.config.clone(),
                                    self.tool_registry.clone(),
                                );
                                if let Err(error) =
                                    service.save_tool_receipt(&state.context, &result).await
                                {
                                    tracing::warn!(
                                        error_kind = error.kind(),
                                        "Delegation rejection receipt failed"
                                    );
                                }
                                append_tool_result(
                                    &mut state.messages,
                                    call.id.expect("normalized call id"),
                                    &result,
                                );
                                if !self.checkpoint(&mut run, &state).await? {
                                    return Err(NuonoError::Conflict("任务状态已变化".into()));
                                }
                                continue;
                            }
                        }
                        let remaining = limits.timeout.saturating_sub(
                            Duration::from_millis(previously_active)
                                .saturating_add(started.elapsed()),
                        );
                        let ids = state
                            .delegation
                            .as_ref()
                            .expect("prepared delegation")
                            .children
                            .clone();
                        let mut work = Box::pin(self.drive_dag_children(&run, &ids));
                        let result = tokio::select! {
                            biased;
                            _ = cancel.changed() => { continue; }
                            result = &mut work => Some(result),
                            _ = tokio::time::sleep(remaining) => {
                                // 在丢弃子任务驱动 Future 前先广播取消信号，确保子任务按取消状态收尾，而非因父任务检查点较慢被标为异常中断。
                                for control in self.runs.iter() {
                                    if ids.contains(&control.id) {
                                        control.cancel.send_replace(true);
                                    }
                                }
                                None
                            }
                        };
                        drop(work);
                        state.active_ms = previously_active.saturating_add(
                            started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                        );
                        match result {
                            Some(result) => result?,
                            None => {
                                return self
                                    .finish_run(
                                        &mut run,
                                        &mut state,
                                        "timed_out",
                                        "任务等待子任务超时".into(),
                                    )
                                    .await;
                            }
                        }
                        if let Some(reply) = self.consume_delegation(&mut run, &mut state).await? {
                            return Ok(reply);
                        }
                        continue;
                    }
                    let wave = plan_tool_wave(
                        &self.tool_registry,
                        &state.context,
                        &state.pending,
                        limits.max_tool_calls - state.tool_calls,
                    );
                    let calls = wave
                        .iter()
                        .map(|(call, _)| call.clone())
                        .collect::<Vec<_>>();
                    // 分发前写入精确批次。被中断的 running 调用绝不自动重放。
                    state.tool_calls += calls.len() as u32;
                    if !self.checkpoint(&mut run, &state).await? {
                        return Err(NuonoError::Conflict("任务已被其他执行器处理".into()));
                    }
                    let mut service = ToolExecutionService::new(
                        self.db.clone(),
                        self.config.clone(),
                        self.tool_registry.clone(),
                    )
                    .with_memory_recaller(Arc::new(self.clone()));
                    if let Some(decision) = &self.decision_port {
                        service = service.with_decision_port(decision.clone());
                    }
                    let remaining = limits.timeout.saturating_sub(
                        Duration::from_millis(previously_active).saturating_add(started.elapsed()),
                    );
                    let autonomy =
                        effective_run_autonomy(&state.context, state.child_scope.as_ref(), &cfg);
                    if let Some(tx) = progress {
                        let active_tools = wave.iter().map(|(call, _)| call.name.clone()).collect();
                        tx.send_replace(crate::output::OutputProgress {
                            content: String::new(),
                            active_tools,
                            complete: false,
                        });
                    }
                    let result = tokio::select! {
                        biased;
                        _ = cancel.changed() => { continue; }
                        result = tokio::time::timeout(remaining, execute_tool_wave(&service, &state.context, autonomy, &run.id, wave)) => result,
                    };
                    if let Some(tx) = progress {
                        tx.send_replace(crate::output::OutputProgress {
                            content: String::new(),
                            active_tools: Vec::new(),
                            complete: false,
                        });
                    }
                    state.active_ms = previously_active
                        .saturating_add(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                    let Ok(executions) = result else {
                        return self
                            .finish_run(
                                &mut run,
                                &mut state,
                                "timed_out",
                                "任务执行超时，已停止后续步骤".into(),
                            )
                            .await;
                    };
                    for (call, result) in calls.into_iter().zip(executions) {
                        let execution = result.unwrap_or_else(|error| ToolExecution {
                            tool_name: call.name.clone(),
                            risk_level: None,
                            status: ToolExecutionStatus::Rejected,
                            input: call.arguments.clone(),
                            output: json!({"error":error.to_string()}),
                            images: Vec::new(),
                            elapsed_ms: 0,
                        });
                        if matches!(
                            execution.status,
                            ToolExecutionStatus::Failed
                                | ToolExecutionStatus::Timeout
                                | ToolExecutionStatus::Rejected
                        ) {
                            tracing::warn!(
                                round = state.rounds,
                                tool = %execution.tool_name,
                                status = %tool_status_code(execution.status),
                                elapsed_ms = execution.elapsed_ms,
                                error = execution
                                    .output
                                    .get("error")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or_default(),
                                "工具执行失败"
                            );
                        }
                        push_trace_step(
                            &mut state.trace,
                            RunTraceStep {
                                round: state.rounds,
                                kind: "tool_call".into(),
                                model: None,
                                tool_name: Some(execution.tool_name.clone()),
                                status: Some(tool_status_code(execution.status).into()),
                                input: Some(truncate_trace_text(
                                    &execution.input.to_string(),
                                    2048,
                                )),
                                output: Some(truncate_trace_text(
                                    &execution.output.to_string(),
                                    4096,
                                )),
                                reasoning: None,
                                elapsed_ms: Some(execution.elapsed_ms),
                                tokens: None,
                                prompt_tokens: None,
                                cached_tokens: None,
                            },
                        );
                        if execution.status == ToolExecutionStatus::PendingApproval {
                            run.approval_id =
                                nuono_domain::scalar::wire_i64(&execution.output["approval_id"]);
                            let id = run
                                .approval_id
                                .ok_or_else(|| NuonoError::Validation("审批回执缺少编号".into()))?;
                            // 把排队指令排入持久化暂停检查点。
                            state.steering.append(
                                &mut guard
                                    .control
                                    .steering
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .messages,
                            );
                            let reply =
                                format!("任务 {} 等待工具 {} 的审批 #{id}", run.id, call.name);
                            return self
                                .finish_run(&mut run, &mut state, "waiting_approval", reply)
                                .await;
                        }
                        if execution.status == ToolExecutionStatus::Succeeded
                            && call.name == "media.generate_image"
                            && let Some(filename) = execution
                                .output
                                .get("media_filename")
                                .and_then(serde_json::Value::as_str)
                            && nuono_ai::image_gen::is_safe_generated_media_filename(filename)
                            && state.generated_images.len() < 4
                            && !state
                                .generated_images
                                .iter()
                                .any(|existing| existing == filename)
                        {
                            state.generated_images.push(filename.to_string());
                        }
                        if execution.status == ToolExecutionStatus::Succeeded
                            && call.name == "media.speak"
                            && let Some(filename) = execution
                                .output
                                .get("audio_filename")
                                .and_then(serde_json::Value::as_str)
                            && nuono_ai::image_gen::is_safe_generated_media_filename(filename)
                            && state.generated_audio.len() < 2
                            && !state
                                .generated_audio
                                .iter()
                                .any(|existing| existing == filename)
                        {
                            state.generated_audio.push(filename.to_string());
                        }
                        state.pending.pop_front();
                        append_tool_result(
                            &mut state.messages,
                            call.id.expect("normalized call id"),
                            &execution,
                        );
                    }
                    if !self.checkpoint(&mut run, &state).await? {
                        return Err(NuonoError::Conflict("任务状态已变化".into()));
                    }
                    continue;
                }
                if state.rounds >= limits.max_rounds {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "budget_exceeded",
                            "任务达到推理轮数上限".into(),
                        )
                        .await;
                }
                state.steering.append(
                    &mut guard
                        .control
                        .steering
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .messages,
                );
                let steering_history = history_session(&run, &state);
                for input in state.steering.drain(..) {
                    let (role, content) = input.storage()?;
                    let mut message = input.chat_message();
                    if let SteeringInput::Message(record) = &input {
                        let history = self.load_history(&steering_history).await;
                        append_reply_context(
                            &mut message,
                            record.reply_to_message_id.as_deref(),
                            None,
                            &history,
                        );
                    }
                    self.db
                        .save_ai_conversation(&steering_history, role, &content)
                        .await?;
                    state.messages.push(message);
                }
                trim_history_images(&mut state.messages);
                trim_tool_images(&mut state.messages);
                let ai_cfg = cfg.model_config();
                let autonomy =
                    effective_run_autonomy(&state.context, state.child_scope.as_ref(), &cfg);
                let readonly_subset = assistant_readonly_subset(&state.context, &cfg);
                let mut tools = Vec::new();
                let mut plugin_allowed_cache = std::collections::HashMap::<String, bool>::new();
                for tool in self
                    .tool_registry
                    .chat_tools_for_context(&state.context, autonomy, cfg.agent_memory_enabled)
                    .into_iter()
                    .filter(|tool| {
                        !readonly_subset
                            || matches!(
                                tool.name.as_str(),
                                "memory.read"
                                    | "web.search"
                                    | "web.fetch"
                                    | "media.generate_image"
                                    | "media.speak"
                            )
                    })
                    .filter(|tool| {
                        tool.name != "media.generate_image" || cfg.image_gen_model_id.is_some()
                    })
                    .filter(|tool| tool.name != "media.speak" || cfg.tts_model_id.is_some())
                    .filter(|tool| policy.allows_tool(&tool.name))
                    .filter(|tool| cfg.web.allows_tool(&tool.name))
                    .filter(|tool| {
                        state
                            .child_scope
                            .as_ref()
                            .is_none_or(|scope| scope.allowed_tools.contains(&tool.name))
                    })
                    .filter(|tool| {
                        state.child_scope.as_ref().is_none_or(|scope| {
                            self.tool_registry.get(&tool.name).is_some_and(|current| {
                                scope.tool_risks.get(&tool.name).copied()
                                    == Some(current.risk_level())
                            })
                        })
                    })
                {
                    if let Some(plugin_name) =
                        nuono_app::agent::policy::plugin_name_from_tool(&tool.name)
                    {
                        let allowed = match plugin_allowed_cache.get(plugin_name) {
                            Some(cached) => *cached,
                            None => {
                                let ok = self
                                    .db
                                    .is_plugin_allowed_for_context(plugin_name, &state.context)
                                    .await
                                    .unwrap_or(false);
                                plugin_allowed_cache.insert(plugin_name.to_owned(), ok);
                                ok
                            }
                        };
                        if !allowed {
                            continue;
                        }
                    }
                    tools.push(tool);
                }
                if run.parent_id.is_none()
                    && state.context.account_chat.is_none()
                    && autonomy != AutonomyLevel::ReplyOnly
                    && policy.allows_tool(DELEGATE_TOOL)
                {
                    tools.push(delegation_tool(&tools));
                }
                state.diagnostics = Some(RunDiagnostics {
                    model: ai_cfg.model.clone(),
                    autonomy: autonomy_code(autonomy).into(),
                    available_tools: tools.iter().map(|tool| tool.name.clone()).collect(),
                });
                let round_started = Instant::now();
                let temperature =
                    state
                        .context
                        .persona
                        .as_ref()
                        .map_or(cfg.temperature, |persona| {
                            persona
                                .expression_style
                                .resolve_temperature(cfg.temperature)
                        });
                let persona_max_output = state
                    .context
                    .persona
                    .as_ref()
                    .and_then(|p| p.max_output_tokens)
                    .map_or(cfg.max_tokens, |limit| limit.max(1).min(cfg.max_tokens));
                let is_web_assistant = state
                    .context
                    .account_chat
                    .as_ref()
                    .is_some_and(|chat| chat.assistant);
                let output = progress.filter(|_| {
                    run.parent_id.is_none()
                        && (is_web_assistant
                            || (autonomy == AutonomyLevel::ReplyOnly && state.rounds == 0))
                });
                let mut usage_ai_cfg = ai_cfg.clone();
                usage_ai_cfg
                    .extra
                    .insert("nuono.usage.source".into(), "agent".into());
                usage_ai_cfg
                    .extra
                    .insert("nuono.usage.quota_counted".into(), "1".into());
                if let Some(account_id) = state.context.effective_quota_account_id() {
                    usage_ai_cfg
                        .extra
                        .insert("nuono.usage.account_id".into(), account_id.to_string());
                }
                if let Some(group_id) = state.context.quota_group_id {
                    usage_ai_cfg
                        .extra
                        .insert("nuono.usage.group_id".into(), group_id.to_string());
                }
                if let Some(persona) = state.context.persona.as_ref() {
                    usage_ai_cfg
                        .extra
                        .insert("nuono.usage.persona_id".into(), persona.id.clone());
                }
                let candidates = self
                    .build_provider_candidates(
                        &cfg,
                        &usage_ai_cfg,
                        if state.rounds == 0 {
                            ProviderRouteScenario::Chat
                        } else {
                            ProviderRouteScenario::Tool
                        },
                    )
                    .await;
                let active_window = candidates
                    .iter()
                    .find_map(|candidate| candidate.context_window)
                    .unwrap_or(crate::context::DEFAULT_CONTEXT_WINDOW);
                let round_budget =
                    crate::context::ContextBudget::new(active_window, persona_max_output);
                crate::context::fold_stale_tool_outputs(&mut state.messages, &round_budget);
                let messages = state.messages.clone();
                let history_session = history_session(&run, &state);
                let request = ChatRequest::new(messages)
                    .with_model(ai_cfg.model.clone())
                    .with_temperature(temperature)
                    .with_max_tokens(
                        persona_max_output.min(
                            limits
                                .max_tokens
                                .saturating_sub(state.tokens)
                                .min(u32::MAX as u64) as u32,
                        ),
                    )
                    .with_tools(tools)
                    .with_session_id(nuono_app::model_catalog::stable_session_uuid(
                        &history_session,
                    ));
                if let Some(diag) = state.diagnostics.as_mut()
                    && diag.model.trim().is_empty()
                    && let Some(first_model) = candidates
                        .iter()
                        .map(|c| c.model.trim())
                        .find(|m| !m.is_empty())
                {
                    diag.model = first_model.to_owned();
                }
                state.rounds += 1;
                if !self.checkpoint(&mut run, &state).await? {
                    return Err(NuonoError::Conflict("任务状态已变化".into()));
                }
                let result = tokio::select! {
                    biased;
                    _ = cancel.changed() => { continue; }
                    result = tokio::time::timeout(remaining, self.chat_with_fallback_output(&state.context, &history_session, candidates, request, cfg.provider_timeout_secs.clamp(1, 300), checkpoint_used_memory(&state), true, output)) => result,
                };
                state.active_ms = previously_active
                    .saturating_add(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                if checkpoint_used_memory(&state)
                    && !self.config.ai_settings().await.agent_memory_enabled
                {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "cancelled",
                            "长期记忆已关闭，当前任务已结束，请重新发送消息。".into(),
                        )
                        .await;
                }
                let round_elapsed_ms =
                    round_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let mut response = match result {
                    Ok(Ok((response, _))) => {
                        if let Some(diag) = state.diagnostics.as_mut()
                            && !response.model.trim().is_empty()
                        {
                            diag.model = response.model.clone();
                        }
                        response
                    }
                    Ok(Err(error)) => {
                        if matches!(&error, nuono_app::ai::AiError::ContextLengthExceeded(_, _))
                            && !context_overflow_retried
                        {
                            context_overflow_retried = true;
                            let before_tokens =
                                crate::context::estimate_messages_tokens(&state.messages);
                            let mut reduced = crate::context::fold_tool_outputs_aggressively(
                                &mut state.messages,
                                round_budget.input_limit / 2,
                            ) > 0;
                            if self
                                .try_shrink_overflow_messages(
                                    &state.context,
                                    &history_session,
                                    &cfg,
                                    &round_budget,
                                    &mut state.messages,
                                )
                                .await
                            {
                                reduced = true;
                            }
                            let after_tokens =
                                crate::context::estimate_messages_tokens(&state.messages);
                            if reduced || after_tokens < before_tokens {
                                state.rounds = state.rounds.saturating_sub(1);
                                tracing::warn!(
                                    before_tokens,
                                    after_tokens,
                                    "上游报告上下文超长，已完成应急压缩并重试一次"
                                );
                                continue;
                            }
                        }
                        if let nuono_app::ai::AiError::LocalQuotaExceeded(reason) = &error {
                            let reply = if state.context.account_chat.is_some() {
                                reason.clone()
                            } else {
                                tracing::info!(
                                    reason = %reason,
                                    persona = ?state.context.persona.as_ref().map(|p| &p.name),
                                    "任务执行中途触发 AI Token 额度上限，按角色超额回复策略处理"
                                );
                                state
                                    .context
                                    .persona
                                    .as_ref()
                                    .and_then(|p| p.quota_exceeded_reply_text())
                                    .unwrap_or_default()
                                    .to_owned()
                            };
                            push_trace_step(
                                &mut state.trace,
                                RunTraceStep {
                                    round: state.rounds,
                                    kind: "error".into(),
                                    model: state.diagnostics.as_ref().map(|d| d.model.clone()),
                                    tool_name: None,
                                    status: Some("budget_exceeded".into()),
                                    input: None,
                                    output: Some(truncate_trace_text(reason, 2048)),
                                    reasoning: None,
                                    elapsed_ms: Some(round_elapsed_ms),
                                    tokens: None,
                                    prompt_tokens: None,
                                    cached_tokens: None,
                                },
                            );
                            return self
                                .finish_run(&mut run, &mut state, "budget_exceeded", reply)
                                .await;
                        }
                        let status = if matches!(&error, nuono_app::ai::AiError::Timeout(_)) {
                            "timed_out"
                        } else {
                            "failed"
                        };
                        let detail = format!("模型调用失败：{error}");
                        let model = state.diagnostics.as_ref().map(|d| d.model.clone());
                        let user_reply = user_facing_error_reply(&state.context);
                        push_trace_step(
                            &mut state.trace,
                            RunTraceStep {
                                round: state.rounds,
                                kind: "error".into(),
                                model: model.clone(),
                                tool_name: None,
                                status: Some(status.into()),
                                input: None,
                                output: Some(truncate_trace_text(&detail, 2048)),
                                reasoning: None,
                                elapsed_ms: Some(round_elapsed_ms),
                                tokens: None,
                                prompt_tokens: None,
                                cached_tokens: None,
                            },
                        );
                        return self
                            .finish_run_with_error(
                                &mut run,
                                &mut state,
                                status,
                                user_reply,
                                Some(AgentRunErrorInfo {
                                    status: status.to_owned(),
                                    model,
                                    detail,
                                }),
                            )
                            .await;
                    }
                    Err(_) => {
                        let model = state.diagnostics.as_ref().map(|d| d.model.clone());
                        let detail = "任务推理超时".to_owned();
                        let user_reply = user_facing_error_reply(&state.context);
                        push_trace_step(
                            &mut state.trace,
                            RunTraceStep {
                                round: state.rounds,
                                kind: "error".into(),
                                model: model.clone(),
                                tool_name: None,
                                status: Some("timed_out".into()),
                                input: None,
                                output: Some(detail.clone()),
                                reasoning: None,
                                elapsed_ms: Some(round_elapsed_ms),
                                tokens: None,
                                prompt_tokens: None,
                                cached_tokens: None,
                            },
                        );
                        return self
                            .finish_run_with_error(
                                &mut run,
                                &mut state,
                                "timed_out",
                                user_reply,
                                Some(AgentRunErrorInfo {
                                    status: "timed_out".to_owned(),
                                    model,
                                    detail,
                                }),
                            )
                            .await;
                    }
                };
                if !response.model.trim().is_empty()
                    && let Some(diag) = state.diagnostics.as_mut()
                {
                    diag.model = response.model.clone();
                }
                let used = response.usage.total_tokens.max(
                    response
                        .usage
                        .prompt_tokens
                        .saturating_add(response.usage.completion_tokens),
                );
                state.tokens = state.tokens.saturating_add(u64::from(used));
                let round_prompt_tokens = u64::from(response.usage.prompt_tokens);
                let round_cached_tokens = response.usage.cached_input_tokens.map(u64::from);
                if round_prompt_tokens > 0 {
                    state.prompt_tokens = state.prompt_tokens.saturating_add(round_prompt_tokens);
                }
                if let Some(cached) = round_cached_tokens {
                    state.cached_tokens = state.cached_tokens.saturating_add(cached);
                }
                let round_model = (!response.model.trim().is_empty())
                    .then(|| response.model.clone())
                    .or_else(|| state.diagnostics.as_ref().map(|d| d.model.clone()));
                let round_reasoning = response
                    .reasoning
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_trace_text(s, 8192));
                if response.tool_calls.is_empty()
                    && autonomy != AutonomyLevel::ReplyOnly
                    && let Some(call) = crate::runtime::parse_tool_call(&response.content)
                {
                    response.tool_calls.push(ChatToolCall {
                        id: None,
                        name: call.name,
                        arguments: call.input,
                    });
                }
                if response.tool_calls.is_empty() {
                    if let Some(reasoning) = round_reasoning {
                        push_trace_step(
                            &mut state.trace,
                            RunTraceStep {
                                round: state.rounds,
                                kind: "thinking".into(),
                                model: round_model.clone(),
                                tool_name: None,
                                status: None,
                                input: None,
                                output: None,
                                reasoning: Some(reasoning),
                                elapsed_ms: Some(round_elapsed_ms),
                                tokens: Some(u64::from(used)),
                                prompt_tokens: None,
                                cached_tokens: None,
                            },
                        );
                    }
                    push_trace_step(
                        &mut state.trace,
                        RunTraceStep {
                            round: state.rounds,
                            kind: "reply".into(),
                            model: round_model,
                            tool_name: None,
                            status: Some("completed".into()),
                            input: None,
                            output: Some(truncate_trace_text(&response.content, 4096)),
                            reasoning: None,
                            elapsed_ms: Some(round_elapsed_ms),
                            tokens: Some(u64::from(used)),
                            prompt_tokens: (round_prompt_tokens > 0).then_some(round_prompt_tokens),
                            cached_tokens: round_cached_tokens,
                        },
                    );
                    // 最终推理期间到达的输入再给一轮，而不是直接丢弃。
                    let queue_empty = {
                        let mut queue = guard
                            .control
                            .steering
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if queue.messages.is_empty() {
                            queue.closed = true;
                            true
                        } else {
                            false
                        }
                    };
                    if !queue_empty {
                        let cleaned = nuono_app::agent::input::strip_leaked_history_metadata(
                            &response.content,
                        );
                        state.messages.push(
                            ChatMessage::assistant(cleaned)
                                .with_continuation(response.continuation),
                        );
                        continue;
                    }
                    return self
                        .finish_run(&mut run, &mut state, "completed", response.content)
                        .await;
                }
                if autonomy == AutonomyLevel::ReplyOnly
                    || (readonly_subset
                        && response.tool_calls.iter().any(|call| {
                            !matches!(
                                call.name.as_str(),
                                "memory.read" | "web.search" | "web.fetch" | "media.generate_image"
                            )
                        }))
                {
                    return self
                        .finish_run(
                            &mut run,
                            &mut state,
                            "rejected",
                            "当前配置不允许工具调用".into(),
                        )
                        .await;
                }
                let mut ids = std::collections::HashSet::new();
                for (index, call) in response.tool_calls.iter_mut().enumerate() {
                    let id = call
                        .id
                        .get_or_insert_with(|| format!("{}_{}_{}", run.id, state.rounds, index));
                    if id.is_empty() || !ids.insert(id.clone()) {
                        return self
                            .finish_run(
                                &mut run,
                                &mut state,
                                "failed",
                                "模型返回重复或空工具调用编号".into(),
                            )
                            .await;
                    }
                }
                if round_reasoning.is_some()
                    || !response.content.trim().is_empty()
                    || round_cached_tokens.is_some()
                {
                    push_trace_step(
                        &mut state.trace,
                        RunTraceStep {
                            round: state.rounds,
                            kind: "thinking".into(),
                            model: round_model,
                            tool_name: None,
                            status: None,
                            input: None,
                            output: (!response.content.trim().is_empty())
                                .then(|| truncate_trace_text(&response.content, 2048)),
                            reasoning: round_reasoning,
                            elapsed_ms: Some(round_elapsed_ms),
                            tokens: Some(u64::from(used)),
                            prompt_tokens: (round_prompt_tokens > 0).then_some(round_prompt_tokens),
                            cached_tokens: round_cached_tokens,
                        },
                    );
                }
                state.messages.push(
                    ChatMessage::assistant(response.content)
                        .with_tool_calls(response.tool_calls.clone())
                        .with_continuation(response.continuation),
                );
                state.pending.extend(response.tool_calls);
            }
        })
    }
}
