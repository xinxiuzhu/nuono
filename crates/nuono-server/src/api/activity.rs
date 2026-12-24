use crate::api::input::ApiQuery as Query;
use crate::{
    AppState,
    api::{ApiReply, ApiResponse},
};
use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, header},
};
use nuono_runtime::NuonoError;
use nuono_runtime::service::stats::{ActivityFilter, ActivityReport};

pub async fn statistics(
    State(state): State<AppState>,
    Query(filter): Query<ActivityFilter>,
) -> (HeaderMap, ApiReply<ActivityReport>) {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        state.db.activity_report(filter),
    )
    .await
    {
        Ok(Ok(report)) => ApiResponse::ok(report),
        Ok(Err(error)) => ApiResponse::from_err(&error),
        Err(_) => ApiResponse::from_err(&NuonoError::Timeout("统计查询超时，请缩小范围".into())),
    };
    (headers, response)
}
