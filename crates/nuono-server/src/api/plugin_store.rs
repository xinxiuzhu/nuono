//! 源码插件商店目录查询与插件安装/更新任务管理的 HTTP 接口层。
mod git;
mod jobs;
use crate::api::input::{ApiJson as Json, ApiPath as Path};
use crate::source_operations::{self, OperationContext, plugin_target, store_catalog};
pub use crate::source_operations::{
    InstalledExtension, StoreCatalog, StorePlugin, StoreSettingsBody, readme::StorePluginReadme,
};
use crate::{AppState, api::ApiResponse};
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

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

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/store/list", axum::routing::get(list))
        .route("/store/catalog", axum::routing::get(catalog))
        .route("/store/installed", axum::routing::get(installed))
        .route("/store/icon/{id}", axum::routing::get(icon))
        .route("/store/readme/{id}", axum::routing::get(readme))
        .route("/store/refresh", axum::routing::post(refresh))
        .route("/store/settings", axum::routing::get(settings))
        .route("/store/settings", axum::routing::post(save_settings))
        .merge(jobs::router())
        .merge(git::router())
        .route("/store/check/{id}", axum::routing::get(check_installed))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallBody {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkInstallBody {
    pub repo_url: String,
    #[serde(default)]
    pub id: Option<String>,
}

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

async fn list(State(state): State<AppState>) -> crate::api::ApiReply<Vec<StorePlugin>> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, false).await {
        Ok(view) => ApiResponse::ok(view.plugins),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

async fn catalog(State(state): State<AppState>) -> crate::api::ApiReply<StoreCatalog> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, false).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

async fn installed() -> crate::api::ApiReply<Vec<InstalledExtension>> {
    match source_operations::installed_extensions().await {
        Ok(items) => ApiResponse::ok(items),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

/// 将校验后的商店图标资源转换为带 ETag、缓存与 SVG 沙箱安全头的 HTTP 响应。
fn store_icon_response(
    asset: &source_operations::icon::StoreIconAsset,
    request: &HeaderMap,
) -> Response {
    let etag = format!("\"{}\"", asset.hash);
    let unchanged = request.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
            })
        })
    });
    let mut response = Response::new(if unchanged {
        Body::empty()
    } else {
        Body::from(asset.bytes.clone())
    });
    if unchanged {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
    }
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if asset.content_type == "image/svg+xml" {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"),
        );
    }
    response
}

async fn icon(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let cfg = state.config.snapshot().await;
    match source_operations::icon::load_icon(&id, &cfg.plugin_store).await {
        Ok(Some(asset)) => store_icon_response(&asset, &headers),
        Ok(None) => {
            let mut response = StatusCode::NOT_FOUND.into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            );
            response
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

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

async fn refresh(State(state): State<AppState>) -> crate::api::ApiReply<StoreCatalog> {
    let cfg = state.config.snapshot().await;
    match store_catalog(&cfg.plugin_store, true).await {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error.0),
    }
}

async fn save_settings(
    State(state): State<AppState>,
    Json(body): Json<StoreSettingsBody>,
) -> crate::api::ApiReply<()> {
    match source_operations::save_settings(&state.config, body).await {
        Ok(()) => ApiResponse::ok(()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn check_installed(Path(id): Path<String>) -> crate::api::ApiReply<bool> {
    match plugin_target(&id) {
        Ok(target) => ApiResponse::ok(target.exists()),
        Err(error) => ApiResponse::bad_request(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn svg_icon_response_sets_sandbox_csp_and_supports_etag_304() {
        let asset = source_operations::icon::StoreIconAsset::from_bytes(
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
        )
        .unwrap();
        let response = store_icon_response(&asset, &HeaderMap::new());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert!(
            response.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
        let etag = response.headers()[header::ETAG].clone();
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), asset.bytes.as_slice());

        let mut req_headers = HeaderMap::new();
        req_headers.insert(header::IF_NONE_MATCH, etag);
        let not_modified = store_icon_response(&asset, &req_headers);
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    }
}
