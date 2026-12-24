//! 网页控制复用框架的优雅停止、重启与维护锁。
use axum::extract::State;
use nuono_runtime::core_commands::RestartService;
use serde::Deserialize;

use crate::{
    AppState,
    api::{ApiReply, ApiResponse, input::ApiJson},
    maintenance::ServerRestartService,
};

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/shutdown", axum::routing::post(shutdown))
        .route("/restart", axum::routing::post(restart))
}

#[derive(Deserialize)]
struct ServiceControlRequest {
    confirmation: String,
}

async fn shutdown(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<ServiceControlRequest>,
) -> ApiReply<String> {
    if body.confirmation != "shutdown" {
        return ApiResponse::bad_request("请确认关闭 Nuono 服务");
    }
    let service = ServerRestartService::new(&state.paths, state.manager.framework_control.clone());
    match service.shutdown("dashboard shutdown").await {
        Ok(()) => {
            tracing::info!("管理网页已请求关闭 Nuono 服务");
            ApiResponse::ok("关机请求已提交".to_string())
        }
        Err(error) => ApiResponse::conflict(error),
    }
}

async fn restart(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<ServiceControlRequest>,
) -> ApiReply<String> {
    if body.confirmation != "restart" {
        return ApiResponse::bad_request("请确认重启 Nuono 服务");
    }
    let service = ServerRestartService::new(&state.paths, state.manager.framework_control.clone())
        .with_config_path(state.config.config_path().to_path_buf());
    let prepared = match service.prepare_restart("dashboard restart", None).await {
        Ok(prepared) => prepared,
        Err(error) => return ApiResponse::conflict(error),
    };
    let will_prebuild = prepared.will_prebuild();
    match prepared.commit().await {
        Ok(()) => {
            if will_prebuild {
                tracing::info!("管理网页已请求重启 Nuono 服务（已启动后台预编译）");
                ApiResponse::ok(
                    "检测到源码变更，正在后台预编译新版本（期间服务保持在线），编译通过后将自动重启。"
                        .to_string(),
                )
            } else {
                tracing::info!("管理网页已请求重启 Nuono 服务");
                ApiResponse::ok("重启请求已提交".to_string())
            }
        }
        Err(error) => ApiResponse::internal(error),
    }
}
