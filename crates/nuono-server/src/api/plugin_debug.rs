use axum::{Extension, extract::State};
use nuono_runtime::service::plugin_debug::{
    ClearPluginKvRequest, ClearPluginKvResult, DeletePluginKvRequest, PluginKvRecord,
    UpsertPluginKvRequest,
};

use crate::AppState;
use crate::api::ApiResponse;
use crate::api::input::ApiJson as Json;
use crate::middleware::CallerIdentity;

pub async fn list_plugin_kv(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<PluginKvRecord>> {
    match nuono_runtime::service::plugin_debug::get_plugin_kv(&state.db, 500).await {
        Ok(rows) => ApiResponse::ok(rows),
        Err(e) => ApiResponse::from_err(&e),
    }
}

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

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/plugin-kv",
            axum::routing::get(list_plugin_kv)
                .put(upsert_plugin_kv)
                .delete(delete_plugin_kv),
        )
        .route("/plugin-kv/clear", axum::routing::post(clear_plugin_kv))
}
