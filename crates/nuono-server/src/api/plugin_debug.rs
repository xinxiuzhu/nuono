use axum::{Extension, extract::State};
use nuono_runtime::service::plugin_debug::{
    ClearPluginKvRequest, ClearPluginKvResult, DeletePluginKvRequest, PluginKvRecord,
    UpsertPluginKvRequest,
};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::AppState;
use crate::api::ApiResponse;
use crate::api::input::ApiJson as Json;
use crate::middleware::CallerIdentity;

#[utoipa::path(
    get,
    path = "/plugin-kv",
    operation_id = "plugin_debug_list_plugin_kv",
    tag = "plugin_debug",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<PluginKvRecord>>))
)]
pub async fn list_plugin_kv(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<PluginKvRecord>> {
    match nuono_runtime::service::plugin_debug::get_plugin_kv(&state.db, 500).await {
        Ok(rows) => ApiResponse::ok(rows),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[utoipa::path(
    put,
    path = "/plugin-kv",
    operation_id = "plugin_debug_upsert_plugin_kv",
    tag = "plugin_debug",
    request_body = UpsertPluginKvRequest,
    responses((status = 200, description = "新增或更新单条插件键值记录", body = ApiResponse<PluginKvRecord>))
)]
pub async fn upsert_plugin_kv(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<UpsertPluginKvRequest>,
) -> crate::api::ApiReply<PluginKvRecord> {
    let actor = caller
        .map(|Extension(identity)| identity.username)
        .unwrap_or_else(|| "local-admin".into());
    match nuono_runtime::service::plugin_debug::upsert_plugin_kv(&state.db, &request, &actor).await
    {
        Ok(record) => ApiResponse::ok(record),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[utoipa::path(
    delete,
    path = "/plugin-kv",
    operation_id = "plugin_debug_delete_plugin_kv",
    tag = "plugin_debug",
    request_body = DeletePluginKvRequest,
    responses((status = 200, description = "删除单条插件键值记录", body = ApiResponse<String>))
)]
pub async fn delete_plugin_kv(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<DeletePluginKvRequest>,
) -> crate::api::ApiReply<String> {
    let actor = caller
        .map(|Extension(identity)| identity.username)
        .unwrap_or_else(|| "local-admin".into());
    match nuono_runtime::service::plugin_debug::delete_plugin_kv(&state.db, &request, &actor).await
    {
        Ok(()) => ApiResponse::ok(format!("已删除键值 {}", request.key)),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[utoipa::path(
    post,
    path = "/plugin-kv/clear",
    operation_id = "plugin_debug_clear_plugin_kv",
    tag = "plugin_debug",
    request_body = ClearPluginKvRequest,
    responses((status = 200, description = "清空指定插件的全部键值记录", body = ApiResponse<ClearPluginKvResult>))
)]
pub async fn clear_plugin_kv(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<ClearPluginKvRequest>,
) -> crate::api::ApiReply<ClearPluginKvResult> {
    let actor = caller
        .map(|Extension(identity)| identity.username)
        .unwrap_or_else(|| "local-admin".into());
    match nuono_runtime::service::plugin_debug::clear_plugin_kv(&state.db, &request, &actor).await {
        Ok(result) => ApiResponse::ok(result),
        Err(e) => ApiResponse::from_err(&e),
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list_plugin_kv, upsert_plugin_kv, delete_plugin_kv))
        .routes(routes!(clear_plugin_kv))
}
