//! 持久化源码插件操作任务（安装、更新、联合更新、卸载、恢复编译、重试、重启）的 HTTP 接口。
use super::{
    ApiResponse, AppState, InstallBody, Json, LinkInstallBody, OpenApiRouter, Path, State, context,
    routes,
};
use crate::source_operations::{
    jobs::{self, StoreJob, StoreJobs},
    update_all::{self, IsolateExtension},
};
use nuono_tooling::source_build::SourceKind;
use serde::Deserialize;

pub(super) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list_jobs))
        .routes(routes!(install_from_repo))
        .routes(routes!(install))
        .routes(routes!(update))
        .routes(routes!(update_all_route))
        .routes(routes!(enable_extension))
        .routes(routes!(uninstall))
        .routes(routes!(retry))
        .routes(routes!(dismiss))
        .routes(routes!(restart))
}
#[derive(Deserialize, Default)]
struct JobQuery {
    log_id: Option<String>,
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct UninstallQuery {
    /// 重启生效后是否同步删除该插件的配置与密钥（默认保留）。
    #[serde(default)]
    purge_config: bool,
    /// 重启生效后是否同步删除该插件的键值存储、专属业务表与本地数据目录（默认保留）。
    #[serde(default)]
    purge_data: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::IsolateExtensionBody)]
struct IsolateExtensionBody {
    #[serde(default)]
    #[schema(value_type = crate::source_schemas::SourceKindSchema)]
    kind: SourceKind,
    id: String,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize, Default, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::UpdateAllBody)]
struct UpdateAllBody {
    /// 需要本次联合更新时暂时隔离（跳过编译、保留源码与数据）的不兼容扩展。
    #[serde(default)]
    isolate_extensions: Vec<IsolateExtensionBody>,
}

#[derive(Deserialize, Default, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::RetryJobBody)]
struct RetryJobBody {
    /// 是否将上次构建失败报告的不兼容扩展暂时跳过编译后继续执行原更新任务。
    #[serde(default)]
    isolate_failed: bool,
}

#[utoipa::path(get, path="/store/jobs", operation_id="plugin_store_jobs", tag="plugin_store", params(("log_id"=Option<String>,Query,description="只读取这一项任务的日志，最多256KiB")), responses((status=200, body=ApiResponse<StoreJobs>)))]
async fn list_jobs(
    State(state): State<AppState>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<JobQuery>,
) -> crate::api::ApiReply<StoreJobs> {
    match jobs::list_jobs(&context(&state), query.log_id.as_deref()).await {
        Ok(jobs) => ApiResponse::ok(jobs),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
#[utoipa::path(post, path="/store/install", operation_id="plugin_store_install_from_repo", tag="plugin_store", description="从 Git 仓库链接安装扩展。类型由仓库 Cargo.toml 自动识别（适配器自动装入 adapters/）；扩展 ID 为选填，留空时优先对齐商店规范 ID 或 Cargo.toml 清单 ID，避免同一扩展重复安装。", request_body=LinkInstallBody, responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
async fn install_from_repo(
    State(state): State<AppState>,
    Json(body): Json<LinkInstallBody>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_link_install(context(&state), body.repo_url, body.id).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
#[utoipa::path(post, path="/store/install/{id}", operation_id="plugin_store_install", tag="plugin_store", description="从插件商店目录安装指定扩展（商店条目自带类型与 ID，适配器路径带 adapter: 前缀）。", request_body=InstallBody, params(("id"=String,Path)), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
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
#[utoipa::path(post, path="/store/update/{id}", operation_id="plugin_store_update", tag="plugin_store", params(("id"=String,Path)), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit(context(&state), id, "update", None, None, None).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
/// 事务性联合更新 Nuono 框架与全部已安装源码扩展，并在统一编译通过后等待重启生效。
#[utoipa::path(post, path="/store/update-all", operation_id="plugin_store_update_all", tag="plugin_store", request_body=UpdateAllBody, responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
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
    match update_all::submit_update_all(context(&state), isolate_extensions).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
/// 解除不兼容扩展的暂禁编译状态并重新触发统一构建。
#[utoipa::path(post, path="/store/enable/{id}", operation_id="plugin_store_enable", tag="plugin_store", params(("id"=String,Path)), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
async fn enable_extension(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<StoreJob> {
    match jobs::submit_enable(context(&state), id).await {
        Ok(job) => ApiResponse::ok(job),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
#[utoipa::path(delete, path="/store/uninstall/{id}", operation_id="plugin_store_uninstall", tag="plugin_store", params(("id"=String,Path), UninstallQuery), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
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
#[utoipa::path(post, path="/store/jobs/{id}/retry", operation_id="plugin_store_job_retry", tag="plugin_store", request_body=RetryJobBody, params(("id"=String,Path)), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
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
#[utoipa::path(post, path="/store/jobs/{id}/dismiss", operation_id="plugin_store_job_dismiss", tag="plugin_store", params(("id"=String,Path)), responses((status=200, body=ApiResponse<crate::source_schemas::StoreJobSchema>)))]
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
#[utoipa::path(post, path="/store/jobs/{id}/restart", operation_id="plugin_store_job_restart", tag="plugin_store", params(("id"=String,Path)), responses((status=200, body=ApiResponse<String>)))]
async fn restart(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<String> {
    match jobs::restart(context(&state), id).await {
        Ok(value) => ApiResponse::ok(value),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}
