//! 群组 AI 开关、配额与全局默认群开关设置接口。

use axum::extract::State;
use serde::Deserialize;

use super::{guard, service_gate};
use crate::AppState;
use crate::api::input::ApiJson as Json;
use crate::api::{ApiReply, ApiResponse};

#[derive(Deserialize)]
pub struct SetGroupAiAccessBody {
    pub blocked: bool,
}

/// PATCH /api/groups/{group_id}/ai-access
///
/// 暂停或恢复指定群组的 AI 自动回复能力（按内部群 ID 记录在 `ai.blocked_groups` 中）。
pub async fn set_ai_access(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<SetGroupAiAccessBody>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let mut blocked = state.config.get().await.ai.blocked_groups;
    let was_blocked = blocked.contains(&group_id);
    if body.blocked {
        if !was_blocked {
            blocked.push(group_id);
        }
    } else {
        blocked.retain(|id| *id != group_id);
    }
    blocked.sort_unstable();
    blocked.dedup();
    if let Err(e) = state
        .config
        .update_patch(nuono_runtime::db::RuntimeConfigPatch {
            settings: serde_json::json!({ "ai": { "blocked_groups": blocked } }),
            secrets: Vec::new(),
        })
        .await
    {
        return ApiResponse::from_err(&e);
    }
    if was_blocked != body.blocked {
        let _ = nuono_runtime::audit::record_event(
            &state.db,
            "group.ai_access_changed",
            None,
            Some(caller.username.as_str()),
            serde_json::json!({
                "group_id": group_id.to_string(),
                "ai_blocked": body.blocked,
                "actor": caller.username,
            }),
        )
        .await;
    }
    ApiResponse::ok(serde_json::json!({
        "group_id": group_id.to_string(),
        "ai_blocked": body.blocked,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct GroupQuotaQuery {
    #[serde(default)]
    pub tz_offset: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SetGroupAiQuotaBody {
    #[serde(default)]
    pub minute_tokens: Option<u64>,
    #[serde(default)]
    pub hour_tokens: Option<u64>,
    #[serde(default)]
    pub day_tokens: Option<u64>,
    #[serde(default)]
    pub month_tokens: Option<u64>,
    #[serde(default)]
    pub minute_requests: Option<u64>,
    #[serde(default)]
    pub hour_requests: Option<u64>,
    #[serde(default)]
    pub day_requests: Option<u64>,
    #[serde(default)]
    pub month_requests: Option<u64>,
    #[serde(default)]
    pub window_secs: Option<u64>,
    #[serde(default)]
    pub window_tokens: Option<u64>,
    #[serde(default)]
    pub window_requests: Option<u64>,
}

/// GET /api/groups/{group_id}/ai-quota
///
/// 查询指定群组的 AI Token 周期配额与当前各周期消耗。
pub async fn get_ai_quota(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<GroupQuotaQuery>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let tz_offset = query
        .tz_offset
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let default_limits = state
        .db
        .get_default_group_ai_quota_limits()
        .await
        .unwrap_or_default();
    match state
        .db
        .get_ai_token_quota(nuono_app::entitlement::SUBJECT_GROUP, group_id, tz_offset)
        .await
    {
        Ok(snapshot) => ApiResponse::ok(serde_json::json!({
            "group_id": group_id.to_string(),
            "limits": snapshot.limits,
            "default_limits": default_limits,
            "usage": snapshot.usage,
        })),
        Err(e) => ApiResponse::from_err(&e),
    }
}

/// PUT /api/groups/{group_id}/ai-quota
///
/// 更新或清空指定群组的 AI Token 周期配额（分钟 / 小时 / 日 / 月）。
pub async fn set_ai_quota(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<GroupQuotaQuery>,
    Json(body): Json<SetGroupAiQuotaBody>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let tz_offset = query
        .tz_offset
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let limits = nuono_app::entitlement::AiTokenQuotaLimits {
        minute_tokens: body.minute_tokens,
        hour_tokens: body.hour_tokens,
        day_tokens: body.day_tokens,
        month_tokens: body.month_tokens,
        minute_requests: body.minute_requests,
        hour_requests: body.hour_requests,
        day_requests: body.day_requests,
        month_requests: body.month_requests,
        window_secs: body.window_secs,
        window_tokens: body.window_tokens,
        window_requests: body.window_requests,
    };
    let snapshot = match state
        .db
        .set_ai_token_quota(
            nuono_app::entitlement::SUBJECT_GROUP,
            group_id,
            &limits,
            tz_offset,
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(e) => return ApiResponse::from_err(&e),
    };
    let default_limits = state
        .db
        .get_default_group_ai_quota_limits()
        .await
        .unwrap_or_default();
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "group.ai_quota_changed",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "group_id": group_id.to_string(),
            "limits": snapshot.limits,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(serde_json::json!({
        "group_id": group_id.to_string(),
        "limits": snapshot.limits,
        "default_limits": default_limits,
        "usage": snapshot.usage,
    }))
}

#[derive(serde::Serialize)]
pub struct GroupDefaultsView {
    pub default_enabled: bool,
}

#[derive(Deserialize)]
pub struct UpdateGroupDefaultsBody {
    pub default_enabled: bool,
}

pub async fn get_settings(State(state): State<AppState>) -> ApiReply<GroupDefaultsView> {
    match state.db.new_group_default_enabled().await {
        Ok(default_enabled) => ApiResponse::ok(GroupDefaultsView { default_enabled }),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub async fn update_settings(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    Json(body): Json<UpdateGroupDefaultsBody>,
) -> ApiReply<GroupDefaultsView> {
    if let Err(e) = state
        .db
        .set_new_group_default_enabled(body.default_enabled)
        .await
    {
        return ApiResponse::from_err(&e);
    }
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "groups.default_enabled_changed",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "default_enabled": body.default_enabled,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(GroupDefaultsView {
        default_enabled: body.default_enabled,
    })
}
