//! 已安装源码插件的 Git 提交历史分页查询与版本切换 HTTP 接口。
use super::{ApiResponse, AppState, Json, Path, State, context};
use crate::api::input::ApiQuery as Query;
use crate::source_operations::{git, jobs};
use git::{GitHistory, HistoryQuery};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutBody {
    commit: String,
    expected_commit: String,
}

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/store/git/{id}", axum::routing::get(history))
        .route(
            "/store/git/by-name/{name}",
            axum::routing::get(history_by_name),
        )
        .route("/store/git/{id}/refresh", axum::routing::post(refresh_git))
        .route("/store/git/{id}/checkout", axum::routing::post(checkout))
        .route(
            "/store/framework/git",
            axum::routing::get(framework_history),
        )
        .route(
            "/store/framework/git/refresh",
            axum::routing::post(framework_refresh_git),
        )
        .route(
            "/store/framework/git/checkout",
            axum::routing::post(framework_checkout),
        )
}

async fn history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> crate::api::ApiReply<GitHistory> {
    match git::history_view(&context(&state), &id, &query).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn history_by_name(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> crate::api::ApiReply<GitHistory> {
    match git::history_by_name(&context(&state), &name, &query).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn refresh_git(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<String> {
    let result = git::refresh_git(&context(&state), &id).await;
    match result {
        Ok(message) => ApiResponse::ok(message),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn checkout(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<CheckoutBody>,
) -> crate::api::ApiReply<jobs::StoreJob> {
    match jobs::submit_checkout(context(&state), id, body.commit, body.expected_commit).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

/// 查询 Nuono 框架源码仓库的分支、标签与分页提交历史。
async fn framework_history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> crate::api::ApiReply<GitHistory> {
    match git::framework_history_view(&context(&state), &query).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

/// 刷新 Nuono 框架源码仓库的远程分支与标签引用，不改动当前工作区提交。
async fn framework_refresh_git(State(state): State<AppState>) -> crate::api::ApiReply<String> {
    match git::refresh_framework_git(&context(&state)).await {
        Ok(message) => ApiResponse::ok(message),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

/// 切换 Nuono 框架源码到指定 Git 提交并触发统一构建，重启后生效。
async fn framework_checkout(
    State(state): State<AppState>,
    Json(body): Json<CheckoutBody>,
) -> crate::api::ApiReply<jobs::StoreJob> {
    match jobs::submit_framework_checkout(context(&state), body.commit, body.expected_commit).await
    {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
