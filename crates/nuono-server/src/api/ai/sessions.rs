//! 按会话（单个群聊或单个私聊用户）聚合 AI 完整上下文记录与全链路耗时剖析接口。

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use nuono_app::groups::GroupStore;
use serde::{Deserialize, Serialize};

use super::private_scope;
use super::runs::{AgentRunTraceStepResponse, run_operator};
use crate::AppState;
use crate::api::ApiResponse;
use crate::api::input::{ApiPath as Path, ApiQuery as Query};

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AiSessionListQuery {
    /// 会话范围过滤：`all` / `group` / `private`。
    pub scope: Option<String>,
    /// 返回最近活跃会话数量上限（1..=100，默认 50）。
    pub limit: Option<u64>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AiSessionDetailQuery {
    /// 返回的近期上下文消息上限（1..=200，默认 120）。
    pub limit: Option<u64>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiSessionSummaryResponse)]
pub struct AiSessionSummaryResponse {
    pub session_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_avatar_url: Option<String>,
    /// `group` 或 `private`。
    pub scope: String,
    pub platform: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub bot_id: i64,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub group_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona_name: Option<String>,
    pub run_count: u64,
    pub last_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    pub last_elapsed_ms: u64,
    pub last_prep_ms: u64,
    pub last_llm_ms: u64,
    pub last_tool_ms: u64,
    pub last_tokens: u64,
    pub last_user_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reply_preview: Option<String>,
    pub updated_at: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiSessionRollingSummaryResponse)]
pub struct AiSessionRollingSummaryResponse {
    pub summary: String,
    pub compacted_through_message_id: i64,
    pub updated_at: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiSessionMessageResponse)]
pub struct AiSessionMessageResponse {
    pub id: i64,
    /// `user` 或 `assistant`。
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    pub content: String,
    pub timestamp: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiSessionRunResponse)]
pub struct AiSessionRunResponse {
    pub id: String,
    pub status: String,
    pub title: String,
    pub task: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub prep_ms: u64,
    pub llm_ms: u64,
    pub tool_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona_name: Option<String>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub approval_id: Option<i64>,
    pub child_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_message_id: Option<String>,
    pub updated_at: String,
    pub trace: Vec<AgentRunTraceStepResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiSessionDetailResponse)]
pub struct AiSessionDetailResponse {
    pub session_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_avatar_url: Option<String>,
    pub scope: String,
    pub platform: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub bot_id: i64,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub group_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<AiSessionRollingSummaryResponse>,
    pub messages: Vec<AiSessionMessageResponse>,
    pub runs: Vec<AiSessionRunResponse>,
}

fn is_group_message_type(message_type: &str) -> bool {
    matches!(message_type, "group" | "channel")
}

fn is_qq_platform(platform: &str) -> bool {
    matches!(
        nuono_app::agent::output::normalize_platform_key(platform).as_str(),
        "onebot" | "milky"
    )
}

fn qq_group_avatar_url(platform: &str, group_id: i64) -> Option<String> {
    if !is_qq_platform(platform) || group_id <= 0 {
        return None;
    }
    Some(format!("https://p.qlogo.cn/gh/{group_id}/{group_id}/100"))
}

fn qq_user_avatar_url(platform: &str, uid: &str) -> Option<String> {
    if !is_qq_platform(platform) {
        return None;
    }
    let clean = uid.trim();
    let number = clean
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == clean)?;
    Some(format!("https://q1.qlogo.cn/g?b=qq&nk={number}&s=100"))
}

fn resolve_ai_avatar_url(
    platform: &str,
    bot_id: i64,
    persona_name: Option<&str>,
    persona_avatars: &HashMap<String, String>,
) -> Option<String> {
    if let Some(name) = persona_name
        && let Some(url) = persona_avatars.get(name)
    {
        return Some(url.clone());
    }
    (bot_id > 0)
        .then(|| qq_user_avatar_url(platform, &bot_id.to_string()))
        .flatten()
}

fn resolve_session_identity(
    is_group: bool,
    platform: &str,
    group_id: Option<i64>,
    user_id: i64,
    group_names: &HashMap<(String, String), String>,
    user_nicknames: &HashMap<String, String>,
) -> (String, Option<String>, Option<String>) {
    let norm_platform = nuono_app::agent::output::normalize_platform_key(platform);
    if is_group {
        if let Some(gid) = group_id {
            let gid_str = gid.to_string();
            let title = group_names
                .get(&(norm_platform, gid_str.clone()))
                .cloned()
                .unwrap_or_else(|| format!("群聊 {gid}"));
            let avatar = qq_group_avatar_url(platform, gid);
            return (title, Some(gid_str), avatar);
        }
        return ("群聊会话".to_owned(), None, None);
    }
    if user_id > 0 {
        let uid_str = user_id.to_string();
        let title = user_nicknames
            .get(&uid_str)
            .cloned()
            .unwrap_or_else(|| format!("私聊用户 {user_id}"));
        let avatar = qq_user_avatar_url(platform, &uid_str);
        return (title, Some(uid_str), avatar);
    }
    ("私聊会话".to_owned(), None, None)
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or_default().trim();
    let mut chars = first.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

/// 从历史 assistant 消息开头的 `[AI 回复信息: {...}]` 中提取所回复的原消息编号（如有）。
fn extract_assistant_reply_to(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start();
    let rest = trimmed.strip_prefix("[AI 回复信息:")?;
    let end = rest.find(']')?;
    let json_part = rest[..end].trim();
    let value: serde_json::Value = serde_json::from_str(json_part).ok()?;
    value
        .get("in_reply_to_message_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn decode_session_message(
    row: nuono_runtime::conversation_store::ConversationMessageRow,
) -> AiSessionMessageResponse {
    use nuono_agent::input::{HistoryMessage, USER_CONTEXT_ROLE};
    let timestamp = row.timestamp.map(|ts| ts.to_rfc3339()).unwrap_or_default();
    if row.role == USER_CONTEXT_ROLE {
        if let Some(decoded) = HistoryMessage::decode(&row.role, &row.content) {
            return AiSessionMessageResponse {
                id: row.id,
                role: "user".into(),
                speaker_id: Some(decoded.speaker.value().as_str().to_owned()),
                speaker_name: decoded.speaker_name,
                speaker_avatar_url: None,
                message_id: decoded.message_id,
                reply_to_message_id: decoded.reply_to_message_id,
                content: decoded.content,
                timestamp,
            };
        }
        return AiSessionMessageResponse {
            id: row.id,
            role: "user".into(),
            speaker_id: None,
            speaker_name: None,
            speaker_avatar_url: None,
            message_id: None,
            reply_to_message_id: None,
            content: nuono_app::agent::input::strip_leaked_history_metadata(&row.content),
            timestamp,
        };
    }
    let reply_to_message_id = extract_assistant_reply_to(&row.content);
    let clean = nuono_app::agent::input::strip_leaked_history_metadata(&row.content);
    AiSessionMessageResponse {
        id: row.id,
        role: if row.role == "assistant" {
            "assistant".into()
        } else {
            "user".into()
        },
        speaker_id: None,
        speaker_name: None,
        speaker_avatar_url: None,
        message_id: None,
        reply_to_message_id,
        content: clean,
        timestamp,
    }
}

/// 按 `(规整平台名, 原生群号)` 建立群名映射（注意：`GroupRecord.group_id` 为内部自增 ID，必须用 `native_group_id` 匹配）。
async fn load_group_names(state: &AppState) -> HashMap<(String, String), String> {
    GroupStore::list_groups(&state.db, None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|g| {
            let native_id = g.native_group_id.trim().to_owned();
            let name = g.group_name.filter(|s| !s.trim().is_empty())?;
            if native_id.is_empty() {
                return None;
            }
            let platform = nuono_app::agent::output::normalize_platform_key(&g.platform);
            Some(((platform, native_id), name))
        })
        .collect()
}

/// 加载公共角色卡名称到头像 URL 的映射，供会话窗口展示 AI 角色头像。
async fn load_persona_avatars(state: &AppState) -> HashMap<String, String> {
    state
        .db
        .list_ai_personas()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            let filename = p.avatar_filename?;
            let url = format!("/api/ai/personas/{}/assets/avatar?v={filename}", p.id);
            Some((p.name, url))
        })
        .collect()
}

#[utoipa::path(
    get,
    path = "/sessions",
    operation_id = "ai_list_sessions",
    tag = "ai",
    params(AiSessionListQuery),
    responses((status = 200, body = ApiResponse<Vec<AiSessionSummaryResponse>>))
)]
pub(super) async fn list_ai_sessions(
    State(state): State<AppState>,
    caller: Option<axum::extract::Extension<nuono_runtime::auth::CallerIdentity>>,
    Query(query): Query<AiSessionListQuery>,
) -> crate::api::ApiReply<Vec<AiSessionSummaryResponse>> {
    if let Err(error) = run_operator(&state, caller).await {
        return ApiResponse::forbidden(error);
    }
    let scope_filter = query.scope.as_deref().unwrap_or("all");
    if !matches!(scope_filter, "all" | "group" | "private") {
        return ApiResponse::bad_request("无效的会话范围筛选参数");
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 100) as usize;

    let (runs_res, group_names, persona_avatars) = tokio::join!(
        state
            .manager
            .event_kernel
            .agent_runtime
            .list_session_runs(200),
        load_group_names(&state),
        load_persona_avatars(&state),
    );
    let runs = match runs_res {
        Ok(runs) => runs,
        Err(error) => return ApiResponse::from_err(&error),
    };

    // 预收集私聊会话所属平台与用户 ID，批量补全真实昵称。
    let mut private_by_platform: HashMap<String, Vec<String>> = HashMap::new();
    for run in &runs {
        if run.platform != nuono_app::agent::ACCOUNT_CHAT_PLATFORM
            && !private_scope(&run.history_session_id)
            && !is_group_message_type(&run.message_type)
            && run.user_id > 0
        {
            private_by_platform
                .entry(run.platform.clone())
                .or_default()
                .push(run.user_id.to_string());
        }
    }
    let mut user_nicknames: HashMap<String, String> = HashMap::new();
    for (platform, ids) in private_by_platform {
        if let Ok(resolved) = state
            .db
            .resolve_sender_nicknames(&platform, None, &ids)
            .await
        {
            user_nicknames.extend(resolved);
        }
    }

    let mut by_session: HashMap<String, AiSessionSummaryResponse> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for run in runs {
        if run.platform == nuono_app::agent::ACCOUNT_CHAT_PLATFORM
            || private_scope(&run.history_session_id)
        {
            continue;
        }
        let is_group = is_group_message_type(&run.message_type);
        let scope = if is_group { "group" } else { "private" };
        if scope_filter != "all" && scope_filter != scope {
            continue;
        }
        if let Some(existing) = by_session.get_mut(&run.history_session_id) {
            existing.run_count = existing.run_count.saturating_add(1);
            continue;
        }
        let (title, subtitle_id, avatar_url) = resolve_session_identity(
            is_group,
            &run.platform,
            run.group_id,
            run.user_id,
            &group_names,
            &user_nicknames,
        );
        let ai_avatar_url = resolve_ai_avatar_url(
            &run.platform,
            run.bot_id,
            run.persona_name.as_deref(),
            &persona_avatars,
        );
        let summary = AiSessionSummaryResponse {
            session_id: run.history_session_id.clone(),
            title,
            subtitle_id,
            avatar_url,
            ai_avatar_url,
            scope: scope.to_owned(),
            platform: run.platform,
            bot_id: run.bot_id,
            group_id: run.group_id,
            user_id: (!is_group).then_some(run.user_id),
            persona_name: run.persona_name,
            run_count: 1,
            last_status: run.status,
            last_model: run.model,
            last_elapsed_ms: run.elapsed_ms,
            last_prep_ms: run.prep_ms,
            last_llm_ms: run.llm_ms,
            last_tool_ms: run.tool_ms,
            last_tokens: run.tokens,
            last_user_preview: preview_text(&run.task, 120),
            last_reply_preview: run.reply.as_deref().map(|r| preview_text(r, 140)),
            updated_at: run.updated_at,
        };
        order.push(run.history_session_id.clone());
        by_session.insert(run.history_session_id, summary);
    }

    let items = order
        .into_iter()
        .take(limit)
        .filter_map(|key| by_session.remove(&key))
        .collect();
    ApiResponse::ok(items)
}

#[utoipa::path(
    get,
    path = "/sessions/{session_id}",
    operation_id = "ai_get_session",
    tag = "ai",
    params(("session_id" = String, Path), AiSessionDetailQuery),
    responses((status = 200, body = ApiResponse<AiSessionDetailResponse>))
)]
pub(super) async fn get_ai_session(
    State(state): State<AppState>,
    caller: Option<axum::extract::Extension<nuono_runtime::auth::CallerIdentity>>,
    Path(session_id): Path<String>,
    Query(query): Query<AiSessionDetailQuery>,
) -> crate::api::ApiReply<AiSessionDetailResponse> {
    if let Err(error) = run_operator(&state, caller).await {
        return ApiResponse::forbidden(error);
    }
    if session_id.trim().is_empty() || private_scope(&session_id) {
        return ApiResponse::not_found("会话不存在");
    }
    let msg_limit = query.limit.unwrap_or(120).clamp(1, 200);

    let (messages_res, summary_res, runs_res, group_names, persona_avatars) = tokio::join!(
        state.db.recent_ai_conversations(&session_id, msg_limit),
        state.db.session_summary(&session_id),
        state
            .manager
            .event_kernel
            .agent_runtime
            .list_session_runs(200),
        load_group_names(&state),
        load_persona_avatars(&state),
    );
    let raw_messages = match messages_res {
        Ok(list) => list,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let all_runs = match runs_res {
        Ok(list) => list,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let mut session_runs: Vec<_> = all_runs
        .into_iter()
        .filter(|run| {
            run.history_session_id == session_id
                && run.platform != nuono_app::agent::ACCOUNT_CHAT_PLATFORM
        })
        .collect();
    if session_runs.is_empty() && raw_messages.is_empty() {
        return ApiResponse::not_found("会话不存在");
    }

    let latest = session_runs.first();
    let is_group = latest
        .map(|run| is_group_message_type(&run.message_type))
        .unwrap_or_else(|| session_id.contains(":group:") || session_id.contains(":channel:"));
    let group_id = latest.and_then(|run| run.group_id);
    let user_id = latest.map(|run| run.user_id).unwrap_or(0);
    let platform = latest
        .map(|run| run.platform.clone())
        .unwrap_or_else(|| "onebot".to_owned());
    let bot_id = latest.map(|run| run.bot_id).unwrap_or(0);
    let persona_name = latest.and_then(|run| run.persona_name.clone());
    let ai_avatar_url =
        resolve_ai_avatar_url(&platform, bot_id, persona_name.as_deref(), &persona_avatars);

    let mut messages: Vec<AiSessionMessageResponse> = raw_messages
        .into_iter()
        .map(decode_session_message)
        .collect();

    // 收集本会话内出现的所有发言人 ID，批量查出真实昵称/群名片并补齐头像地址。
    let mut speaker_ids: HashSet<String> = HashSet::new();
    if !is_group && user_id > 0 {
        speaker_ids.insert(user_id.to_string());
    }
    for msg in &mut messages {
        if msg.role == "user" {
            if msg.speaker_id.is_none() && !is_group && user_id > 0 {
                msg.speaker_id = Some(user_id.to_string());
            }
            if let Some(sid) = msg.speaker_id.as_ref() {
                speaker_ids.insert(sid.clone());
            }
        }
    }
    let sender_id_list: Vec<String> = speaker_ids.into_iter().collect();
    let native_gid = group_id.map(|g| g.to_string());
    let user_nicknames = state
        .db
        .resolve_sender_nicknames(&platform, native_gid.as_deref(), &sender_id_list)
        .await
        .unwrap_or_default();

    for msg in &mut messages {
        if msg.role == "assistant" {
            msg.speaker_name = persona_name.clone();
            msg.speaker_avatar_url = ai_avatar_url.clone();
        } else if let Some(sid) = msg.speaker_id.as_deref() {
            if msg.speaker_name.is_none() {
                msg.speaker_name = user_nicknames.get(sid).cloned();
            }
            msg.speaker_avatar_url = qq_user_avatar_url(&platform, sid);
        }
    }

    let (title, subtitle_id, avatar_url) = resolve_session_identity(
        is_group,
        &platform,
        group_id,
        user_id,
        &group_names,
        &user_nicknames,
    );

    // 运行列表按时间升序排列，与上下文聊天时间轴保持一致。
    session_runs.reverse();
    let runs = session_runs
        .into_iter()
        .map(|run| AiSessionRunResponse {
            id: run.id,
            status: run.status,
            title: run.title,
            task: run.task,
            reply: run.reply,
            rounds: run.rounds,
            tool_calls: run.tool_calls,
            tokens: run.tokens,
            elapsed_ms: run.elapsed_ms,
            prep_ms: run.prep_ms,
            llm_ms: run.llm_ms,
            tool_ms: run.tool_ms,
            model: run.model,
            persona_name: run.persona_name,
            approval_id: run.approval_id,
            child_count: run.child_count,
            trigger_message_id: run.trigger_message_id,
            updated_at: run.updated_at,
            trace: run
                .trace
                .into_iter()
                .map(|step| AgentRunTraceStepResponse {
                    round: step.round,
                    kind: step.kind,
                    model: step.model,
                    tool_name: step.tool_name,
                    status: step.status,
                    input: step.input,
                    output: step.output,
                    reasoning: step.reasoning,
                    elapsed_ms: step.elapsed_ms,
                    tokens: step.tokens,
                })
                .collect(),
        })
        .collect();

    let summary = summary_res
        .ok()
        .flatten()
        .filter(|s| !s.summary.trim().is_empty())
        .map(|s| AiSessionRollingSummaryResponse {
            summary: s.summary,
            compacted_through_message_id: s.compacted_through_message_id,
            updated_at: s.updated_at.to_rfc3339(),
        });

    ApiResponse::ok(AiSessionDetailResponse {
        session_id,
        title,
        subtitle_id,
        avatar_url,
        ai_avatar_url,
        scope: if is_group { "group" } else { "private" }.to_owned(),
        platform,
        bot_id,
        group_id,
        user_id: (!is_group).then_some(user_id),
        persona_name,
        summary,
        messages,
        runs,
    })
}
