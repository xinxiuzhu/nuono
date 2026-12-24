//! 扫码会话沿用实例管理权限、CSRF 校验和当前管理员身份。
use crate::{
    AppState,
    api::{
        ApiResponse,
        input::{ApiJson as Json, ApiPath as Path},
    },
    bot_instances::{BotInstanceView, CreateBotInstanceRequest},
    bot_qr_login::QrLoginView,
    middleware::CallerIdentity,
};
use axum::{Extension, extract::State};
use nuono_runtime::{
    auth::Capability,
    error::{NuonoError, Result},
};

pub(super) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/bot-instance-types/{adapter}/qr-login",
            axum::routing::post(start),
        )
        .route(
            "/bot-instance-qr-logins/{id}/poll",
            axum::routing::post(poll),
        )
        .route(
            "/bot-instance-qr-logins/{id}",
            axum::routing::delete(cancel),
        )
        .route(
            "/bot-instance-qr-logins/{id}/complete",
            axum::routing::post(complete),
        )
}

async fn owner(state: &AppState, caller: Option<Extension<CallerIdentity>>) -> Result<i64> {
    match caller {
        Some(caller) if caller.has(Capability::ManageRuntime) => Ok(caller.user_id),
        None if !state.config.snapshot().await.security.admin_auth_enabled => Ok(0),
        _ => Err(NuonoError::Unauthorized("需要机器人管理权限".into())),
    }
}

async fn start(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(adapter): Path<String>,
) -> crate::api::ApiReply<QrLoginView> {
    let result = async {
        let owner = owner(&state, caller).await?;
        ensure_business(&state)?;
        let provider = nuono_adapter::running()
            .get(&adapter)
            .ok_or_else(|| NuonoError::NotFound("适配器未安装".into()))?;
        state.bot_instances.qr_logins.start(owner, provider).await
    }
    .await;
    match result {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn poll(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<QrLoginView> {
    let result = async {
        ensure_business(&state)?;
        state
            .bot_instances
            .qr_logins
            .poll(owner(&state, caller).await?, &id)
            .await
    }
    .await;
    match result {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn cancel(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
) -> crate::api::ApiReply<String> {
    let result = async {
        state
            .bot_instances
            .qr_logins
            .cancel(owner(&state, caller).await?, &id)
            .await
    }
    .await;
    match result {
        Ok(()) => ApiResponse::ok(id),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn complete(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
    Json(request): Json<CreateBotInstanceRequest>,
) -> crate::api::ApiReply<BotInstanceView> {
    let result = async {
        state
            .bot_instances
            .qr_logins
            .complete(
                owner(&state, caller).await?,
                &id,
                request,
                state.bot_instances.clone(),
            )
            .await
    }
    .await;
    match result {
        Ok(view) => ApiResponse::ok(view),
        Err(error) => ApiResponse::from_err(&error),
    }
}

fn ensure_business(state: &AppState) -> Result<()> {
    if state.manager.business_is_running() {
        Ok(())
    } else {
        Err(NuonoError::Conflict(
            "业务尚未启动，请先完成管理员设置".into(),
        ))
    }
}
