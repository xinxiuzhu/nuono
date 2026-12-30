//! 需认证并记入审计日志的非核心数据表批量删除与清空接口。

use crate::api::input::ApiJson as Json;
use crate::{AppState, api::ApiResponse, middleware::CallerIdentity};
use axum::{
    Extension,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use nuono_backup::RESTORE_MARKER;
use nuono_runtime::{
    db::{DropTablesRequest, DropTablesResult, TruncateTablesRequest, TruncateTablesResult},
    error::NuonoError,
};

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/tables/drop", axum::routing::post(drop_tables))
        .route("/tables/truncate", axum::routing::post(truncate_tables))
}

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
            || nuono_backup::transfer::is_pending(&state.paths.data)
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
            || nuono_backup::transfer::is_pending(&state.paths.data)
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
    fn table_mutation_error_statuses_are_mapped() {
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
