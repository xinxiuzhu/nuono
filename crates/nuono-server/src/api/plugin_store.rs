//! 源码插件商店目录查询与插件安装/更新任务管理的 HTTP 接口层。
mod git;
mod jobs;
use crate::api::input::{ApiJson as Json, ApiPath as Path};
use crate::source_operations::{self, OperationContext, plugin_target, store_catalog};
pub use crate::source_operations::{
    InstalledExtension, StoreCatalog, StorePlugin, StoreSettingsBody, readme::StorePluginReadme,
};
use crate::{AppState, api::ApiResponse};
use axum::extract::State;
use serde::Deserialize;
use utoipa_axum::{router::OpenApiRouter, routes};

fn context(state: &AppState) -> OperationContext {
    OperationContext {
        bot_instances: state.bot_instances.clone(),
        data: state.paths.data.clone(),
        config: state.config.clone(),
        db: state.db.clone(),
        plugin_host: state.manager.plugin_host.clone(),
        framework_control: state.manager.framework_control.clone(),
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(catalog))
        .routes(routes!(installed))
        .routes(routes!(readme))
        .routes(routes!(refresh))
        .routes(routes!(settings))
        .routes(routes!(save_settings))
        .merge(jobs::router())
        .merge(git::router())
        .routes(routes!(check_installed))
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::InstallBody)]
pub struct InstallBody {}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::LinkInstallBody)]
pub struct LinkInstallBody {
    pub repo_url: String,
    #[serde(default)]
    pub id: Option<String>,
}

#[utoipa::path(
    get, path = "/store/settings", operation_id = "plugin_store_settings", tag = "plugin_store",
    responses((status = 200, body = ApiResponse<StoreSettingsBody>))
)]
async fn settings(State(state): State<AppState>) -> crate::api::ApiReply<StoreSettingsBody> {
    let cfg = state.config.snapshot().await;
    let index_url = cfg
        .plugin_store
        .index_url
        .as_deref()
        .map(str::trim)
        .filter(|url| {
            !url.is_empty() && *url != nuono_runtime::config::OFFICIAL_PLUGIN_STORE_INDEX_URL
        })
        .unwrap_or_default()
        .to_string();
    let github_mirror = cfg
        .plugin_store
        .effective_github_mirror()
        .unwrap_or_default()
        .to_string();
    let proxy_url = cfg
        .plugin_store
        .effective_proxy_url()
        .unwrap_or_default()
        .to_string();
    ApiResponse::ok(StoreSettingsBody {
        index_url,
        github_mirror,
        proxy_url,
    })
}

#[utoipa::path(
    get,
    path = "/store/list",
    operation_id = "plugin_store_list",
    tag = "plugin_store",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<StorePlugin>>))
)]
async fn list(State(state): State<AppState>) -> crate::api::ApiReply<Vec<StorePlugin>> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, false).await {
        Ok(view) => ApiResponse::ok(view.plugins),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

#[utoipa::path(
    get, path = "/store/catalog", operation_id = "plugin_store_catalog", tag = "plugin_store",
    responses((status = 200, body = ApiResponse<StoreCatalog>))
)]
async fn catalog(State(state): State<AppState>) -> crate::api::ApiReply<StoreCatalog> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, false).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

#[utoipa::path(
    get,
    path = "/store/installed",
    operation_id = "plugin_store_installed",
    tag = "plugin_store",
    description = "读取本机已安装的源码扩展与运行中清单（包含未上架插件商店的本地与私有 Git 扩展，不访问远端商店索引）。",
    responses((status = 200, body = ApiResponse<Vec<InstalledExtension>>))
)]
async fn installed() -> crate::api::ApiReply<Vec<InstalledExtension>> {
    match source_operations::installed_extensions().await {
        Ok(items) => ApiResponse::ok(items),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

#[utoipa::path(
    get,
    path = "/store/readme/{id}",
    operation_id = "plugin_store_readme",
    tag = "plugin_store",
    params(("id" = String, Path)),
    description = "读取商店扩展的 README 说明文档与更新时间；已安装且版本一致时优先读取本地文件，未安装时从远端仓库代理获取并缓存。",
    responses((status = 200, body = ApiResponse<StorePluginReadme>))
)]
async fn readme(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<StorePluginReadme> {
    let cfg = state.config.snapshot().await;
    match source_operations::readme::load_readme(&id, &cfg.plugin_store).await {
        Ok(readme) => ApiResponse::ok(readme),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

#[utoipa::path(
    post, path = "/store/refresh", operation_id = "plugin_store_refresh", tag = "plugin_store",
    responses((status = 200, body = ApiResponse<StoreCatalog>))
)]
async fn refresh(State(state): State<AppState>) -> crate::api::ApiReply<StoreCatalog> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, true).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

#[utoipa::path(
    post, path = "/store/settings", operation_id = "plugin_store_save_settings", tag = "plugin_store",
    request_body = StoreSettingsBody,
    responses((status = 200, body = ApiResponse<super::docs::Empty>))
)]
async fn save_settings(
    State(state): State<AppState>,
    Json(body): Json<StoreSettingsBody>,
) -> crate::api::ApiReply<()> {
    match source_operations::save_settings(&state.config, body).await {
        Ok(()) => ApiResponse::ok(()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    get,
    path = "/store/check/{id}",
    operation_id = "plugin_store_check_installed",
    tag = "plugin_store",
    params(("id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<bool>))
)]
async fn check_installed(Path(id): Path<String>) -> crate::api::ApiReply<bool> {
    match plugin_target(&id) {
        Ok(target) => ApiResponse::ok(target.exists()),
        Err(error) => ApiResponse::bad_request(error),
    }
}
