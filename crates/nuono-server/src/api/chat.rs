//! 账号级网页对话接口：复用与沙盒测试模式相同的指令、插件及 AI 处理管线。
use axum::{
    extract::{DefaultBodyLimit, State},
    http::header::CACHE_CONTROL,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use nuono_runtime::{
    auth::Capability,
    error::{NuonoError, Result},
    service::assistant::AssistantStreamEvent,
};
use serde::Deserialize;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    ApiReply, ApiResponse,
    input::{ApiCaller, ApiJson, ApiMultipart, ApiPath, ApiQuery},
};
use crate::{
    AppState,
    sandbox::{
        MAX_UPLOAD_IMAGE_BYTES, MessageReceipt, SendMessage, SessionSnapshot, SessionStreamEvent,
        UploadedChatMedia,
    },
};

/// 网页对话图片上传接口请求体上限（4 MiB 原图 + multipart 表单头余量）。
const MAX_UPLOAD_REQUEST_BYTES: usize = 6 * 1024 * 1024;

/// 会话身份完全由当前已认证的登录账号派生，不接受客户端自报身份。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct OpenConversation {}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    after: u64,
}

fn owner(caller: &nuono_runtime::auth::CallerIdentity) -> Result<i64> {
    if caller.has(Capability::ManageOwnAccount) {
        Ok(caller.user_id)
    } else {
        Err(NuonoError::PermissionDenied(
            "当前账号无法使用网页对话".into(),
        ))
    }
}

/// 打开当前登录账号的网页对话会话（走完整插件指令 + AI 管线，支持在网页端直接调用业务插件）。
#[utoipa::path(post, path="/sessions", operation_id="chat_open_session", tag="chat",
    request_body=OpenConversation, responses((status=200, body=ApiResponse<SessionSnapshot>)))]
async fn open(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiJson(_request): ApiJson<OpenConversation>,
) -> ApiReply<SessionSnapshot> {
    let id = match owner(&caller) {
        Ok(id) => id,
        Err(error) => return ApiResponse::from_err(&error),
    };
    match state.sandbox.existing_conversation(id) {
        Ok(Some(snapshot)) => return ApiResponse::ok(snapshot),
        Ok(None) => {}
        Err(error) => return ApiResponse::from_err(&error),
    }
    let seed = load_conversation_seed(&state, id).await;
    ApiResponse::from_result(
        state
            .sandbox
            .conversation_with_seed(id, &caller.username, seed),
    )
}

/// 首次创建或重建网页私聊会话时，从当前角色卡的持久化对话轮次回填跨端历史。
async fn load_conversation_seed(state: &AppState, account_id: i64) -> Vec<(String, String)> {
    if !state.db.is_ai_module_installed().await.unwrap_or(false) {
        return Vec::new();
    }
    let Ok(turns) = state.db.assistant_turns(account_id).await else {
        return Vec::new();
    };
    let mut seed = Vec::with_capacity(turns.len() * 2);
    for turn in turns {
        if turn.control {
            continue;
        }
        seed.push(("incoming".to_owned(), turn.text));
        if let Some(failure) = turn.failure {
            seed.push(("outgoing".to_owned(), failure.message().to_owned()));
        } else if let Some(reply) = turn.reply {
            seed.push(("outgoing".to_owned(), reply));
        }
    }
    seed
}

#[utoipa::path(get, path="/sessions/{id}", operation_id="chat_read_session", tag="chat",
    params(("id"=String,Path),("after"=Option<u64>,Query)),
    responses((status=200, body=ApiResponse<SessionSnapshot>)))]
async fn read(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<HistoryQuery>,
) -> ApiReply<SessionSnapshot> {
    ApiResponse::from_result(owner(&caller).and_then(|owner| {
        state.sandbox.require_conversation(owner, &id)?;
        state.sandbox.snapshot(owner, &id, query.after)
    }))
}

#[utoipa::path(post, path="/sessions/{id}/messages", operation_id="chat_send_message", tag="chat",
    params(("id"=String,Path)), request_body=SendMessage,
    responses((status=200, body=ApiResponse<MessageReceipt>)))]
async fn send(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
    ApiJson(message): ApiJson<SendMessage>,
) -> ApiReply<MessageReceipt> {
    ApiResponse::from_result(owner(&caller).and_then(|owner| {
        state.sandbox.require_conversation(owner, &id)?;
        state.sandbox.send(owner, &id, message)
    }))
}

#[utoipa::path(delete, path="/sessions/{id}", operation_id="chat_close_session", tag="chat",
    params(("id"=String,Path)), responses((status=200, body=ApiResponse<bool>)))]
async fn close(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
) -> ApiReply<bool> {
    ApiResponse::from_result(
        owner(&caller).and_then(|owner| state.sandbox.close_conversation(owner, &id)),
    )
}

#[utoipa::path(post, path="/sessions/{id}/media", operation_id="chat_upload_media", tag="chat",
    params(("id"=String,Path)),
    request_body(content = crate::api::docs::ImageUpload, content_type = "multipart/form-data"),
    responses((status=200, body=ApiResponse<UploadedChatMedia>)))]
async fn upload_media(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
    ApiMultipart(mut multipart): ApiMultipart,
) -> ApiReply<UploadedChatMedia> {
    let owner = match owner(&caller) {
        Ok(owner) => owner,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) = state.sandbox.require_conversation(owner, &id) {
        return ApiResponse::from_err(&error);
    }
    let mut bytes = Vec::new();
    let mut file_name: Option<String> = None;
    let mut found = false;
    loop {
        match multipart.next_field().await {
            Ok(Some(mut field)) => {
                if field.name() != Some("file") {
                    continue;
                }
                found = true;
                file_name = field.file_name().map(str::to_owned);
                while let Some(chunk) = match field.chunk().await {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        return ApiResponse::from_err(&NuonoError::Validation(
                            "读取上传图片失败，请重试".into(),
                        ));
                    }
                } {
                    if bytes.len().saturating_add(chunk.len()) > MAX_UPLOAD_IMAGE_BYTES {
                        return ApiResponse::from_err(&NuonoError::Validation(
                            "单张图片不能超过 4 MiB".into(),
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                break;
            }
            Ok(None) => break,
            Err(_) => {
                return ApiResponse::from_err(&NuonoError::Validation(
                    "上传表单格式无效，请重新选择图片".into(),
                ));
            }
        }
    }
    if !found {
        return ApiResponse::from_err(&NuonoError::Validation("缺少 file 图片字段".into()));
    }
    ApiResponse::from_result(
        state
            .sandbox
            .upload_image(owner, &id, bytes, file_name.as_deref()),
    )
}

#[utoipa::path(get, path="/sessions/{id}/media/{media_id}", operation_id="chat_read_media", tag="chat",
    params(("id"=String,Path),("media_id"=String,Path)), responses((status=200, content_type="application/octet-stream")))]
async fn media(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath((id, media_id)): ApiPath<(String, String)>,
) -> Response {
    super::sandbox::media_response(owner(&caller).and_then(|owner| {
        state.sandbox.require_conversation(owner, &id)?;
        state.sandbox.media(owner, &id, &media_id)
    }))
}

#[utoipa::path(get, path="/sessions/{id}/events", operation_id="chat_stream_session", tag="chat",
    params(("id"=String,Path),("after"=Option<u64>,Query)),
    responses((status=200, content_type="text/event-stream", description="网页对话实时 SSE 流，推送会话消息、流式草稿与工具进度")))]
async fn events(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
    ApiQuery(query): ApiQuery<HistoryQuery>,
) -> Response {
    let owner = match owner(&caller) {
        Ok(owner) => owner,
        Err(error) => return ApiResponse::<()>::from_err(&error).into_response(),
    };
    if let Err(error) = state.sandbox.require_conversation(owner, &id) {
        return ApiResponse::<()>::from_err(&error).into_response();
    }
    let (snapshot, mut session_rx) = match state.sandbox.subscribe(owner, &id, query.after) {
        Ok(pair) => pair,
        Err(error) => return ApiResponse::<()>::from_err(&error).into_response(),
    };
    let mut assistant_rx = state.manager.event_kernel.assistant.subscribe_stream(owner);
    let sandbox = state.sandbox;
    let session_id = id;
    let (tx, rx) =
        tokio::sync::mpsc::channel::<std::result::Result<Event, std::convert::Infallible>>(64);
    tokio::spawn(async move {
        if let Ok(payload) = serde_json::to_string(&snapshot)
            && tx
                .send(Ok(Event::default().event("snapshot").data(payload)))
                .await
                .is_err()
        {
            return;
        }
        let mut assistant_open = true;
        loop {
            tokio::select! {
                biased;
                session_event = session_rx.recv() => match session_event {
                    Ok(SessionStreamEvent::Message { message, processing, cursor }) => {
                        let payload = serde_json::json!({
                            "message": message,
                            "processing": processing,
                            "cursor": cursor,
                        })
                        .to_string();
                        if tx.send(Ok(Event::default().event("message").data(payload))).await.is_err() {
                            break;
                        }
                    }
                    Ok(SessionStreamEvent::Status { processing, cursor }) => {
                        let payload = serde_json::json!({
                            "processing": processing,
                            "cursor": cursor,
                        })
                        .to_string();
                        if tx.send(Ok(Event::default().event("status").data(payload))).await.is_err() {
                            break;
                        }
                    }
                    Ok(SessionStreamEvent::Closed) | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Ok(fresh) = sandbox.snapshot(owner, &session_id, 0)
                            && let Ok(payload) = serde_json::to_string(&fresh)
                            && tx.send(Ok(Event::default().event("snapshot").data(payload))).await.is_err()
                        {
                            break;
                        }
                    }
                },
                assistant_event = assistant_rx.recv(), if assistant_open => match assistant_event {
                    Ok(AssistantStreamEvent::Draft { turn_id, content, active_tools }) => {
                        let payload = serde_json::json!({
                            "turn_id": turn_id,
                            "content": content,
                            "active_tools": active_tools,
                        })
                        .to_string();
                        if tx.send(Ok(Event::default().event("draft").data(payload))).await.is_err() {
                            break;
                        }
                    }
                    Ok(AssistantStreamEvent::Done { turn_id }) => {
                        let payload = serde_json::json!({ "turn_id": turn_id }).to_string();
                        if tx.send(Ok(Event::default().event("draft_done").data(payload))).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        assistant_open = false;
                    }
                },
            }
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    });
    (
        [(CACHE_CONTROL, "no-store")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

#[utoipa::path(post, path="/sessions/{id}/stop", operation_id="chat_stop_generation", tag="chat",
    params(("id"=String,Path)), responses((status=200, body=ApiResponse<bool>)))]
async fn stop(
    State(state): State<AppState>,
    ApiCaller(caller): ApiCaller,
    ApiPath(id): ApiPath<String>,
) -> ApiReply<bool> {
    let owner = match owner(&caller) {
        Ok(owner) => owner,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) = state.sandbox.require_conversation(owner, &id) {
        return ApiResponse::from_err(&error);
    }
    ApiResponse::from_result(
        state
            .manager
            .event_kernel
            .assistant
            .cancel_active(owner)
            .await,
    )
}

pub(super) fn router() -> OpenApiRouter<AppState> {
    let upload_router = OpenApiRouter::new()
        .routes(routes!(upload_media))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES));
    OpenApiRouter::new()
        .routes(routes!(open))
        .routes(routes!(read))
        .routes(routes!(send))
        .routes(routes!(close))
        .merge(upload_router)
        .routes(routes!(media))
        .routes(routes!(events))
        .routes(routes!(stop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn account_chat_cannot_select_a_test_identity() {
        for body in [
            serde_json::json!({"owner": 9}),
            serde_json::json!({"test_mode": true}),
            serde_json::json!({"user_id": 9}),
            serde_json::json!({"group_role": "owner"}),
            serde_json::json!({"message_type": "group"}),
        ] {
            assert!(serde_json::from_value::<OpenConversation>(body).is_err());
        }
        assert!(serde_json::from_value::<OpenConversation>(serde_json::json!({})).is_ok());
    }

    #[test]
    fn only_registered_chat_operations_are_account_accessible() {
        let (_, spec) = router().split_for_parts();
        assert_eq!(spec.paths.paths.len(), 7);
        for (method, path) in [
            (Method::POST, "/api/chat/sessions"),
            (Method::GET, "/api/chat/sessions/a"),
            (Method::DELETE, "/api/chat/sessions/a"),
            (Method::POST, "/api/chat/sessions/a/messages"),
            (Method::POST, "/api/chat/sessions/a/media"),
            (Method::GET, "/api/chat/sessions/a/media/b"),
            (Method::GET, "/api/chat/sessions/a/events"),
            (Method::POST, "/api/chat/sessions/a/stop"),
        ] {
            assert_eq!(
                crate::middleware::route_capability(&method, path),
                Capability::ManageOwnAccount
            );
            assert!(!crate::middleware::is_public_api_request(&method, path));
        }
        for path in [
            "/api/sandbox/sessions",
            "/api/chat/sessions/a/test",
            "/api/chat/sessions/a/messages/extra",
            "/api/chat/sessions/",
        ] {
            assert_eq!(
                crate::middleware::route_capability(&Method::POST, path),
                Capability::ManageRuntime
            );
        }
    }
}
