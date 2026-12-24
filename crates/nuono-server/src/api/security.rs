use crate::api::input::ApiJson as Json;
use axum::extract::State;
use serde::Deserialize;

use crate::AppState;
use crate::api::ApiResponse;

pub async fn list_blacklists(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<nuono_runtime::service::security::BlacklistRecord>> {
    ApiResponse::from_result(nuono_runtime::service::security::get_blacklists(&state.db).await)
}

#[derive(Deserialize)]
pub struct AddBlacklistBody {
    target_type: String,
    target_id: String,
    reason: Option<String>,
}

pub async fn add_blacklist(
    State(state): State<AppState>,
    Json(body): Json<AddBlacklistBody>,
) -> crate::api::ApiReply<String> {
    let target_type = body.target_type.trim();
    if !matches!(target_type, "user" | "group") {
        return ApiResponse::bad_request("黑名单类型仅支持 user 或 group");
    }
    let target_id = body.target_id.trim();
    if target_id.is_empty() {
        return ApiResponse::bad_request("目标 ID 不能为空");
    }
    let reason = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match nuono_runtime::service::security::add_blacklist(&state.db, target_type, target_id, reason)
        .await
    {
        Ok(id) => ApiResponse::ok(id.to_string()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub async fn delete_blacklist(
    State(state): State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<i64>,
) -> crate::api::ApiReply<()> {
    match nuono_runtime::service::security::delete_blacklist(&state.db, id).await {
        Ok(()) => ApiResponse::ok(()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub async fn list_filter_rules(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<nuono_runtime::service::security::FilterRuleRecord>> {
    ApiResponse::from_result(nuono_runtime::service::security::get_filter_rules(&state.db).await)
}

fn default_filter_type() -> String {
    "receive".to_string()
}

#[derive(Deserialize)]
pub struct AddFilterRuleBody {
    #[serde(default = "default_filter_type")]
    filter_type: String,
    pattern: String,
    match_mode: Option<String>,
    target_id: Option<String>,
}

pub async fn add_filter_rule(
    State(state): State<AppState>,
    Json(body): Json<AddFilterRuleBody>,
) -> crate::api::ApiReply<String> {
    let filter_type = body.filter_type.trim();
    let pattern = body.pattern.trim();
    let match_mode = body
        .match_mode
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("simple");
    if let Err(err) = nuono_app::filter::validate_filter_rule(filter_type, pattern, match_mode) {
        return ApiResponse::bad_request(err.to_string());
    }
    let target_id = body
        .target_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match nuono_runtime::service::security::add_filter_rule(
        &state.db,
        filter_type,
        pattern,
        Some(match_mode),
        target_id,
    )
    .await
    {
        Ok(id) => ApiResponse::ok(id.to_string()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize)]
pub struct ToggleFilterBody {
    enabled: bool,
}

pub async fn toggle_filter_rule(
    State(state): State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<i64>,
    Json(body): Json<ToggleFilterBody>,
) -> crate::api::ApiReply<()> {
    match nuono_runtime::service::security::toggle_filter_rule(&state.db, id, body.enabled).await {
        Ok(()) => ApiResponse::ok(()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub async fn delete_filter_rule(
    State(state): State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<i64>,
) -> crate::api::ApiReply<()> {
    match nuono_runtime::service::security::delete_filter_rule(&state.db, id).await {
        Ok(()) => ApiResponse::ok(()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/blacklists",
            axum::routing::get(list_blacklists).post(add_blacklist),
        )
        .route("/blacklists/{id}", axum::routing::delete(delete_blacklist))
        .route(
            "/filter-rules",
            axum::routing::get(list_filter_rules).post(add_filter_rule),
        )
        .route(
            "/filter-rules/{id}",
            axum::routing::delete(delete_filter_rule),
        )
        .route(
            "/filter-rules/{id}/toggle",
            axum::routing::post(toggle_filter_rule),
        )
}
