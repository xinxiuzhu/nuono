//! 需认证并记入审计日志的非核心数据表批量删除与清空接口。

use crate::api::input::ApiJson as Json;
use crate::{AppState, api::ApiResponse, backup::RESTORE_MARKER, middleware::CallerIdentity};
use axum::{
    Extension,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use nuono_runtime::{
    db::{DropTablesRequest, DropTablesResult, TruncateTablesRequest, TruncateTablesResult},
    error::NuonoError,
};
use utoipa_axum::{router::OpenApiRouter, routes};

pub(super) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(drop_tables))
        .routes(routes!(truncate_tables))
}

#[utoipa::path(
    post,
    path = "/tables/drop",
    operation_id = "database_drop_tables",
    tag = "database",
    request_body = DropTablesRequest,
    responses(
        (status = 200, body = ApiResponse<DropTablesResult>),
        (status = 400, description = "参数无效或缺少风险确认"),
        (status = 403, description = "核心框架表受保护或权限不足"),
        (status = 404, description = "数据表不存在"),
        (status = 409, description = "存在外键依赖或数据库正在恢复中"),
        (status = 503, description = "数据库操作超时或连接不可用")
    )
)]
async fn drop_tables(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<DropTablesRequest>,
) -> Response {
    let actor = caller
        .map(|Extension(identity)| identity.username)
        .unwrap_or_else(|| "local-admin".into());
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let _guard = state.restore_lock.lock().await;
        if state.paths.data.join(RESTORE_MARKER).exists()
            || crate::backup::transfer::is_pending(&state.paths.data)
        {
            return Err(NuonoError::Conflict(
                "数据库已安排恢复，请在重启完成后再执行删表操作".into(),
            ));
        }
        state.db.drop_tables(&request, &actor).await
    })
    .await;

    match result {
        Ok(Ok(result)) => ApiResponse::ok(result).into_response(),
        Ok(Err(error)) => error_response::<DropTablesResult>(error),
        Err(_) => error_response::<DropTablesResult>(NuonoError::Timeout(
            "删表操作超时，请刷新数据表目录核对结果".into(),
        )),
    }
}

#[utoipa::path(
    post,
    path = "/tables/truncate",
    operation_id = "database_truncate_tables",
    tag = "database",
    request_body = TruncateTablesRequest,
    responses(
        (status = 200, body = ApiResponse<TruncateTablesResult>),
        (status = 400, description = "参数无效或缺少风险确认"),
        (status = 403, description = "核心框架表受保护或权限不足"),
        (status = 404, description = "数据表不存在"),
        (status = 409, description = "存在外键依赖或数据库正在恢复中"),
        (status = 503, description = "数据库操作超时或连接不可用")
    )
)]
async fn truncate_tables(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<TruncateTablesRequest>,
) -> Response {
    let actor = caller
        .map(|Extension(identity)| identity.username)
        .unwrap_or_else(|| "local-admin".into());
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let _guard = state.restore_lock.lock().await;
        if state.paths.data.join(RESTORE_MARKER).exists()
            || crate::backup::transfer::is_pending(&state.paths.data)
        {
            return Err(NuonoError::Conflict(
                "数据库已安排恢复，请在重启完成后再执行清空操作".into(),
            ));
        }
        state.db.truncate_tables(&request, &actor).await
    })
    .await;

    match result {
        Ok(Ok(result)) => ApiResponse::ok(result).into_response(),
        Ok(Err(error)) => error_response::<TruncateTablesResult>(error),
        Err(_) => error_response::<TruncateTablesResult>(NuonoError::Timeout(
            "清空操作超时，请刷新数据表目录核对结果".into(),
        )),
    }
}

fn error_response<T: serde::Serialize>(error: NuonoError) -> Response {
    let status = match error {
        NuonoError::InvalidInput(_) | NuonoError::Validation(_) => StatusCode::BAD_REQUEST,
        NuonoError::PermissionDenied(_) | NuonoError::Unauthorized(_) => StatusCode::FORBIDDEN,
        NuonoError::NotFound(_) => StatusCode::NOT_FOUND,
        NuonoError::Conflict(_) => StatusCode::CONFLICT,
        NuonoError::Timeout(_) | NuonoError::DatabaseConnection(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, ApiResponse::<T>::from_err(&error)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_mutation_openapi_and_error_statuses_are_declared() {
        let document = serde_json::to_value(router().into_openapi()).unwrap();
        assert!(document["paths"]["/tables/drop"]["post"]["requestBody"].is_object());
        assert!(document["paths"]["/tables/drop"]["post"]["responses"]["403"].is_object());
        assert!(document["paths"]["/tables/drop"]["post"]["responses"]["409"].is_object());
        assert!(document["paths"]["/tables/truncate"]["post"]["requestBody"].is_object());
        assert!(document["paths"]["/tables/truncate"]["post"]["responses"]["403"].is_object());
        assert!(document["paths"]["/tables/truncate"]["post"]["responses"]["409"].is_object());
        assert_eq!(
            error_response::<DropTablesResult>(NuonoError::PermissionDenied("core".into()))
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            error_response::<TruncateTablesResult>(NuonoError::Conflict("fk".into())).status(),
            StatusCode::CONFLICT
        );
    }
}
