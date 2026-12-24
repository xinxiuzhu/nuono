use crate::AppState;
use crate::api::ApiResponse;
use crate::api::input::{ApiJson as Json, ApiPath as Path};
use axum::extract::State;
use serde::Deserialize;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/", axum::routing::get(list))
        .route("/", axum::routing::post(create))
        .route("/{id}/toggle", axum::routing::post(toggle))
        .route("/{id}", axum::routing::delete(remove))
}

/// 列出框架内置调度器的通用主题推送订阅（插件级群定时推送订阅请使用 `GET /api/groups/{group_id}/subscriptions`）。
async fn list(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<nuono_runtime::service::pubsub::subscriptions::Subscription>> {
    ApiResponse::from_result(nuono_runtime::service::pubsub::subscriptions::list(&state.db).await)
}

#[derive(Deserialize)]
struct CreateBody {
    subscriber_id: String,
    topic: String,
    target_id: Option<String>,
}

async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreateBody>,
) -> crate::api::ApiReply<nuono_runtime::service::pubsub::subscriptions::Subscription> {
    match nuono_runtime::service::pubsub::subscriptions::create(
        &state.db,
        &body.subscriber_id,
        &body.topic,
        body.target_id.as_deref(),
    )
    .await
    {
        Ok(sub) => ApiResponse::ok(sub),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize)]
struct ToggleBody {
    enabled: bool,
}

async fn toggle(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ToggleBody>,
) -> crate::api::ApiReply<()> {
    match nuono_runtime::service::pubsub::subscriptions::toggle(&state.db, id, body.enabled).await {
        Ok(()) => ApiResponse::ok(()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

async fn remove(State(state): State<AppState>, Path(id): Path<i64>) -> crate::api::ApiReply<()> {
    match nuono_runtime::service::pubsub::subscriptions::remove(&state.db, id).await {
        Ok(()) => ApiResponse::ok(()),
        Err(e) => ApiResponse::from_err(&e),
    }
}
