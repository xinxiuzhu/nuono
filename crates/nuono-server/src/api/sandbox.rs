use crate::api::input::{ApiJson as Json, ApiPath as Path, ApiQuery as Query};
use axum::{
    Extension,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use nuono_runtime::auth::{CallerIdentity, Capability};
use nuono_runtime::error::{NuonoError, Result};
use serde::Deserialize;

use super::{ApiReply, ApiResponse};
use crate::{
    AppState,
    sandbox::{CreateSession, MessageReceipt, SendMessage, SessionSnapshot},
};

async fn owner(state: &AppState, caller: Option<Extension<CallerIdentity>>) -> Result<i64> {
    session_owner(
        caller.as_ref().map(|Extension(caller)| caller),
        state.config.snapshot().await.security.admin_auth_enabled,
    )
}

fn session_owner(caller: Option<&CallerIdentity>, admin_auth_enabled: bool) -> Result<i64> {
    match caller {
        Some(caller) if caller.has(Capability::ManageRuntime) => Ok(caller.user_id),
        Some(_) => Err(NuonoError::PermissionDenied(
            "只有管理员可以使用测试对话".into(),
        )),
        // 遵循本机显式关闭管理员认证（admin_auth_enabled = false）时的免登录放行约定。
        None if !admin_auth_enabled => Ok(0),
        None => Err(NuonoError::Unauthorized("测试对话需要管理员登录".into())),
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    after: u64,
}

/// 管理员消息模拟沙盒：创建虚拟群聊/私聊会话以调试插件指令、按钮交互与事件管线。
async fn create_session(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(request): Json<CreateSession>,
) -> ApiReply<SessionSnapshot> {
    let result = match owner(&state, caller).await {
        Ok(owner) => state.sandbox.create(owner, request),
        Err(error) => Err(error),
    };
    match result {
        Ok(snapshot) => ApiResponse::ok(snapshot),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn get_session(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> ApiReply<SessionSnapshot> {
    let result = match owner(&state, caller).await {
        Ok(owner) => state.sandbox.snapshot(owner, &id, query.after),
        Err(error) => Err(error),
    };
    match result {
        Ok(snapshot) => ApiResponse::ok(snapshot),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn send_message(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
    Json(request): Json<SendMessage>,
) -> ApiReply<MessageReceipt> {
    let result = match owner(&state, caller).await {
        Ok(owner) => state.sandbox.send(owner, &id, request),
        Err(error) => Err(error),
    };
    match result {
        Ok(receipt) => ApiResponse::ok(receipt),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn close_session(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path(id): Path<String>,
) -> ApiReply<bool> {
    let result = match owner(&state, caller).await {
        Ok(owner) => state.sandbox.delete(owner, &id),
        Err(error) => Err(error),
    };
    match result {
        Ok(closed) => ApiResponse::ok(closed),
        Err(error) => ApiResponse::from_err(&error),
    }
}

async fn get_media(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Path((session_id, media_id)): Path<(String, String)>,
) -> Response {
    let result = match owner(&state, caller).await {
        Ok(owner) => state.sandbox.media(owner, &session_id, &media_id),
        Err(error) => Err(error),
    };
    media_response(result)
}

pub(super) fn media_response(result: Result<crate::sandbox::CapturedMedia>) -> Response {
    match result {
        Ok(media) => {
            let disposition = format!(
                "{}; filename*=UTF-8''{}",
                if media.inline { "inline" } else { "attachment" },
                urlencoding::encode(&media.file_name)
            );
            (
                [
                    (header::CONTENT_TYPE, media.content_type),
                    (header::CONTENT_DISPOSITION, disposition),
                    (header::CACHE_CONTROL, "no-store".into()),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
                ],
                media.bytes.to_vec(),
            )
                .into_response()
        }
        Err(error @ (NuonoError::PermissionDenied(_) | NuonoError::Unauthorized(_))) => {
            ApiResponse::<()>::from_err(&error).into_response()
        }
        Err(error) => (StatusCode::NOT_FOUND, ApiResponse::<()>::from_err(&error)).into_response(),
    }
}

pub(super) fn router() -> axum::Router<AppState> {
    // 每次 `routes!` 调用都会把一组方法合并到同一个 MethodRouter，
    // 因此不同路径的 handler 必须分开调用 `.routes(...)` 注册。
    axum::Router::new()
        .route("/sessions", axum::routing::post(create_session))
        .route("/sessions/{session_id}", axum::routing::get(get_session))
        .route(
            "/sessions/{session_id}/messages",
            axum::routing::post(send_message),
        )
        .route(
            "/sessions/{session_id}",
            axum::routing::delete(close_session),
        )
        .route(
            "/sessions/{session_id}/media/{media_id}",
            axum::routing::get(get_media),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_runtime::auth::Role;

    #[test]
    fn sandbox_http_routes_construct_without_method_conflicts() {
        // 构造与生产启动完全一致的 API 路由树（无需初始化宿主状态、数据库连接或插件）。
        let _ = crate::api::router();
        let _ = router();
    }

    #[test]
    fn sandbox_uses_real_staff_ownership_and_the_explicit_local_auth_switch() {
        let admin = CallerIdentity::new(7, "admin", Role::Admin);
        let user = CallerIdentity::new(9, "user", Role::User);
        assert_eq!(session_owner(Some(&admin), true).unwrap(), 7);
        assert!(session_owner(Some(&user), true).is_err());
        assert!(session_owner(Some(&user), false).is_err());
        assert!(session_owner(None, true).is_err());
        assert_eq!(session_owner(None, false).unwrap(), 0);
        for (method, path) in [
            (axum::http::Method::POST, "/api/sandbox/sessions"),
            (
                axum::http::Method::POST,
                "/api/sandbox/sessions/id/messages",
            ),
            (axum::http::Method::GET, "/api/sandbox/sessions/id/media/id"),
            (axum::http::Method::DELETE, "/api/sandbox/sessions/id"),
        ] {
            assert_eq!(
                crate::middleware::route_capability(&method, path),
                Capability::ManageRuntime
            );
            assert!(!crate::middleware::is_public_api_request(&method, path));
        }
    }
}
