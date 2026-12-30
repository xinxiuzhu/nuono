//! 需认证并记入审计日志的数据表记录增删改接口（客户端重试时可复用同一持久化操作 UUID 实现幂等）。
use crate::api::input::{ApiJson as Json, ApiPath as Path};
use crate::{AppState, api::ApiResponse, middleware::CallerIdentity};
use axum::{
    Extension,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use nuono_backup::RESTORE_MARKER;
use nuono_runtime::{
    db::{
        BatchMutationRequest, BatchMutationResult, MutationOperation, MutationRequest,
        MutationResult,
    },
    error::NuonoError,
};

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/tables/{table}/records",
            axum::routing::post(create).patch(update).delete(delete),
        )
        .route("/tables/{table}/batch", axum::routing::post(batch))
}

async fn create(
    State(state): State<AppState>,
    Path(table): Path<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<MutationRequest>,
) -> Response {
    mutate(state, table, caller, request, MutationOperation::Create).await
}

async fn update(
    State(state): State<AppState>,
    Path(table): Path<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<MutationRequest>,
) -> Response {
    mutate(state, table, caller, request, MutationOperation::Update).await
}

async fn delete(
    State(state): State<AppState>,
    Path(table): Path<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<MutationRequest>,
) -> Response {
    mutate(state, table, caller, request, MutationOperation::Delete).await
}

async fn batch(
    State(state): State<AppState>,
    Path(table): Path<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<BatchMutationRequest>,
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
                "数据库已安排恢复，请在重启完成后重新读取记录".into(),
            ));
        }
        let policies = super::policies::PluginPolicies::load(&state)
            .await
            .map_err(|_| NuonoError::DatabaseQuery("读取插件管理声明失败，请稍后重试".into()))?;
        state
            .db
            .apply_table_batch_with_policy(&table, &request, &actor, policies.policy(&table))
            .await
    })
    .await;
    match result {
        Ok(Ok(result)) => ApiResponse::ok(result).into_response(),
        Ok(Err(error)) => error_response_for::<BatchMutationResult>(error),
        Err(_) => error_response_for::<BatchMutationResult>(NuonoError::Timeout(
            "批量提交超时，请刷新数据核对结果".into(),
        )),
    }
}

async fn mutate(
    state: AppState,
    table: String,
    caller: Option<Extension<CallerIdentity>>,
    request: MutationRequest,
    operation: MutationOperation,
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
                "数据库已安排恢复，请在重启完成后重新读取记录".into(),
            ));
        }
        let policies = super::policies::PluginPolicies::load(&state)
            .await
            .map_err(|_| NuonoError::DatabaseQuery("读取插件管理声明失败，请稍后重试".into()))?;
        state
            .db
            .mutate_table_with_policy(&table, operation, &request, &actor, policies.policy(&table))
            .await
    })
    .await;
    match result {
        Ok(Ok(result)) => ApiResponse::ok(result).into_response(),
        Ok(Err(error)) => error_response(error),
        Err(_) => error_response(NuonoError::Timeout(
            "操作结果尚未确认，请刷新数据，重试时保留原操作编号".into(),
        )),
    }
}

fn error_response(error: NuonoError) -> Response {
    error_response_for::<MutationResult>(error)
}

fn error_response_for<T: serde::Serialize>(error: NuonoError) -> Response {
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
    fn mutation_error_statuses_are_mapped() {
        assert_eq!(
            error_response(NuonoError::Conflict("changed".into())).status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            error_response(NuonoError::PermissionDenied("protected".into())).status(),
            StatusCode::FORBIDDEN
        );
    }
}
