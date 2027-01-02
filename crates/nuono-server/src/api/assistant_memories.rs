//! 按登录账号隔离的个人助手私有长期记忆接口。
//!
//! - 所有读写均以会话身份 `ApiCaller` 为唯一归属依据，绝不接受跨账号参数，其他管理员同样不可见；
//! - 普通注册用户须在站长开启 `allow_user_memory_management` 且拥有个人助手使用权限后才可访问；
//! - 管理员与站点所有者始终可管理自己本人角色卡下的私有记忆，且任何调用方均不可更改记忆作用域。

use axum::{
    extract::{FromRequestParts, State},
    http::{header::CACHE_CONTROL, request::Parts},
    response::IntoResponse,
};
use nuono_app::agent::{
    assistant_chat_key, companion_scope_key, extract_companion_card_id,
    store::{AgentMemoryRecord, AgentMemoryUpdateRecord, MemoryEntry, MemoryTier},
};
use nuono_runtime::{audit, auth::Capability, entity::agent_memories};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::{
    AppState,
    api::{
        ApiReply, ApiResponse,
        input::{ApiCaller, ApiJson, ApiPath, ApiQuery},
    },
};

const MAX_MEMORY_KEY_CHARS: usize = 128;
const MAX_MEMORY_CONTENT_CHARS: usize = 16_384;

/// 已通过权限校验的个人记忆管理主体（仅代表当前登录账号本人）。
struct AssistantMemoryManager {
    account_id: i64,
    username: String,
}

impl FromRequestParts<AppState> for AssistantMemoryManager {
    type Rejection = ApiReply<serde_json::Value>;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let ApiCaller(caller) = ApiCaller::from_request_parts(parts, state).await?;
        let is_admin = caller.has(Capability::ManageRuntime);
        if !is_admin {
            let cfg = state.config.snapshot().await;
            if !cfg.ai.assistant.allow_user_memory_management {
                return Err(ApiResponse::forbidden("管理员未开启普通用户个人记忆管理"));
            }
            if cfg.ai.is_account_blocked(caller.user_id) {
                return Err(ApiResponse::forbidden("当前账号暂无个人助手使用权限"));
            }
            let account = state
                .db
                .assistant_account(caller.user_id, &cfg.ai.assistant)
                .await
                .map_err(|error| ApiResponse::from_err(&error))?;
            if !account.available {
                return Err(ApiResponse::forbidden("当前账号暂无个人助手使用权限"));
            }
        }
        Ok(Self {
            account_id: caller.user_id,
            username: caller.username,
        })
    }
}

#[derive(Debug, Deserialize)]
struct ListAssistantMemoryQuery {
    card_id: Option<String>,
    enabled: Option<bool>,
    limit: Option<u64>,
}

#[derive(Debug, Serialize)]
struct AssistantMemoryResponse {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    id: i64,
    card_id: String,
    memory_key: String,
    content: String,
    tier: String,
    tags: Vec<String>,
    pinned: bool,
    strength: f64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    recall_count: i64,
    enabled: bool,
    expires_at: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAssistantMemoryPayload {
    card_id: Option<String>,
    memory_key: String,
    content: String,
    tier: Option<String>,
    tags: Option<Vec<String>>,
    enabled: Option<bool>,
    expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAssistantMemoryPayload {
    memory_key: Option<String>,
    content: Option<String>,
    tier: Option<String>,
    tags: Option<Vec<String>>,
    enabled: Option<bool>,
    expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinAssistantMemoryPayload {
    pinned: bool,
}

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/assistant/memories",
            axum::routing::get(list_memories).post(create_memory),
        )
        .route(
            "/assistant/memories/{id}",
            axum::routing::get(get_memory)
                .put(update_memory)
                .delete(delete_memory),
        )
        .route(
            "/assistant/memories/{id}/pin",
            axum::routing::patch(pin_memory),
        )
}

async fn resolve_card_scope(
    state: &AppState,
    account_id: i64,
    requested_card_id: Option<&str>,
) -> nuono_runtime::error::Result<(String, String)> {
    let card = match requested_card_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(card_id) => state.db.companion_card(account_id, card_id).await?,
        None => state.db.ensure_default_companion_card(account_id).await?,
    };
    let scope_key = companion_scope_key(account_id, &card.id);
    Ok((card.id, scope_key))
}

fn owned_card_id(account_id: i64, row: &agent_memories::Model) -> Option<String> {
    if row.scope_type != "user" {
        return None;
    }
    let prefix = format!("{}:card:", assistant_chat_key(account_id));
    if !row.scope_key.starts_with(&prefix) {
        return None;
    }
    extract_companion_card_id(&row.scope_key).map(ToOwned::to_owned)
}

async fn owned_memory(
    state: &AppState,
    account_id: i64,
    id: i64,
) -> nuono_runtime::error::Result<Option<(agent_memories::Model, String)>> {
    let Some(row) = state.db.get_agent_memory(id).await? else {
        return Ok(None);
    };
    let Some(card_id) = owned_card_id(account_id, &row) else {
        return Ok(None);
    };
    Ok(Some((row, card_id)))
}

async fn list_memories(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiQuery(query): ApiQuery<ListAssistantMemoryQuery>,
) -> impl IntoResponse {
    let reply = list_memories_inner(&state, manager.account_id, query).await;
    ([(CACHE_CONTROL, "no-store")], reply)
}

async fn list_memories_inner(
    state: &AppState,
    account_id: i64,
    query: ListAssistantMemoryQuery,
) -> ApiReply<Vec<AssistantMemoryResponse>> {
    let (card_id, scope_key) =
        match resolve_card_scope(state, account_id, query.card_id.as_deref()).await {
            Ok(resolved) => resolved,
            Err(error) => return ApiResponse::from_err(&error),
        };
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let rows = match state
        .db
        .list_agent_memories(Some("user"), Some(&scope_key), query.enabled, false, limit)
        .await
    {
        Ok(rows) => rows,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let cfg = state.config.snapshot().await;
    let profiles = match state
        .db
        .memory_profiles(&rows.iter().map(|row| row.id).collect::<Vec<_>>())
        .await
    {
        Ok(profiles) => profiles
            .into_iter()
            .map(|profile| (profile.memory_id, profile))
            .collect::<HashMap<_, _>>(),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let now = chrono::Utc::now();
    ApiResponse::ok(
        rows.into_iter()
            .map(|row| {
                let memory: MemoryEntry = row.clone().into();
                let profile = profiles
                    .get(&row.id)
                    .cloned()
                    .unwrap_or_else(|| nuono_agent::memory::MemoryProfile::for_memory(&memory));
                build_response(
                    row,
                    card_id.clone(),
                    &profile,
                    &cfg.ai.agent_memory_policy,
                    now,
                )
            })
            .collect(),
    )
}

async fn get_memory(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiPath(id): ApiPath<i64>,
) -> impl IntoResponse {
    let reply = match owned_memory(&state, manager.account_id, id).await {
        Ok(Some((row, card_id))) => match response_current(&state, row, card_id).await {
            Ok(response) => ApiResponse::ok(response),
            Err(error) => ApiResponse::from_err(&error),
        },
        Ok(None) => ApiResponse::not_found("记忆不存在"),
        Err(error) => ApiResponse::from_err(&error),
    };
    ([(CACHE_CONTROL, "no-store")], reply)
}

async fn create_memory(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiJson(body): ApiJson<CreateAssistantMemoryPayload>,
) -> ApiReply<AssistantMemoryResponse> {
    let (card_id, scope_key) =
        match resolve_card_scope(&state, manager.account_id, body.card_id.as_deref()).await {
            Ok(resolved) => resolved,
            Err(error) => return ApiResponse::from_err(&error),
        };
    let memory_key = body.memory_key.trim().to_string();
    let content = body.content.trim().to_string();
    if memory_key.is_empty() || content.is_empty() {
        return ApiResponse::bad_request("memory_key 和 content 不能为空");
    }
    if memory_key.chars().count() > MAX_MEMORY_KEY_CHARS {
        return ApiResponse::bad_request(format!("memory_key 最多 {MAX_MEMORY_KEY_CHARS} 个字符"));
    }
    if content.chars().count() > MAX_MEMORY_CONTENT_CHARS {
        return ApiResponse::bad_request(format!("content 最多 {MAX_MEMORY_CONTENT_CHARS} 个字符"));
    }
    let tier = match parse_tier(body.tier.as_deref()) {
        Ok(Some(tier)) => tier,
        Ok(None) => MemoryTier::Hot,
        Err(error) => return ApiResponse::bad_request(error),
    };
    let expires_at = match parse_optional_expiry(body.expires_at.as_deref()) {
        Ok(value) => value,
        Err(error) => return ApiResponse::bad_request(error),
    };

    match state
        .db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "user".to_owned(),
            scope_key,
            memory_key,
            content,
            tier,
            tags_json: body.tags.map(normalized_tags_json),
            enabled: body.enabled.unwrap_or(true),
            expires_at,
            actor: Some(manager.username.clone()),
        })
        .await
    {
        Ok((row, created)) => {
            let (event_type, action) = if created {
                ("agent.memory_created", "assistant_created")
            } else {
                ("agent.memory_updated", "assistant_upsert_updated")
            };
            record_private_memory_audit(&state, event_type, &row, &manager.username, action).await;
            match response_current(&state, row, card_id).await {
                Ok(response) => ApiResponse::ok(response),
                Err(error) => ApiResponse::from_err(&error),
            }
        }
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn update_memory(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiPath(id): ApiPath<i64>,
    ApiJson(body): ApiJson<UpdateAssistantMemoryPayload>,
) -> ApiReply<AssistantMemoryResponse> {
    let (_, card_id) = match owned_memory(&state, manager.account_id, id).await {
        Ok(Some(found)) => found,
        Ok(None) => return ApiResponse::not_found("记忆不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let memory_key = match body.memory_key {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                return ApiResponse::bad_request("memory_key 不能为空");
            }
            if trimmed.chars().count() > MAX_MEMORY_KEY_CHARS {
                return ApiResponse::bad_request(format!(
                    "memory_key 最多 {MAX_MEMORY_KEY_CHARS} 个字符"
                ));
            }
            Some(trimmed)
        }
        None => None,
    };
    let content = match body.content {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                return ApiResponse::bad_request("content 不能为空");
            }
            if trimmed.chars().count() > MAX_MEMORY_CONTENT_CHARS {
                return ApiResponse::bad_request(format!(
                    "content 最多 {MAX_MEMORY_CONTENT_CHARS} 个字符"
                ));
            }
            Some(trimmed)
        }
        None => None,
    };
    let tier = match parse_tier(body.tier.as_deref()) {
        Ok(tier) => tier,
        Err(error) => return ApiResponse::bad_request(error),
    };
    let expires_at = match body.expires_at {
        Some(raw) => match parse_optional_expiry(Some(&raw)) {
            Ok(value) => Some(value),
            Err(error) => return ApiResponse::bad_request(error),
        },
        None => None,
    };
    let tags_json = body.tags.map(normalized_tags_json);
    if memory_key.is_none()
        && content.is_none()
        && tier.is_none()
        && tags_json.is_none()
        && body.enabled.is_none()
        && expires_at.is_none()
    {
        return ApiResponse::bad_request("请至少提供一个需要修改的字段");
    }

    match state
        .db
        .update_agent_memory(
            id,
            AgentMemoryUpdateRecord {
                scope_type: None,
                scope_key: None,
                memory_key,
                content,
                tier,
                tags_json,
                enabled: body.enabled,
                expires_at,
                actor: Some(manager.username.clone()),
            },
        )
        .await
    {
        Ok(Some(row)) => {
            record_private_memory_audit(
                &state,
                "agent.memory_updated",
                &row,
                &manager.username,
                "assistant_updated",
            )
            .await;
            match response_current(&state, row, card_id).await {
                Ok(response) => ApiResponse::ok(response),
                Err(error) => ApiResponse::from_err(&error),
            }
        }
        Ok(None) => ApiResponse::not_found("记忆不存在"),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn pin_memory(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiPath(id): ApiPath<i64>,
    ApiJson(body): ApiJson<PinAssistantMemoryPayload>,
) -> ApiReply<AssistantMemoryResponse> {
    let (row, card_id) = match owned_memory(&state, manager.account_id, id).await {
        Ok(Some(found)) => found,
        Ok(None) => return ApiResponse::not_found("记忆不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    match state.db.pin_memory(id, body.pinned).await {
        Ok(Some(profile)) => {
            let cfg = state.config.snapshot().await;
            ApiResponse::ok(build_response(
                row,
                card_id,
                &profile,
                &cfg.ai.agent_memory_policy,
                chrono::Utc::now(),
            ))
        }
        Ok(None) => ApiResponse::not_found("记忆不存在"),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn delete_memory(
    State(state): State<AppState>,
    manager: AssistantMemoryManager,
    ApiPath(id): ApiPath<i64>,
) -> ApiReply<()> {
    let (before, _) = match owned_memory(&state, manager.account_id, id).await {
        Ok(Some(found)) => found,
        Ok(None) => return ApiResponse::not_found("记忆不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    match state.db.delete_agent_memory(id).await {
        Ok(true) => {
            state
                .manager
                .event_kernel
                .agent_runtime
                .delete_external_vector_memories(&[id])
                .await;
            record_private_memory_audit(
                &state,
                "agent.memory_deleted",
                &before,
                &manager.username,
                "assistant_deleted",
            )
            .await;
            ApiResponse::ok(())
        }
        Ok(false) => ApiResponse::not_found("记忆不存在"),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn response_current(
    state: &AppState,
    row: agent_memories::Model,
    card_id: String,
) -> nuono_runtime::error::Result<AssistantMemoryResponse> {
    let memory: MemoryEntry = row.clone().into();
    let profile = state
        .db
        .memory_profiles(&[row.id])
        .await?
        .into_iter()
        .next()
        .unwrap_or_else(|| nuono_agent::memory::MemoryProfile::for_memory(&memory));
    let cfg = state.config.snapshot().await;
    Ok(build_response(
        row,
        card_id,
        &profile,
        &cfg.ai.agent_memory_policy,
        chrono::Utc::now(),
    ))
}

fn build_response(
    row: agent_memories::Model,
    card_id: String,
    profile: &nuono_agent::memory::MemoryProfile,
    policy: &nuono_agent::memory::MemoryPolicy,
    now: chrono::DateTime<chrono::Utc>,
) -> AssistantMemoryResponse {
    let memory: MemoryEntry = row.clone().into();
    let strength = nuono_agent::memory::strength(&memory, profile, policy, now);
    AssistantMemoryResponse {
        id: row.id,
        card_id,
        memory_key: row.memory_key,
        content: row.content,
        tier: row.tier,
        tags: parse_memory_tags(&row.tags_json),
        pinned: profile.pinned,
        strength,
        recall_count: profile.recall_count,
        enabled: row.enabled,
        expires_at: row.expires_at.map(nuono_runtime::clock::format_wire_ts),
        created_at: nuono_runtime::clock::format_wire_ts(row.created_at),
        updated_at: nuono_runtime::clock::format_wire_ts(row.updated_at),
    }
}

fn parse_tier(raw: Option<&str>) -> Result<Option<MemoryTier>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.parse::<MemoryTier>().map(Some),
        None => Ok(None),
    }
}

fn parse_optional_expiry(
    raw: Option<&str>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    nuono_runtime::clock::parse_db_ts(trimmed)
        .map(Some)
        .ok_or_else(|| "expires_at 时间格式无效".to_owned())
}

fn normalized_tags_json(tags: Vec<String>) -> String {
    let mut seen = HashSet::new();
    let normalized: Vec<String> = tags
        .into_iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty() && seen.insert(tag.clone()))
        .collect();
    serde_json::to_string(&normalized).unwrap_or_else(|_| "[]".to_owned())
}

fn parse_memory_tags(tags_json: &Option<String>) -> Vec<String> {
    tags_json
        .as_deref()
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .unwrap_or_default()
}

async fn record_private_memory_audit(
    state: &AppState,
    event_type: &str,
    row: &agent_memories::Model,
    actor: &str,
    action: &str,
) {
    let data = serde_json::json!({
        "memory_id": row.id.to_string(),
        "action": action,
        "scope_type": &row.scope_type,
        "scope_key": &row.scope_key,
    });
    if let Err(error) = audit::record_event(&state.db, event_type, None, Some(actor), data).await {
        tracing::warn!(error = %error, memory_id = row.id, event_type, "个人助手记忆审计写入失败");
    }
}
