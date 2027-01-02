//! 聊天上下文只读工具：`chat.search_history`（当前会话历史检索）与 `chat.member_info`（当前群成员信息查询）。
//! 所有工具严格锁定在当前触发会话的作用域内，模型无法通过入参跨群或跨私聊读取其他会话数据。

use crate::{
    core::{RuntimeActionRouter, RuntimeBotRoute},
    db::Database,
    error::{NuonoError, Result},
};
use chrono::{Local, TimeZone};
use nuono_agent::{
    AgentContext, AutonomyLevel,
    tool::{
        AgentTool, AgentToolContext, ToolRegistry, ToolResource, ToolRiskLevel, ToolScheduling,
    },
};
use nuono_app::{action::ActionAuthority, transport::TransportAction};
use nuono_domain::{
    Capability, ConversationRef, IdentityKind, IdentityRef, IdentityScheme, OutboundAction,
    Platform, QueryOperation,
};
use nuono_plugin::core::runtime_transport::route_identity;
use nuono_storage::messages::{ChatHistoryScope, ChatHistorySearchFilter, search_scoped_messages};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const SEARCH_HISTORY_TOOL_NAME: &str = "chat.search_history";
const MEMBER_INFO_TOOL_NAME: &str = "chat.member_info";
const MAX_HIT_CONTENT_CHARS: usize = 400;
const MAX_SEARCH_LIMIT: u64 = 20;
const DEFAULT_SEARCH_LIMIT: u64 = 10;
const MAX_SEARCH_HOURS: i64 = 720;

pub(crate) fn register(
    registry: &ToolRegistry,
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
) {
    let history = ChatSearchHistoryTool { db };
    if registry.get(history.name()).is_none()
        && let Err(error) = registry.register(history)
    {
        tracing::error!(%error, "内置聊天历史检索工具注册失败");
    }

    let member = ChatMemberInfoTool { action_router };
    if registry.get(member.name()).is_none()
        && let Err(error) = registry.register(member)
    {
        tracing::error!(%error, "内置群成员信息查询工具注册失败");
    }
}

fn resolve_scope(ctx: &AgentContext) -> Option<ChatHistoryScope> {
    if ctx.account_chat.is_some() {
        return None;
    }
    let platform = ctx
        .native
        .as_ref()
        .map(|native| native.bot.platform().as_str().to_owned())
        .unwrap_or_else(|| ctx.platform.clone());
    match ctx.message_type.as_str() {
        "group" => {
            let group_id = ctx
                .native
                .as_ref()
                .and_then(|native| match native.conversation.as_ref() {
                    Some(ConversationRef::Group { group }) => {
                        Some(group.value().as_str().to_owned())
                    }
                    _ => None,
                })
                .or_else(|| ctx.group_id.filter(|id| *id > 0).map(|id| id.to_string()))?;
            Some(ChatHistoryScope::Group { platform, group_id })
        }
        "private" => {
            let user_id = ctx
                .native
                .as_ref()
                .map(|native| native.actor.value().as_str().to_owned())
                .or_else(|| (ctx.user_id > 0).then(|| ctx.user_id.to_string()))?;
            Some(ChatHistoryScope::Private { platform, user_id })
        }
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_local_ms(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

fn format_local_secs(ts_secs: i64) -> Option<String> {
    if ts_secs <= 0 {
        return None;
    }
    Local
        .timestamp_opt(ts_secs, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
}

struct ChatSearchHistoryTool {
    db: Database,
}

#[async_trait::async_trait]
impl AgentTool for ChatSearchHistoryTool {
    fn name(&self) -> &str {
        SEARCH_HISTORY_TOOL_NAME
    }

    fn description(&self) -> &str {
        "在当前所在的群聊或私聊的历史消息记录中按关键词、发言人或时间范围检索较早的对话。当群友提到“刚才/昨天/之前谁说过什么”但当前短期上下文里已经看不见时使用。该工具严格锁定在当前会话，无法查看其他群聊或私聊。"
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
            "properties": {
                "keyword": {
                    "type": ["string", "null"],
                    "maxLength": 64,
                    "description": "可选的消息正文关键词（大小写不敏感子串匹配）。"
                },
                "sender": {
                    "type": ["string", "null"],
                    "maxLength": 64,
                    "description": "可选的发言人昵称关键词或用户 ID。"
                },
                "hours": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "maximum": 720,
                    "description": "可选的回溯小时数（1 至 720 小时），例如填 24 表示查最近 24 小时内。"
                },
                "limit": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "maximum": 20,
                    "description": "可选的返回条数上限（1 至 20，默认 10）。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        resolve_scope(ctx).is_some()
    }

    fn scheduling(&self, ctx: &AgentContext, _input: &Value) -> ToolScheduling {
        ToolScheduling::concurrent([ToolResource::read(format!(
            "chat.search_history:{}:{}",
            ctx.platform,
            ctx.group_id.unwrap_or(ctx.user_id)
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let scope = resolve_scope(&ctx.agent)
            .ok_or_else(|| NuonoError::Validation("当前会话不支持历史消息检索".into()))?;

        let keyword = input
            .get("keyword")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.chars().count() > 64 {
                    Err(NuonoError::Validation("keyword 最长 64 个字符".into()))
                } else {
                    Ok(s.to_owned())
                }
            })
            .transpose()?;

        let sender = input
            .get("sender")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.chars().count() > 64 {
                    Err(NuonoError::Validation("sender 最长 64 个字符".into()))
                } else {
                    Ok(s.to_owned())
                }
            })
            .transpose()?;

        let hours = match input.get("hours") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => {
                let Some(value) = n.as_i64().filter(|h| (1..=MAX_SEARCH_HOURS).contains(h)) else {
                    return Err(NuonoError::Validation(format!(
                        "hours 必须为 1 至 {MAX_SEARCH_HOURS} 的整数"
                    )));
                };
                Some(value)
            }
            Some(_) => return Err(NuonoError::Validation("hours 必须是整数".into())),
        };

        if keyword.is_none() && sender.is_none() && hours.is_none() {
            return Err(NuonoError::Validation(
                "请至少提供 keyword、sender 或 hours 中的一项检索条件".into(),
            ));
        }

        let limit = match input.get("limit") {
            None | Some(Value::Null) => DEFAULT_SEARCH_LIMIT,
            Some(Value::Number(n)) => {
                let Some(value) = n.as_u64().filter(|v| (1..=MAX_SEARCH_LIMIT).contains(v)) else {
                    return Err(NuonoError::Validation(format!(
                        "limit 必须为 1 至 {MAX_SEARCH_LIMIT} 的整数"
                    )));
                };
                value
            }
            Some(_) => return Err(NuonoError::Validation("limit 必须是整数".into())),
        };

        let now_ms = nuono_storage::clock::db_now().timestamp_millis();
        let since_ms = hours.map(|h| now_ms.saturating_sub(h.saturating_mul(3_600_000)));
        let scope_label = match &scope {
            ChatHistoryScope::Group { .. } => "group",
            ChatHistoryScope::Private { .. } => "private",
        };

        let hits = search_scoped_messages(
            &self.db,
            &ChatHistorySearchFilter {
                scope,
                keyword,
                sender,
                since_ms,
                until_ms: None,
                limit,
            },
        )
        .await?;

        let messages: Vec<Value> = hits
            .into_iter()
            .map(|hit| {
                json!({
                    "time": format_local_ms(hit.occurred_at_ms),
                    "message_id": hit.message_id,
                    "sender_id": hit.sender_id,
                    "sender_name": hit.sender_nickname,
                    "role": hit.role,
                    "content": truncate_chars(&hit.content, MAX_HIT_CONTENT_CHARS),
                })
            })
            .collect();

        Ok(json!({
            "scope": scope_label,
            "count": messages.len(),
            "messages": messages,
        }))
    }
}

struct ChatMemberInfoTool {
    action_router: Arc<RuntimeActionRouter>,
}

impl ChatMemberInfoTool {
    fn resolve_group_route(&self, ctx: &AgentContext) -> Option<RuntimeBotRoute> {
        if ctx.account_chat.is_some() || ctx.message_type != "group" {
            return None;
        }
        if let Some(native) = &ctx.native {
            return self.action_router.resolve_route(
                native.bot.platform().as_str(),
                Some(native.bot.instance_id.as_str()),
                native.bot.account_id.value().as_str(),
            );
        }
        if ctx.bot_id <= 0 {
            return None;
        }
        self.action_router
            .resolve_route(&ctx.platform, None, &ctx.bot_id.to_string())
    }
}

fn parse_optional_member_id(input: &Value) -> Result<Option<String>> {
    match input.get("user_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > 64
                || trimmed
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(NuonoError::Validation("user_id 格式无效".into()));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(Value::Number(num)) => {
            let Some(value) = num.as_i64().filter(|id| *id > 0) else {
                return Err(NuonoError::Validation("user_id 必须是大于 0 的整数".into()));
            };
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(NuonoError::Validation(
            "user_id 必须是字符串或正整数".into(),
        )),
    }
}

fn role_label(role: &str) -> &'static str {
    match role {
        "owner" => "群主",
        "admin" => "管理员",
        "member" => "群成员",
        _ => "未知",
    }
}

#[async_trait::async_trait]
impl AgentTool for ChatMemberInfoTool {
    fn name(&self) -> &str {
        MEMBER_INFO_TOOL_NAME
    }

    fn description(&self) -> &str {
        "查询当前群聊中某位成员的实时群资料（群名片、昵称、群身份、专属头衔、群等级、入群时间与最近发言时间）。省略 user_id 时默认查询当前发言人；严禁跨群查询。"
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
            "properties": {
                "user_id": {
                    "type": ["string", "integer", "null"],
                    "description": "可选的同群成员用户 ID。省略或传 null 时默认查询当前发言人。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        let Some(route) = self.resolve_group_route(ctx) else {
            return false;
        };
        self.action_router
            .supports_capability(&route, Capability::Query)
    }

    fn scheduling(&self, ctx: &AgentContext, input: &Value) -> ToolScheduling {
        let target = parse_optional_member_id(input)
            .ok()
            .flatten()
            .unwrap_or_else(|| ctx.user_identity());
        ToolScheduling::concurrent([ToolResource::read(format!(
            "chat.member_info:{}:{}:{target}",
            ctx.platform,
            ctx.group_id.unwrap_or(0)
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let route = self
            .resolve_group_route(&ctx.agent)
            .ok_or_else(|| NuonoError::Connection("当前群聊连接不可用，无法查询成员资料".into()))?;
        if !self
            .action_router
            .supports_capability(&route, Capability::Query)
        {
            return Err(NuonoError::NotImplemented(
                "当前聊天平台不支持实时查询群成员信息".into(),
            ));
        }

        let group_id = ctx
            .agent
            .native
            .as_ref()
            .and_then(|native| match native.conversation.as_ref() {
                Some(ConversationRef::Group { group }) => Some(group.value().as_str().to_owned()),
                _ => None,
            })
            .or_else(|| {
                ctx.agent
                    .group_id
                    .filter(|id| *id > 0)
                    .map(|id| id.to_string())
            })
            .ok_or_else(|| NuonoError::Validation("当前群聊上下文缺少有效的群号".into()))?;

        let speaker_id = ctx
            .agent
            .native
            .as_ref()
            .map(|native| native.actor.value().as_str().to_owned())
            .or_else(|| (ctx.agent.user_id > 0).then(|| ctx.agent.user_id.to_string()))
            .ok_or_else(|| NuonoError::Validation("当前会话缺少有效的发言人 ID".into()))?;
        let target_user_id = parse_optional_member_id(&input)?.unwrap_or(speaker_id);

        let platform = Platform::parse(&route.platform);
        let group_ref = IdentityRef::new(
            platform.clone(),
            IdentityKind::Group,
            IdentityScheme::Native,
            &group_id,
            None::<String>,
        )
        .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let conversation = ConversationRef::group(group_ref)
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let actor_ref = IdentityRef::new(
            platform,
            IdentityKind::User,
            IdentityScheme::Native,
            &target_user_id,
            None::<String>,
        )
        .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let bot =
            route_identity(&route).map_err(|error| NuonoError::Validation(error.to_string()))?;

        let request = TransportAction::new(
            bot,
            OutboundAction::Query {
                query: QueryOperation::GroupMember {
                    conversation: Box::new(conversation),
                    actor: actor_ref,
                },
            },
        )
        .with_authority(ActionAuthority::Agent {
            autonomy: AutonomyLevel::LowRiskTools,
            risk: ToolRiskLevel::ReadOnly,
        });

        let receipt = self
            .action_router
            .call_typed_routed(&route, request)
            .await?;
        let data = receipt
            .raw
            .get("data")
            .filter(|v| v.is_object())
            .unwrap_or(&receipt.raw);
        let role_raw = data.get("role").and_then(Value::as_str).unwrap_or("");
        let nickname = data
            .get("nickname")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let card = data
            .get("card")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let title = data
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let level = data
            .get("level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                data.get("level")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
            });
        let join_time = data
            .get("join_time")
            .and_then(Value::as_i64)
            .and_then(format_local_secs);
        let last_sent_time = data
            .get("last_sent_time")
            .and_then(Value::as_i64)
            .and_then(format_local_secs);

        Ok(json!({
            "group_id": group_id,
            "user_id": target_user_id,
            "nickname": nickname,
            "card": card,
            "role": if role_raw.is_empty() { None } else { Some(role_raw) },
            "role_label": role_label(role_raw),
            "title": title,
            "level": level,
            "join_time": join_time,
            "last_sent_time": last_sent_time,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::RuntimeActionSink;
    use nuono_agent::tool::ToolExecutionStatus;
    use nuono_storage::{
        conversation_store::{DIRECTION_INBOUND, ROLE_USER},
        entity::messages,
    };
    use sea_orm::{ActiveModelTrait, Set};
    use std::sync::Mutex;

    struct MemberQuerySink {
        calls: Mutex<Vec<Value>>,
        reply: Value,
    }

    #[async_trait::async_trait]
    impl RuntimeActionSink for MemberQuerySink {
        async fn send_action(&self, action: Value) -> Result<()> {
            self.calls.lock().unwrap().push(action);
            Ok(())
        }

        async fn call_action(&self, action: Value) -> Result<Value> {
            self.calls.lock().unwrap().push(action);
            Ok(self.reply.clone())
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
                "raw_message": "查一下",
                "message": "查一下",
            }),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn search_history_tool_is_strictly_locked_to_current_group_and_lists_on_web() {
        let db = nuono_storage::test_support::test_db(2).await;
        let now_ms = nuono_storage::clock::db_now().timestamp_millis();
        for (group_id, sender_id, nickname, content, ts) in [
            (
                "30001",
                "20001",
                "漂泊者",
                "昨天说好周六去漫展",
                now_ms - 60_000,
            ),
            (
                "30002",
                "20001",
                "漂泊者",
                "隔壁群漫展秘密安排",
                now_ms - 30_000,
            ),
        ] {
            messages::ActiveModel {
                platform: Set("onebot".into()),
                bot_instance_id: Set(Some("10000".into())),
                native_group_id: Set(Some(group_id.into())),
                native_sender_id: Set(Some(sender_id.into())),
                sender_nickname: Set(Some(nickname.into())),
                direction: Set(DIRECTION_INBOUND.into()),
                role: Set(ROLE_USER.into()),
                text_content: Set(content.into()),
                content_blocks_json: Set("[]".into()),
                occurred_at_ms: Set(ts),
                created_at_ms: Set(ts),
                ..Default::default()
            }
            .insert(db.orm())
            .await
            .unwrap();
        }

        let router = Arc::new(RuntimeActionRouter::new());
        let registry = ToolRegistry::new();
        register(&registry, db.clone(), router);

        let group_ctx = onebot_group_ctx(10000, 30001, 20002);
        assert!(
            registry
                .chat_tools_for_context(&group_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == SEARCH_HISTORY_TOOL_NAME)
        );
        let web_ctx = AgentContext::for_assistant(1, "hi".into());
        assert!(
            registry
                .chat_tools_for_context(&web_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == SEARCH_HISTORY_TOOL_NAME)
        );
        let denied = registry
            .execute(
                SEARCH_HISTORY_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(web_ctx),
                json!({"keyword": "漫展"}),
            )
            .await;
        assert_eq!(denied.status, ToolExecutionStatus::Failed);

        let exec = registry
            .execute(
                SEARCH_HISTORY_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx),
                json!({"keyword": "漫展"}),
            )
            .await;
        assert_eq!(exec.status, ToolExecutionStatus::Succeeded);
        assert_eq!(exec.output["count"], 1);
        assert_eq!(exec.output["messages"][0]["content"], "昨天说好周六去漫展");

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn member_info_tool_queries_current_group_and_respects_query_capability() {
        let db = nuono_storage::test_support::test_db(2).await;
        let router = Arc::new(RuntimeActionRouter::new());
        let sink = Arc::new(MemberQuerySink {
            calls: Mutex::new(Vec::new()),
            reply: json!({
                "data": {
                    "group_id": 30001,
                    "user_id": 20001,
                    "nickname": "漂泊者",
                    "card": "鸣潮肝帝",
                    "role": "admin",
                    "title": "声骸大师",
                    "level": "48",
                    "join_time": 1700000000,
                    "last_sent_time": 1760000000
                }
            }),
        });
        router.register(
            RuntimeBotRoute::new("onebot", "10000", "10000"),
            sink.clone(),
        );
        router.register(
            RuntimeBotRoute::new("telegram", "tg-1", "9999"),
            sink.clone(),
        );

        let registry = ToolRegistry::new();
        register(&registry, db.clone(), router);

        let group_ctx = onebot_group_ctx(10000, 30001, 20001);
        assert!(
            registry
                .chat_tools_for_context(&group_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == MEMBER_INFO_TOOL_NAME)
        );

        // 工具按统一风险等级发放：Telegram 上下文也能看到群成员信息工具，但实际查询会在执行时按平台能力拒绝。
        let mut tg_ctx = group_ctx.clone();
        tg_ctx.platform = "telegram".into();
        tg_ctx.bot_id = 9999;
        assert!(
            registry
                .chat_tools_for_context(&tg_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == MEMBER_INFO_TOOL_NAME)
        );
        let denied = registry
            .execute(
                MEMBER_INFO_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(tg_ctx),
                json!({}),
            )
            .await;
        assert_eq!(denied.status, ToolExecutionStatus::Failed);

        let exec = registry
            .execute(
                MEMBER_INFO_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx),
                json!({}),
            )
            .await;
        assert_eq!(exec.status, ToolExecutionStatus::Succeeded);
        assert_eq!(exec.output["card"], "鸣潮肝帝");
        assert_eq!(exec.output["role_label"], "管理员");
        assert_eq!(exec.output["title"], "声骸大师");
        assert_eq!(exec.output["level"], "48");

        let calls = sink.calls.lock().unwrap().clone();
        assert_eq!(
            calls[0],
            json!({
                "action": "get_group_member_info",
                "params": {"message_type": "group", "group_id": 30001, "user_id": 20001}
            })
        );

        db.shutdown().await.unwrap();
    }
}
