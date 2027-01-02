//! AI Agent 轻量定时提醒工具组（`reminder.create` / `reminder.list` / `reminder.cancel`）
//! 与后台到期投递调度循环。支持相对延时与本地绝对时间，严格按用户和会话隔离权限与配额。

use crate::{
    core::{RuntimeActionRouter, RuntimeBotRoute},
    db::{AiReminderRecord, Database, NewAiReminder},
    error::{NuonoError, Result},
};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use nuono_agent::{
    AgentContext,
    tool::{
        AgentTool, AgentToolContext, ToolRegistry, ToolResource, ToolRiskLevel, ToolScheduling,
    },
};
use nuono_app::{
    action::ActionAuthority, business_runtime::BusinessGate, transport::TransportAction,
};
use nuono_domain::{
    Capability, ConversationRef, DeliveryTarget, IdentityKind, IdentityRef, IdentityScheme,
    MessageSegment, OutboundAction, Platform,
};
use nuono_plugin::core::runtime_transport::route_identity;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const CREATE_TOOL_NAME: &str = "reminder.create";
const LIST_TOOL_NAME: &str = "reminder.list";
const CANCEL_TOOL_NAME: &str = "reminder.cancel";

/// 提醒最小提前量（30 秒），避免刚设完就立即刷屏。
const MIN_DELAY_SECS: i64 = 30;
/// 提醒最大提前量（30 天），防止垃圾长期提醒堆积。
const MAX_DELAY_SECS: i64 = 30 * 24 * 3600;
/// 提醒正文最大字符数。
const MAX_CONTENT_CHARS: usize = 200;
/// 后台轮询周期（5 秒一次，轻量且误差可控）。
const REMINDER_TICK_INTERVAL: Duration = Duration::from_secs(5);
/// 离线宽限窗口（5 分钟内若机器人短暂重连则等待下次重试，超时后标记失败）。
const OFFLINE_GRACE_MS: i64 = 5 * 60 * 1000;
/// 过期自动作废阈值（超过 24 小时未触发的提醒不再补发，避免维护恢复后旧提醒刷屏）。
const STALE_EXPIRE_MS: i64 = 24 * 3600 * 1000;

pub(crate) fn register(
    registry: &ToolRegistry,
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
) {
    let create = ReminderCreateTool {
        db: db.clone(),
        action_router: Arc::clone(&action_router),
    };
    if registry.get(create.name()).is_none()
        && let Err(error) = registry.register(create)
    {
        tracing::error!(%error, "内置创建提醒工具注册失败");
    }

    let list = ReminderListTool {
        db: db.clone(),
        action_router: Arc::clone(&action_router),
    };
    if registry.get(list.name()).is_none()
        && let Err(error) = registry.register(list)
    {
        tracing::error!(%error, "内置查看提醒工具注册失败");
    }

    let cancel = ReminderCancelTool { db, action_router };
    if registry.get(cancel.name()).is_none()
        && let Err(error) = registry.register(cancel)
    {
        tracing::error!(%error, "内置取消提醒工具注册失败");
    }
}

/// 后台定时提醒轮询协程：等待业务许可放行后每 5 秒扫描到期提醒并通过统一动作路由器投递，随停机信号优雅退出。
pub(crate) async fn run_reminder_loop(
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
    business_gate: BusinessGate,
    mut stopped: watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = stopped.changed() => return,
        ready = business_gate.wait_until_running() => {
            if !ready {
                return;
            }
        }
    }

    let mut ticker = tokio::time::interval(REMINDER_TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => {
                if *stopped.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if !business_gate.is_running() {
                    if business_gate.is_closed() {
                        break;
                    }
                    continue;
                }
                let now_ms = nuono_storage::clock::db_now().timestamp_millis();
                if let Err(error) = dispatch_due_reminders(&db, &action_router, now_ms).await {
                    tracing::warn!(%error, "定时提醒轮询处理失败");
                }
            }
        }
    }
}

/// 执行单次到期提醒扫描与投递（独立为纯异步函数，方便单元测试直接驱动验证）。
pub(crate) async fn dispatch_due_reminders(
    db: &Database,
    action_router: &RuntimeActionRouter,
    now_ms: i64,
) -> Result<usize> {
    let due = db.list_due_ai_reminders(now_ms, 20).await?;
    let mut delivered = 0usize;
    for reminder in due {
        let overdue_ms = now_ms.saturating_sub(reminder.fire_at_ms);
        if overdue_ms > STALE_EXPIRE_MS {
            let _ = db
                .mark_ai_reminder_failed(
                    reminder.id,
                    now_ms,
                    "机器人离线超过 24 小时，提醒已自动过期",
                )
                .await;
            continue;
        }

        let route = action_router
            .resolve_route(
                &reminder.platform,
                Some(&reminder.instance_id),
                &reminder.bot_id,
            )
            .or_else(|| action_router.resolve_route(&reminder.platform, None, &reminder.bot_id));
        let Some(route) = route else {
            if overdue_ms > OFFLINE_GRACE_MS {
                let _ = db
                    .mark_ai_reminder_failed(reminder.id, now_ms, "目标机器人离线，提醒投递失败")
                    .await;
            }
            continue;
        };

        match deliver_single_reminder(action_router, &route, &reminder).await {
            Ok(()) => {
                let _ = db.mark_ai_reminder_fired(reminder.id, now_ms).await;
                delivered += 1;
            }
            Err(error) => {
                tracing::warn!(
                    reminder_id = reminder.id,
                    platform = %reminder.platform,
                    %error,
                    "定时提醒发送失败"
                );
                let _ = db
                    .mark_ai_reminder_failed(reminder.id, now_ms, &error.to_string())
                    .await;
            }
        }
    }
    Ok(delivered)
}

async fn deliver_single_reminder(
    action_router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    reminder: &AiReminderRecord,
) -> Result<()> {
    let platform = Platform::parse(&route.platform);
    let target = build_delivery_target(
        &platform,
        &route.bot_self_id,
        &reminder.scope_type,
        reminder.group_id.as_deref(),
        &reminder.user_id,
    )?;
    let segments = build_reminder_segments(&platform, reminder);
    let bot = route_identity(route).map_err(|error| NuonoError::Validation(error.to_string()))?;
    let request = TransportAction::new(
        bot,
        OutboundAction::SendMessage {
            target,
            segments,
            reply_to: None,
        },
    )
    .with_authority(ActionAuthority::Runtime {
        stage: "ai_reminder".into(),
    });
    action_router.call_typed_routed(route, request).await?;
    Ok(())
}

fn build_reminder_segments(
    platform: &Platform,
    reminder: &AiReminderRecord,
) -> Vec<MessageSegment> {
    if reminder.scope_type == "group" {
        if *platform == Platform::OneBot {
            return vec![
                MessageSegment::At {
                    user_id: reminder.user_id.clone(),
                },
                MessageSegment::Text {
                    text: format!(" ⏰ 定时提醒：{}", reminder.content),
                },
            ];
        }
        let who = reminder.user_name.trim();
        let text = if who.is_empty() {
            format!("⏰ 定时提醒：{}", reminder.content)
        } else {
            format!("⏰ 提醒 {who}：{}", reminder.content)
        };
        return vec![MessageSegment::Text { text }];
    }
    vec![MessageSegment::Text {
        text: format!("⏰ 定时提醒：{}", reminder.content),
    }]
}

fn build_delivery_target(
    platform: &Platform,
    bot_self_id: &str,
    scope_type: &str,
    group_id: Option<&str>,
    user_id: &str,
) -> Result<DeliveryTarget> {
    let (user_scheme, group_scheme, namespace) = match platform {
        Platform::QqOfficial => (
            IdentityScheme::OpenId,
            IdentityScheme::OpenId,
            Some(bot_self_id),
        ),
        Platform::Feishu => (
            IdentityScheme::OpenId,
            IdentityScheme::ChatId,
            Some(bot_self_id),
        ),
        Platform::Telegram => (IdentityScheme::Numeric, IdentityScheme::Numeric, None),
        Platform::Discord => (IdentityScheme::Snowflake, IdentityScheme::Snowflake, None),
        _ => (IdentityScheme::Native, IdentityScheme::Native, None),
    };

    match scope_type {
        "group" => {
            let gid = group_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| NuonoError::Validation("群聊提醒缺少群号".into()))?;
            let group_ref = IdentityRef::new(
                platform.clone(),
                IdentityKind::Group,
                group_scheme,
                gid,
                namespace,
            )
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
            let conversation = ConversationRef::group(group_ref)
                .map_err(|error| NuonoError::Validation(error.to_string()))?;
            DeliveryTarget::conversation(conversation)
                .map_err(|error| NuonoError::Validation(error.to_string()))
        }
        "private" => {
            let actor_ref = IdentityRef::new(
                platform.clone(),
                IdentityKind::User,
                user_scheme,
                user_id,
                namespace,
            )
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
            DeliveryTarget::actor(actor_ref)
                .map_err(|error| NuonoError::Validation(error.to_string()))
        }
        _ => Err(NuonoError::Validation("不支持的提醒会话类型".into())),
    }
}

struct ReminderScope {
    route: RuntimeBotRoute,
    scope_type: String,
    group_id: Option<String>,
    user_id: String,
    user_name: String,
}

fn resolve_reminder_scope(
    action_router: &RuntimeActionRouter,
    ctx: &AgentContext,
) -> Option<ReminderScope> {
    if ctx.account_chat.is_some() || !matches!(ctx.message_type.as_str(), "group" | "private") {
        return None;
    }
    let route = if let Some(native) = &ctx.native {
        action_router.resolve_route(
            native.bot.platform().as_str(),
            Some(native.bot.instance_id.as_str()),
            native.bot.account_id.value().as_str(),
        )
    } else if ctx.bot_id > 0 {
        action_router.resolve_route(&ctx.platform, None, &ctx.bot_id.to_string())
    } else {
        None
    }?;
    if !action_router.supports_capability(&route, Capability::SendMessage) {
        return None;
    }

    let user_id = ctx
        .native
        .as_ref()
        .map(|native| native.actor.value().as_str().to_owned())
        .or_else(|| (ctx.user_id > 0).then(|| ctx.user_id.to_string()))?;
    let group_id = if ctx.message_type == "group" {
        let gid = ctx
            .native
            .as_ref()
            .and_then(|native| match native.conversation.as_ref() {
                Some(ConversationRef::Group { group }) => Some(group.value().as_str().to_owned()),
                _ => None,
            })
            .or_else(|| ctx.group_id.filter(|id| *id > 0).map(|id| id.to_string()))?;
        Some(gid)
    } else {
        None
    };

    let user_name = ctx
        .speaker_name
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();

    Some(ReminderScope {
        route,
        scope_type: ctx.message_type.clone(),
        group_id,
        user_id,
        user_name,
    })
}

fn format_local_ms(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

/// 解析用户/模型传入的相对延时（秒）或本地绝对时间，并限制在未来 30 秒至 30 天范围内。
fn resolve_fire_at_ms(input: &Value, now_ms: i64) -> Result<i64> {
    let delay_secs = match input.get("delay_seconds") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            let Some(secs) = num.as_i64() else {
                return Err(NuonoError::Validation(
                    "delay_seconds 必须是整数秒数".into(),
                ));
            };
            Some(secs)
        }
        Some(_) => return Err(NuonoError::Validation("delay_seconds 必须是整数".into())),
    };

    let fire_at_raw = match input.get("fire_at") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        }
        Some(_) => return Err(NuonoError::Validation("fire_at 必须是时间字符串".into())),
    };

    let fire_at_ms = match (delay_secs, fire_at_raw) {
        (Some(secs), None) => now_ms.saturating_add(secs.saturating_mul(1000)),
        (None, Some(raw)) => parse_fire_at_string(raw)?,
        (Some(_), Some(_)) => {
            return Err(NuonoError::Validation(
                "delay_seconds 与 fire_at 只能二选一填写，请勿同时传入".into(),
            ));
        }
        (None, None) => {
            return Err(NuonoError::Validation(
                "请提供 delay_seconds（相对秒数）或 fire_at（具体时间）之一".into(),
            ));
        }
    };

    let delta_secs = (fire_at_ms - now_ms) / 1000;
    if delta_secs < MIN_DELAY_SECS {
        return Err(NuonoError::Validation(format!(
            "提醒时间必须晚于当前时间至少 {MIN_DELAY_SECS} 秒"
        )));
    }
    if delta_secs > MAX_DELAY_SECS {
        return Err(NuonoError::Validation("提醒时间不能超过未来 30 天".into()));
    }
    Ok(fire_at_ms)
}

fn parse_fire_at_string(raw: &str) -> Result<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            let local_dt = Local
                .from_local_datetime(&naive)
                .earliest()
                .ok_or_else(|| NuonoError::Validation("无法将该本地时间转换为有效时间戳".into()))?;
            return Ok(local_dt.timestamp_millis());
        }
    }
    Err(NuonoError::Validation(
        "无法解析 fire_at，请使用如 `2026-12-24 20:00`、`2026-12-24 20:00:00` 或 RFC3339 格式，或直接改用 delay_seconds".into(),
    ))
}

struct ReminderCreateTool {
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
}

#[async_trait::async_trait]
impl AgentTool for ReminderCreateTool {
    fn name(&self) -> &str {
        CREATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "为当前发言人在当前群聊或私聊创建一个一次性定时提醒，到点后由机器人自动发送提醒消息（群聊会自动 @ 对方）。支持相对秒数（delay_seconds，例如 10 分钟后填 600）或本地绝对时间（fire_at，如 \"2026-12-24 20:00\"），二选一。仅在用户明确要求定时提醒时使用。"
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn input_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["content"],
            "properties": {
                "content": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 200,
                    "description": "到点时要提醒的具体事项内容（简洁明了，最多 200 字）。"
                },
                "delay_seconds": {
                    "type": ["integer", "null"],
                    "minimum": 30,
                    "maximum": 2592000,
                    "description": "可选的相对延时秒数（30 秒至 30 天）。例如 10 分钟后填 600，1 小时后填 3600。与 fire_at 二选一。"
                },
                "fire_at": {
                    "type": ["string", "null"],
                    "description": "可选的绝对触发时间（本地时间如 \"2026-12-24 20:00\" 或 RFC3339）。与 delay_seconds 二选一。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        resolve_reminder_scope(&self.action_router, ctx).is_some()
    }

    fn scheduling(&self, ctx: &AgentContext, _input: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([ToolResource::write(format!(
            "reminder:{}:{}:{}",
            ctx.platform,
            ctx.group_id.unwrap_or(0),
            ctx.user_identity()
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let scope = resolve_reminder_scope(&self.action_router, &ctx.agent)
            .ok_or_else(|| NuonoError::Connection("当前聊天会话不可用，无法创建定时提醒".into()))?;
        let content = input
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| NuonoError::Validation("提醒内容 content 不能为空".into()))?;
        if content.chars().count() > MAX_CONTENT_CHARS {
            return Err(NuonoError::Validation(format!(
                "提醒内容过长，最多 {MAX_CONTENT_CHARS} 个字符"
            )));
        }

        let now_ms = nuono_storage::clock::db_now().timestamp_millis();
        let fire_at_ms = resolve_fire_at_ms(&input, now_ms)?;
        let record = self
            .db
            .create_ai_reminder(NewAiReminder {
                platform: scope.route.platform,
                instance_id: scope.route.instance_id,
                bot_id: scope.route.bot_self_id,
                scope_type: scope.scope_type,
                group_id: scope.group_id,
                user_id: scope.user_id,
                user_name: scope.user_name,
                content: content.to_owned(),
                fire_at_ms,
            })
            .await?;

        Ok(json!({
            "ok": true,
            "reminder_id": record.id,
            "fire_at": format_local_ms(record.fire_at_ms),
            "in_seconds": (record.fire_at_ms - now_ms) / 1000,
            "content": record.content,
        }))
    }
}

struct ReminderListTool {
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
}

#[async_trait::async_trait]
impl AgentTool for ReminderListTool {
    fn name(&self) -> &str {
        LIST_TOOL_NAME
    }

    fn description(&self) -> &str {
        "查看当前发言人在当前群聊或私聊中所有尚未触发的定时提醒列表，返回每条提醒的编号、触发时间与内容。"
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::ReadOnly
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn input_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        resolve_reminder_scope(&self.action_router, ctx).is_some()
    }

    fn scheduling(&self, ctx: &AgentContext, _input: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([ToolResource::read(format!(
            "reminder:{}:{}:{}",
            ctx.platform,
            ctx.group_id.unwrap_or(0),
            ctx.user_identity()
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, _input: Value) -> Result<Value> {
        let scope = resolve_reminder_scope(&self.action_router, &ctx.agent)
            .ok_or_else(|| NuonoError::Connection("当前聊天会话不可用，无法查看定时提醒".into()))?;
        let now_ms = nuono_storage::clock::db_now().timestamp_millis();
        let rows = self
            .db
            .list_pending_ai_reminders(
                &scope.route.platform,
                &scope.scope_type,
                scope.group_id.as_deref(),
                &scope.user_id,
                20,
            )
            .await?;

        let items: Vec<Value> = rows
            .into_iter()
            .map(|row| {
                json!({
                    "reminder_id": row.id,
                    "fire_at": format_local_ms(row.fire_at_ms),
                    "remaining_seconds": ((row.fire_at_ms - now_ms) / 1000).max(0),
                    "content": row.content,
                })
            })
            .collect();

        Ok(json!({
            "count": items.len(),
            "reminders": items,
        }))
    }
}

struct ReminderCancelTool {
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
}

#[async_trait::async_trait]
impl AgentTool for ReminderCancelTool {
    fn name(&self) -> &str {
        CANCEL_TOOL_NAME
    }

    fn description(&self) -> &str {
        "取消当前发言人在当前群聊或私聊中创建的一条尚未触发的定时提醒（需传入 reminder_id，可先调用 reminder.list 查询）。只能取消当前发言人自己的提醒。"
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn input_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["reminder_id"],
            "properties": {
                "reminder_id": {
                    "type": ["integer", "string"],
                    "description": "要取消的待触发提醒编号。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        resolve_reminder_scope(&self.action_router, ctx).is_some()
    }

    fn scheduling(&self, ctx: &AgentContext, _input: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([ToolResource::write(format!(
            "reminder:{}:{}:{}",
            ctx.platform,
            ctx.group_id.unwrap_or(0),
            ctx.user_identity()
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let scope = resolve_reminder_scope(&self.action_router, &ctx.agent)
            .ok_or_else(|| NuonoError::Connection("当前聊天会话不可用，无法取消定时提醒".into()))?;
        let reminder_id = match input.get("reminder_id") {
            Some(Value::Number(num)) => num
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| NuonoError::Validation("reminder_id 必须是正整数".into()))?,
            Some(Value::String(raw)) => raw
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| NuonoError::Validation("reminder_id 必须是正整数".into()))?,
            _ => return Err(NuonoError::Validation("缺少有效的 reminder_id".into())),
        };

        let cancelled = self
            .db
            .cancel_ai_reminder(
                reminder_id,
                &scope.route.platform,
                &scope.scope_type,
                scope.group_id.as_deref(),
                &scope.user_id,
            )
            .await?;
        if !cancelled {
            return Err(NuonoError::NotFound(
                "未找到可取消的待触发提醒（可能已触发、已取消或不属于你）".into(),
            ));
        }

        Ok(json!({
            "ok": true,
            "reminder_id": reminder_id,
            "cancelled": true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::RuntimeActionSink;
    use nuono_agent::{AutonomyLevel, tool::ToolExecutionStatus};
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<Value>>);

    #[async_trait::async_trait]
    impl RuntimeActionSink for RecordingSink {
        async fn send_action(&self, action: Value) -> Result<()> {
            self.0.lock().unwrap().push(action);
            Ok(())
        }

        async fn call_action(&self, action: Value) -> Result<Value> {
            self.0.lock().unwrap().push(action);
            Ok(json!({"status": "ok"}))
        }
    }

    fn onebot_group_ctx(bot_id: i64, group_id: i64, user_id: i64) -> AgentContext {
        AgentContext::from_runtime_event(
            bot_id,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": group_id,
                "user_id": user_id,
                "message_id": 1001,
                "sender": {"nickname": "漂泊者"},
                "raw_message": "提醒我",
                "message": "提醒我",
            }),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn reminder_tools_create_list_cancel_and_dispatch_due_group_message() {
        let db = nuono_storage::test_support::test_db(2).await;
        let router = Arc::new(RuntimeActionRouter::new());
        let sink = Arc::new(RecordingSink::default());
        router.register(
            RuntimeBotRoute::new("onebot", "10000", "10000"),
            sink.clone(),
        );

        let registry = ToolRegistry::new();
        register(&registry, db.clone(), router.clone());

        let ctx_a = onebot_group_ctx(10000, 30001, 20001);
        let ctx_b = onebot_group_ctx(10000, 30001, 20002);

        // 工具按统一风险等级发放：Web 个人助手在 LowRiskTools 下也能看到全部 3 个提醒工具，实际执行时再校验投递能力。
        let assistant_tools = registry.chat_tools_for_context(
            &AgentContext::for_assistant(1, "hi".into()),
            AutonomyLevel::LowRiskTools,
            false,
        );
        for name in [CREATE_TOOL_NAME, LIST_TOOL_NAME, CANCEL_TOOL_NAME] {
            assert!(
                assistant_tools.iter().any(|tool| tool.name == name),
                "Web 个人助手应看到提醒工具 {name}"
            );
        }
        let exposed: Vec<String> = registry
            .chat_tools_for_context(&ctx_a, AutonomyLevel::LowRiskTools, false)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(exposed.contains(&CREATE_TOOL_NAME.to_owned()));
        assert!(exposed.contains(&LIST_TOOL_NAME.to_owned()));
        assert!(exposed.contains(&CANCEL_TOOL_NAME.to_owned()));

        // 1. 校验过短延时被 Schema 拒绝，过去绝对时间在业务校验层失败。
        let too_soon = registry
            .execute(
                CREATE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a.clone()),
                json!({"content": "太快了", "delay_seconds": 5}),
            )
            .await;
        assert_eq!(too_soon.status, ToolExecutionStatus::Rejected);

        let past_fire_at = registry
            .execute(
                CREATE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a.clone()),
                json!({"content": "过去时间", "fire_at": "2020-01-01 00:00:00"}),
            )
            .await;
        assert_eq!(past_fire_at.status, ToolExecutionStatus::Failed);

        // 2. 创建两条提醒。
        let created_1 = registry
            .execute(
                CREATE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a.clone()),
                json!({"content": "领每日体力", "delay_seconds": 60}),
            )
            .await;
        assert_eq!(created_1.status, ToolExecutionStatus::Succeeded);
        let id_1 = created_1.output["reminder_id"].as_i64().unwrap();

        let created_2 = registry
            .execute(
                CREATE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a.clone()),
                json!({"content": "开会", "delay_seconds": 120}),
            )
            .await;
        assert_eq!(created_2.status, ToolExecutionStatus::Succeeded);
        let id_2 = created_2.output["reminder_id"].as_i64().unwrap();

        // 3. 列表查询只返回本人的提醒，另一群友不能取消。
        let listed = registry
            .execute(
                LIST_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a.clone()),
                json!({}),
            )
            .await;
        assert_eq!(listed.status, ToolExecutionStatus::Succeeded);
        assert_eq!(listed.output["count"], 2);

        let stolen_cancel = registry
            .execute(
                CANCEL_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_b),
                json!({"reminder_id": id_2}),
            )
            .await;
        assert_eq!(stolen_cancel.status, ToolExecutionStatus::Failed);

        // 4. 本人取消第二条，保留第一条。
        let own_cancel = registry
            .execute(
                CANCEL_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(ctx_a),
                json!({"reminder_id": id_2}),
            )
            .await;
        assert_eq!(own_cancel.status, ToolExecutionStatus::Succeeded);

        // 5. 推进时间触发到期投递：只发送未取消的第一条，且 OneBot 群聊带 @ 提醒。
        let future_ms = nuono_storage::clock::db_now().timestamp_millis() + 90_000;
        let delivered = dispatch_due_reminders(&db, &router, future_ms)
            .await
            .unwrap();
        assert_eq!(delivered, 1);

        // 重复扫描不会二次发送。
        let second_pass = dispatch_due_reminders(&db, &router, future_ms + 5_000)
            .await
            .unwrap();
        assert_eq!(second_pass, 0);

        let calls = sink.0.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["action"], "send_msg");
        assert_eq!(calls[0]["params"]["group_id"], 30001);
        let msg_segments = calls[0]["params"]["message"].as_array().unwrap();
        assert_eq!(msg_segments[0]["type"], "at");
        assert_eq!(msg_segments[0]["data"]["qq"], "20001");
        assert!(
            msg_segments[1]["data"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("领每日体力")
        );

        // 确认 id_1 状态已流转，不再出现在 pending 列表。
        assert!(
            db.list_pending_ai_reminders("onebot", "group", Some("30001"), "20001", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(id_1 > 0);
        db.shutdown().await.unwrap();
    }
}
