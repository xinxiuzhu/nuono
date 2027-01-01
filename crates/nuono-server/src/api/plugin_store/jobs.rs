//! 持久化源码插件操作任务（安装、更新、联合更新、卸载、恢复编译、重试、重启）的 HTTP 接口。
use super::{ApiResponse, AppState, InstallBody, Json, LinkInstallBody, Path, State, context};
use crate::source_operations::{
    jobs::{self, StoreJob, StoreJobs},
    update_all::{self, IsolateExtension},
};
use nuono_tooling::source_build::SourceKind;
use serde::Deserialize;

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/store/jobs", axum::routing::get(list_jobs))
        .route("/store/install", axum::routing::post(install_from_repo))
        .route("/store/install/{id}", axum::routing::post(install))
        .route("/store/update/{id}", axum::routing::post(update))
        .route("/store/update-all", axum::routing::post(update_all_route))
        .route("/store/enable/{id}", axum::routing::post(enable_extension))
        .route("/store/uninstall/{id}", axum::routing::delete(uninstall))
        .route("/store/jobs/{id}/retry", axum::routing::post(retry))
        .route("/store/jobs/{id}/dismiss", axum::routing::post(dismiss))
        .route("/store/jobs/{id}/restart", axum::routing::post(restart))
}
#[derive(Deserialize, Default)]
struct JobQuery {
    log_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct UninstallQuery {
    /// 重启生效后是否同步删除该插件的配置与密钥（默认保留）。
    #[serde(default)]
    purge_config: bool,
    /// 重启生效后是否同步删除该插件的键值存储、专属业务表与本地数据目录（默认保留）。
    #[serde(default)]
    purge_data: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IsolateExtensionBody {
    #[serde(default)]
    kind: SourceKind,
    id: String,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UpdatePluginBody {
    /// 是否跳过商店固定版本锁定，直接拉取该扩展仓库默认分支最新提交。
    #[serde(default)]
    follow_upstream: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UpdateAllBody {
    /// 需要本次联合更新时暂时隔离（跳过编译、保留源码与数据）的不兼容扩展。
    #[serde(default)]
    isolate_extensions: Vec<IsolateExtensionBody>,
    /// 是否跳过商店固定版本锁定，直接按各扩展仓库默认分支最新提交检查并更新。
    #[serde(default)]
    follow_upstream: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RetryJobBody {
    /// 是否将上次构建失败报告的不兼容扩展暂时跳过编译后继续执行原更新任务。
    #[serde(default)]
    isolate_failed: bool,
}

async fn list_jobs(
    State(state): State<AppState>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<JobQuery>,
) -> crate::api::ApiReply<StoreJobs> {
    match jobs::list_jobs(&context(&state), query.log_id.as_deref()).await {
        Ok(jobs) => ApiResponse::ok(jobs),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn install_from_repo(
    State(state): State<AppState>,
    Json(body): Json<LinkInstallBody>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_link_install(context(&state), body.repo_url, body.id).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn install(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(_body): Json<InstallBody>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit(context(&state), id, "install", None, None, None).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<UpdatePluginBody>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_update(context(&state), id, payload.follow_upstream).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
/// 事务性联合更新 Nuono 框架与全部已安装源码扩展，并在统一编译通过后等待重启生效。
async fn update_all_route(
    State(state): State<AppState>,
    Json(payload): Json<UpdateAllBody>,
) -> crate::api::ApiReply<StoreJob> {
    let isolate_extensions = payload
        .isolate_extensions
        .into_iter()
        .map(|item| IsolateExtension {
            kind: item.kind,
            id: item.id,
            reason: item.reason,
        })
        .collect();
    match update_all::submit_update_all(
        context(&state),
        isolate_extensions,
        payload.follow_upstream,
    )
    .await
    {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
/// 解除不兼容扩展的暂禁编译状态并重新触发统一构建。
async fn enable_extension(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_enable(context(&state), id).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn uninstall(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<UninstallQuery>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_uninstall(context(&state), id, query.purge_config, query.purge_data).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn retry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<RetryJobBody>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::retry(context(&state), id, payload.isolate_failed).await {
        Ok(value) => ApiResponse::ok(value),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
/// 手动忽略失败状态的插件或框架操作告警。
async fn dismiss(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::dismiss(context(&state), id.clone()).await {
        Ok(value) => {
            state
                .operations
                .dismiss_issue(&format!("plugin-job-failed:{id}"))
                .await;
            ApiResponse::ok(value)
        }
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
async fn restart(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<String> {
    match jobs::restart(context(&state), id).await {
        Ok(value) => ApiResponse::ok(value),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
