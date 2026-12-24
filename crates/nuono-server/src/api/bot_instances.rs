use crate::api::input::{ApiJson as Json, ApiPath as Path};
use axum::extract::State;

use crate::{
    AppState,
    api::ApiResponse,
    bot_instances::{
        BotInstanceTypeInfo, BotInstanceView, CreateBotInstanceRequest, UpdateBotInstanceRequest,
    },
};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/bot-instance-types", axum::routing::get(list_types))
        .route(
            "/bot-instances",
            axum::routing::get(list_instances).post(create_instance),
        )
        .route(
            "/bot-instances/{id}",
            axum::routing::get(get_instance)
                .patch(update_instance)
                .delete(delete_instance),
        )
        .route(
            "/bot-instances/{id}/start",
            axum::routing::post(start_instance),
        )
        .route(
            "/bot-instances/{id}/stop",
            axum::routing::post(stop_instance),
        )
        .route(
            "/bot-instances/{id}/restart",
            axum::routing::post(restart_instance),
        )
}

async fn list_types() -> crate::api::ApiReply<Vec<BotInstanceTypeInfo>> {
    ApiResponse::ok(crate::bot_instances::BotInstanceRuntimeManager::instance_types())
}

async fn list_instances(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<BotInstanceView>> {
    match state.bot_instances.list().await {
        Ok(instances) => ApiResponse::ok(instances),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn get_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.get(&id).await {
        Ok(Some(instance)) => ApiResponse::ok(instance),
        Ok(None) => ApiResponse::not_found(format!("Bot 实例 {id} 不存在")),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn create_instance(
    State(state): State<AppState>,
    Json(request): Json<CreateBotInstanceRequest>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.create(request).await {
        Ok(instance) => ApiResponse::ok(instance),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn update_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateBotInstanceRequest>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.update(&id, request).await {
        Ok(instance) => ApiResponse::ok(instance),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn start_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.start(&id).await {
        Ok(instance) => ApiResponse::ok(instance),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn stop_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.stop(&id).await {
        Ok(instance) => ApiResponse::ok(instance),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn restart_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<BotInstanceView> {
    match state.bot_instances.restart(&id).await {
        Ok(instance) => ApiResponse::ok(instance),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn delete_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<String> {
    match state.bot_instances.delete(&id).await {
        Ok(()) => ApiResponse::ok(id),
        Err(error) => ApiResponse::from_err(&error),
    }
}
