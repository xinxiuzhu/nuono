use crate::api::input::ApiJson as Json;

use serde::Deserialize;

use crate::AppState;
use crate::api::ApiResponse;

#[derive(Debug, Deserialize)]
pub struct CreateAdapterRequest {
    pub id: String,
    pub adapter_type: String,
    pub config: serde_json::Value,
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/adapters", axum::routing::get(list_adapters))
        .route("/adapters", axum::routing::post(create_adapter))
        .route("/adapters/{id}/start", axum::routing::post(start_adapter))
        .route("/adapters/{id}/stop", axum::routing::post(stop_adapter))
        .route("/adapters/{id}", axum::routing::delete(delete_adapter))
}

async fn list_adapters(
    state: axum::extract::State<AppState>,
) -> crate::api::ApiReply<Vec<nuono_app::adapter::AdapterInfo>> {
    let adapters = state.adapter_manager.get_all().await;
    ApiResponse::ok(adapters)
}

async fn create_adapter(
    state: axum::extract::State<AppState>,
    Json(req): Json<CreateAdapterRequest>,
) -> crate::api::ApiReply<String> {
    match state
        .bot_instances
        .create(crate::bot_instances::CreateBotInstanceRequest {
            name: req.id,
            adapter_type: req.adapter_type,
            enabled: true,
            config: req.config,
            ..Default::default()
        })
        .await
    {
        Ok(instance) => ApiResponse::ok(instance.id),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn start_adapter(
    state: axum::extract::State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<String>,
) -> crate::api::ApiReply<String> {
    match state.bot_instances.start(&id).await {
        Ok(_) => ApiResponse::ok(format!("Adapter {} started", id)),
        Err(e) => ApiResponse::from_err(&e),
    }
}

async fn stop_adapter(
    state: axum::extract::State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<String>,
) -> crate::api::ApiReply<String> {
    match state.bot_instances.stop(&id).await {
        Ok(_) => ApiResponse::ok(format!("Adapter {} stopped", id)),
        Err(e) => ApiResponse::from_err(&e),
    }
}

async fn delete_adapter(
    state: axum::extract::State<AppState>,
    crate::api::input::ApiPath(id): crate::api::input::ApiPath<String>,
) -> crate::api::ApiReply<String> {
    match state.bot_instances.delete(&id).await {
        Ok(_) => ApiResponse::ok(format!("Adapter {} removed", id)),
        Err(e) => ApiResponse::from_err(&e),
    }
}
