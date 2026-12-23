use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll, ready},
};

use axum::{
    extract::{ConnectInfo, Query, Request, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures::{Sink, Stream};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self,
        handshake::derive_accept_key,
        protocol::{
            CloseFrame as TungsteniteCloseFrame, Role, WebSocketConfig,
            frame::{
                Frame,
                coding::{CloseCode, Data as OpData, OpCode},
            },
        },
    },
};
use tracing::{debug, info, warn};

use crate::{AppState, api::auth};
use nuono_runtime::auth::Capability;

/// 单片最大出站 WebSocket 负载（64 KiB）。
///
/// `tungstenite` 内部 `FrameCodec::out_buffer` 为只涨不缩的 `Vec<u8>`；
/// 若整帧发送数 MB 的 Base64 图片，每条 OneBot 连接都会长期保留峰值容量直至断开。
/// 超过此阈值的文本/二进制消息按 RFC 6455 标准拆分为 64 KiB 连续分片并逐片 flush，
/// 将单连接常驻写缓冲锁死在约 64 KiB，同时对所有 OneBot 客户端保持完全透明。
const OUTBOUND_FRAGMENT_BYTES: usize = 64 * 1024;

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

fn onebot_token<'a>(headers: &'a HeaderMap, query: &'a HashMap<String, String>) -> Option<&'a str> {
    bearer_token(headers)
        .or_else(|| query.get("access_token").map(String::as_str))
        .or_else(|| {
            headers
                .get("x-access-token")
                .and_then(|value| value.to_str().ok())
        })
}

/// handler 层鉴权判定：空 token = 放行。
///
/// OneBot WS token 是可选配置，与监听地址无关；配置后才要求客户端提供匹配 token。
fn onebot_token_is_authorized(configured: &str, provided: Option<&str>) -> bool {
    // 常数时间比较：逐字节短路比较会泄露前缀匹配长度。
    configured.is_empty()
        || provided.is_some_and(|token| {
            nuono_runtime::auth::constant_time_eq(token.as_bytes(), configured.as_bytes())
        })
}

fn header_has_token(headers: &HeaderMap, name: header::HeaderName, expected: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|part| part.trim().eq_ignore_ascii_case(expected))
}

fn onebot_ws_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    // 收紧单连接初始读写缓冲（从默认 128 KiB 降至 16 KiB），同时保留 32 MiB 消息上限以承载大图 Base64 消息。
    config.read_buffer_size = 16 * 1024;
    config.write_buffer_size = 16 * 1024;
    config.max_write_buffer_size = 32 * 1024 * 1024;
    config.max_message_size = Some(32 * 1024 * 1024);
    config.max_frame_size = Some(16 * 1024 * 1024);
    config
}

/// OneBot WebSocket 入口。认证在升级连接之前完成。
pub async fn onebot_ws_handler(
    Query(query): Query<HashMap<String, String>>,
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut request: Request,
) -> Response {
    if let Some(response) = crate::business_http::reject_unavailable(&state) {
        return response;
    }
    let Some(listener) = state.bot_instances.source.reverse_ws_listener_token() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = request.headers();
    let cfg = state.config.snapshot().await;
    let provided = onebot_token(headers, &query);
    let auth_enabled = !cfg.security.ws_token.is_empty();
    if !onebot_token_is_authorized(&cfg.security.ws_token, provided) {
        metrics::counter!("nuono_ws_auth_rejected_total", "kind" => "onebot").increment(1);
        warn!(client_ip = %addr.ip(), "拒绝未认证的 OneBot WebSocket 连接");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    if !header_has_token(headers, header::CONNECTION, "upgrade")
        || !header_has_token(headers, header::UPGRADE, "websocket")
    {
        return StatusCode::UPGRADE_REQUIRED.into_response();
    }
    if headers
        .get(header::SEC_WEBSOCKET_VERSION)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        != Some("13")
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(sec_key) = headers
        .get(header::SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(on_upgrade) = request
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
    else {
        return StatusCode::UPGRADE_REQUIRED.into_response();
    };

    let role = request
        .headers()
        .get("x-client-role")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let ip = addr.ip().to_string();
    let manager = state.manager.clone();
    // 记录当前 OneBot 网关连接所使用的 Host/Origin，使后续签发的临时媒体链接能生成该网关可访问的回源 URL
    // （OneBot 网关通常部署在另一台机器或独立容器中）。
    let base_url = nuono_runtime::core::media_links::base_from_headers(request.headers());

    if auth_enabled {
        info!(client_ip = %ip, role = %role, "收到已认证的 OneBot WebSocket 连接");
    } else {
        info!(client_ip = %ip, role = %role, "收到 OneBot WebSocket 连接（未启用鉴权）");
    }

    let accept_key = derive_accept_key(sec_key.as_bytes());
    let Ok(accept_header) = HeaderValue::from_str(&accept_key) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(error) => {
                warn!(client_ip = %ip, %error, "OneBot WebSocket 协议升级失败");
                return;
            }
        };
        let stream = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(onebot_ws_config()),
        )
        .await;
        let socket = ChunkedWsStream::new(stream, OUTBOUND_FRAGMENT_BYTES);
        tokio::select! {
            biased;
            _ = listener.cancelled() => {},
            _ = manager.handle_inbound_ws_with_base(socket, ip, base_url) => {},
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, HeaderValue::from_static("upgrade"))
        .header(header::UPGRADE, HeaderValue::from_static("websocket"))
        .header(header::SEC_WEBSOCKET_ACCEPT, accept_header)
        .body(axum::body::Body::empty())
        .expect("WebSocket 101 响应头有效")
}

/// 管理日志 WebSocket 入口。浏览器使用现有 session Cookie 完成认证。
///
/// 这里要求管理员角色：日志流是全局的，不按群或账号切分，普通用户读到的会是别人的消息内容
/// 和运行细节。该端点挂在 `/ws` 下而不是 `/api` 下，`security_middleware` 看不到它。
pub async fn log_ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !observable_session(&state, &headers).await {
        metrics::counter!("nuono_ws_auth_rejected_total", "kind" => "log_viewer").increment(1);
        // 已登录但不具备 `ViewObservability` 的客户打开日志页就会走到这里，是常规流量；
        // 记 warn 会让真正的异常被噪声淹没，所以与其它两处授权拒绝保持 info。
        info!(client_ip = %addr.ip(), "拒绝日志 WebSocket 连接：缺少可观测性能力或未登录");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let manager = state.manager.clone();
    ws.read_buffer_size(4 * 1024)
        .write_buffer_size(16 * 1024)
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            handle_log_ws(socket, manager).await;
        })
}

async fn observable_session(state: &AppState, headers: &HeaderMap) -> bool {
    let config = state.config.snapshot().await;
    if !config.security.admin_auth_enabled {
        return true;
    }
    let token = auth::extract_token_from_headers(headers);
    match token.as_deref() {
        Some(token) => auth::authenticated_with(&state.db, token, Capability::ViewObservability)
            .await
            .is_some(),
        None => false,
    }
}

/// 带 RFC 6455 自动分片的 WebSocket 流适配器：
/// 出站消息超过 `fragment_bytes` 时按零拷贝 `Bytes` 切片拆成连续帧并逐片 flush，
/// 防止 `tungstenite` 写缓冲因偶发大图消息而永久膨胀。
struct ChunkedWsStream<S> {
    inner: WebSocketStream<S>,
    pending: VecDeque<tungstenite::Message>,
    needs_flush: bool,
    fragment_bytes: usize,
}

impl<S> Unpin for ChunkedWsStream<S> {}

impl<S> ChunkedWsStream<S> {
    fn new(inner: WebSocketStream<S>, fragment_bytes: usize) -> Self {
        Self {
            inner,
            pending: VecDeque::new(),
            needs_flush: false,
            fragment_bytes: fragment_bytes.max(1024),
        }
    }
}

impl<S> ChunkedWsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_drain_pending(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), tungstenite::Error>> {
        loop {
            if self.needs_flush {
                ready!(Pin::new(&mut self.inner).poll_flush(cx))?;
                self.needs_flush = false;
            }
            if self.pending.is_empty() {
                return Poll::Ready(Ok(()));
            }
            ready!(Pin::new(&mut self.inner).poll_ready(cx))?;
            let msg = self.pending.pop_front().expect("已检查队列非空");
            Pin::new(&mut self.inner).start_send(msg)?;
            // 每写入一个分片就立刻刷出，确保底层 out_buffer 容量不会跨分片累加。
            self.needs_flush = true;
        }
    }
}

impl<S> Stream for ChunkedWsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Result<nuono_app::transport::TransportFrame, tungstenite::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match ready!(Pin::new(&mut self.inner).poll_next(cx)) {
                Some(Ok(msg)) => {
                    if let Some(frame) = from_tungstenite_message(msg) {
                        return Poll::Ready(Some(Ok(frame)));
                    }
                }
                Some(Err(err)) => return Poll::Ready(Some(Err(err))),
                None => return Poll::Ready(None),
            }
        }
    }
}

impl<S> Sink<nuono_app::transport::TransportFrame> for ChunkedWsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Error = tungstenite::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.poll_drain_pending(cx))?;
        Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(
        mut self: Pin<&mut Self>,
        frame: nuono_app::transport::TransportFrame,
    ) -> Result<(), Self::Error> {
        let fragment_bytes = self.fragment_bytes;
        enqueue_transport_frame(frame, fragment_bytes, &mut self.pending);
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.poll_drain_pending(cx))?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.poll_drain_pending(cx))?;
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

fn split_utf8_chunks(text: String, chunk_bytes: usize) -> Vec<Bytes> {
    let total = text.len();
    let mut ranges = Vec::with_capacity(total.div_ceil(chunk_bytes));
    let mut start = 0;
    while start < total {
        let mut end = (start + chunk_bytes).min(total);
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            let ch = text[start..].chars().next().expect("start < total");
            end = start + ch.len_utf8();
        }
        ranges.push((start, end));
        start = end;
    }
    let shared = Bytes::from(text);
    ranges
        .into_iter()
        .map(|(start, end)| shared.slice(start..end))
        .collect()
}

fn split_binary_chunks(data: Vec<u8>, chunk_bytes: usize) -> Vec<Bytes> {
    let total = data.len();
    let shared = Bytes::from(data);
    let mut chunks = Vec::with_capacity(total.div_ceil(chunk_bytes));
    let mut start = 0;
    while start < total {
        let end = (start + chunk_bytes).min(total);
        chunks.push(shared.slice(start..end));
        start = end;
    }
    chunks
}

fn push_fragmented_frames(
    chunks: Vec<Bytes>,
    initial_opcode: OpData,
    out: &mut VecDeque<tungstenite::Message>,
) {
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let opcode = if idx == 0 {
            OpCode::Data(initial_opcode)
        } else {
            OpCode::Data(OpData::Continue)
        };
        let is_final = idx == last_idx;
        out.push_back(tungstenite::Message::Frame(Frame::message(
            chunk, opcode, is_final,
        )));
    }
}

fn enqueue_transport_frame(
    frame: nuono_app::transport::TransportFrame,
    fragment_bytes: usize,
    out: &mut VecDeque<tungstenite::Message>,
) {
    use nuono_app::transport::TransportFrame;
    match frame {
        TransportFrame::Text(value) if value.len() > fragment_bytes => {
            push_fragmented_frames(split_utf8_chunks(value, fragment_bytes), OpData::Text, out);
        }
        TransportFrame::Text(value) => out.push_back(tungstenite::Message::Text(value.into())),
        TransportFrame::Binary(value) if value.len() > fragment_bytes => {
            push_fragmented_frames(
                split_binary_chunks(value, fragment_bytes),
                OpData::Binary,
                out,
            );
        }
        TransportFrame::Binary(value) => {
            out.push_back(tungstenite::Message::Binary(value.into()));
        }
        TransportFrame::Ping(value) => out.push_back(tungstenite::Message::Ping(value.into())),
        TransportFrame::Pong(value) => out.push_back(tungstenite::Message::Pong(value.into())),
        TransportFrame::Close(value) => {
            out.push_back(tungstenite::Message::Close(value.map(|close| {
                TungsteniteCloseFrame {
                    code: CloseCode::from(close.code),
                    reason: close.reason.into(),
                }
            })));
        }
    }
}

fn from_tungstenite_message(
    msg: tungstenite::Message,
) -> Option<nuono_app::transport::TransportFrame> {
    use nuono_app::transport::{TransportClose, TransportFrame};
    match msg {
        tungstenite::Message::Text(value) => Some(TransportFrame::Text(value.to_string())),
        tungstenite::Message::Binary(value) => Some(TransportFrame::Binary(value.to_vec())),
        tungstenite::Message::Ping(value) => Some(TransportFrame::Ping(value.to_vec())),
        tungstenite::Message::Pong(value) => Some(TransportFrame::Pong(value.to_vec())),
        tungstenite::Message::Close(value) => {
            Some(TransportFrame::Close(value.map(|close| TransportClose {
                code: close.code.into(),
                reason: close.reason.to_string(),
            })))
        }
        tungstenite::Message::Frame(_) => None,
    }
}

pub async fn handle_log_ws(
    socket: axum::extract::ws::WebSocket,
    _manager: std::sync::Arc<nuono_runtime::core::ConnectionManager>,
) {
    use futures::{StreamExt, sink::SinkExt};

    debug!("[LogViewer] WebSocket 连接已建立");

    let (mut sender, mut receiver) = socket.split();
    let mut broadcast_rx = nuono_runtime::telemetry::log_broadcast_subscribe();

    // 先订阅实时日志广播、再读取最近 200 条缓存快照：快照序列化期间产生的新日志会留在广播队列中随后下发，
    // 前端日志页会按进程内递增的日志事件 ID 自动去重。
    let entries = nuono_runtime::telemetry::get_recent_logs(200);
    debug!(count = entries.len(), "发送日志历史快照");
    let batch = serde_json::to_string(&entries).unwrap_or_default();
    if batch.is_empty()
        || sender
            .send(axum::extract::ws::Message::Text(batch.into()))
            .await
            .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            inbound = receiver.next() => {
                if inbound.is_none() {
                    break;
                }
            }
            event = broadcast_rx.recv() => match event {
                Ok(log_entry) => {
                    let Ok(msg) = serde_json::to_string(&log_entry) else {
                        continue;
                    };
                    if sender
                        .send(axum::extract::ws::Message::Text(msg.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    info!(skipped, "日志 WebSocket 丢失事件，关闭连接以触发快照重连");
                    let _ = sender
                        .send(axum::extract::ws::Message::Close(None))
                        .await;
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    debug!("[LogViewer] WebSocket 连接已关闭");
}

#[cfg(test)]
mod tests {
    use super::{
        ChunkedWsStream, OUTBOUND_FRAGMENT_BYTES, bearer_token, enqueue_transport_frame,
        onebot_token, onebot_token_is_authorized, onebot_ws_config,
    };
    use axum::http::{HeaderMap, HeaderValue, header};
    use futures::{SinkExt, StreamExt};
    use nuono_app::transport::TransportFrame;
    use std::collections::{HashMap, VecDeque};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{self, protocol::Role},
    };

    #[test]
    fn onebot_token_accepts_bearer_and_query() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer header-token"),
        );
        let query = HashMap::from([("access_token".to_string(), "query-token".to_string())]);

        assert_eq!(bearer_token(&headers), Some("header-token"));
        assert_eq!(onebot_token(&headers, &query), Some("header-token"));

        headers.remove(header::AUTHORIZATION);
        assert_eq!(onebot_token(&headers, &query), Some("query-token"));
    }

    #[test]
    fn onebot_token_auth_is_optional_when_not_configured() {
        assert!(onebot_token_is_authorized("", None));
        assert!(onebot_token_is_authorized("", Some("any-token")));
    }

    #[test]
    fn onebot_token_auth_requires_matching_token_when_configured() {
        assert!(onebot_token_is_authorized(
            "configured-token",
            Some("configured-token")
        ));
        assert!(!onebot_token_is_authorized("configured-token", None));
        assert!(!onebot_token_is_authorized(
            "configured-token",
            Some("wrong-token")
        ));
    }

    #[test]
    fn oversized_text_splits_along_utf8_boundaries_into_rfc6455_fragments() {
        let payload = "你好世界🎉".repeat(8_000);
        assert!(payload.len() > OUTBOUND_FRAGMENT_BYTES);
        let mut out = VecDeque::new();
        enqueue_transport_frame(
            TransportFrame::Text(payload.clone()),
            OUTBOUND_FRAGMENT_BYTES,
            &mut out,
        );
        assert!(out.len() > 1);
        let mut reassembled = String::new();
        for (idx, msg) in out.iter().enumerate() {
            let tungstenite::Message::Frame(frame) = msg else {
                panic!("大消息应拆分为 RFC 6455 Frame");
            };
            assert!(frame.payload().len() <= OUTBOUND_FRAGMENT_BYTES);
            assert_eq!(frame.header().is_final, idx == out.len() - 1);
            let piece = std::str::from_utf8(frame.payload()).expect("每片均为合法 UTF-8");
            reassembled.push_str(piece);
        }
        assert_eq!(reassembled, payload);
    }

    #[tokio::test]
    async fn chunked_ws_stream_roundtrips_large_utf8_message_transparently() {
        let (server_io, client_io) = tokio::io::duplex(256 * 1024);
        let server_ws =
            WebSocketStream::from_raw_socket(server_io, Role::Server, Some(onebot_ws_config()))
                .await;
        let mut client_ws =
            WebSocketStream::from_raw_socket(client_io, Role::Client, Some(onebot_ws_config()))
                .await;

        let mut server = ChunkedWsStream::new(server_ws, OUTBOUND_FRAGMENT_BYTES);
        let large_payload = format!(
            "{{\"action\":\"send_group_msg\",\"params\":{{\"image\":\"base64://{}\"}}}}",
            "A".repeat(1_500_000)
        );
        let expected = large_payload.clone();

        let send_task = tokio::spawn(async move {
            server
                .send(TransportFrame::Text(large_payload))
                .await
                .expect("分片发送应成功");
            server.close().await.expect("关闭应成功");
        });

        let received = client_ws
            .next()
            .await
            .expect("客户端应收到消息")
            .expect("消息解码应成功");
        assert_eq!(received, tungstenite::Message::Text(expected.into()));
        send_task.await.unwrap();
    }
}
