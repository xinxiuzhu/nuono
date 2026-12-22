//! 插件事件响应、Web 路由/请求/响应模型与事件过滤器。

use serde_json::Value;

impl PluginResponse {
    /// 按入站事件的目标上下文构造跨平台回复动作，原样保留数字或字符串形式的原生 ID。
    fn reply_with_segments(event: &Value, message: Value) -> Self {
        let valid_id = |value: &Value| {
            value.is_number() || value.as_str().is_some_and(|v| !v.trim().is_empty())
        };
        let uid = event
            .get("user_id")
            .filter(|v| valid_id(v))
            .cloned()
            .unwrap_or(Value::Null);
        let gid = event.get("group_id").filter(|v| valid_id(v));
        let channel = event.get("channel_id").filter(|v| valid_id(v));
        let mut params = serde_json::json!({ "message": message });
        if let Some(channel) =
            channel.filter(|_| event.get("message_type").and_then(Value::as_str) == Some("channel"))
        {
            params["message_type"] = serde_json::json!("channel");
            params["channel_id"] = channel.clone();
            if let Some(guild) = event.get("guild_id").or(gid) {
                params["guild_id"] = guild.clone();
            }
        } else if let Some(group) = gid {
            params["message_type"] = serde_json::json!("group");
            params["group_id"] = group.clone();
        } else {
            params["message_type"] = serde_json::json!("private");
            params["user_id"] = uid;
        }
        if let Some(channel) = channel {
            params["channel_id"] = channel.clone();
        }

        Self::Reply(serde_json::json!({
            "action": "send_msg",
            "params": params,
        }))
    }

    /// 提取事件中的原生身份字符串（兼容整数与非空字符串 ID）。
    fn event_identity_string(event: &Value, key: &str) -> Option<String> {
        match event.get(key)? {
            Value::String(value) if !value.trim().is_empty() => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        }
    }

    /// 回复纯文本消息 — 自动识别群聊/频道/私聊。
    pub fn text(event: &Value, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self::reply_with_segments(
            event,
            serde_json::json!([{ "type": "text", "data": { "text": msg } }]),
        )
    }

    /// 只回复群消息（传入 group_id 和文本）
    pub fn group_text(group_id: i64, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self::Reply(serde_json::json!({
            "action": "send_msg",
            "params": {
                "message_type": "group",
                "group_id": group_id,
                "message": [{ "type": "text", "data": { "text": msg } }]
            }
        }))
    }

    /// 只回复私聊消息（传入 user_id 和文本）
    pub fn private_text(user_id: i64, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self::Reply(serde_json::json!({
            "action": "send_msg",
            "params": {
                "message_type": "private",
                "user_id": user_id,
                "message": [{ "type": "text", "data": { "text": msg } }]
            }
        }))
    }

    /// 回复 @某人 + 文本（群聊或频道生效，私聊及缺少发言人 ID 时自动降级为普通文本）。
    pub fn at_text(event: &Value, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        let in_group_or_channel = Self::event_identity_string(event, "group_id").is_some()
            || (event.get("message_type").and_then(Value::as_str) == Some("channel")
                && Self::event_identity_string(event, "channel_id").is_some());
        let Some(uid) = in_group_or_channel
            .then(|| Self::event_identity_string(event, "user_id"))
            .flatten()
        else {
            return Self::text(event, msg);
        };
        Self::reply_with_segments(
            event,
            serde_json::json!([
                { "type": "at", "data": { "qq": uid } },
                { "type": "text", "data": { "text": format!(" {msg}") } }
            ]),
        )
    }

    /// 发送图片（传入图片 URL 或 base64://...），原样保留跨平台字符串与数字会话 ID。
    pub fn image(event: &Value, file_url: impl Into<String>) -> Self {
        let file_url = file_url.into();
        Self::reply_with_segments(
            event,
            serde_json::json!([{ "type": "image", "data": { "file": file_url } }]),
        )
    }

    /// 发送原始平台 action JSON（用于特殊 API 调用如 set_group_ban 等）
    pub fn action(action: &str, params: Value) -> Self {
        Self::Reply(serde_json::json!({
            "action": action,
            "params": params,
        }))
    }
}

/// 插件对单次事件处理的控制流决定。
///
/// `Continue` 允许后续插件或触发器继续处理，`Stop` 仅阻断后续链路，`Reply` 在回复后
/// 阻断。`WaitReply` 还会登记一个按 `session_id` 匹配的一次性等待；同一会话的新登记
/// 可能覆盖旧等待，超时后的清理由等待管理器负责。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "data")]
#[non_exhaustive]
pub enum PluginResponse {
    Continue,
    Stop,
    Reply(Value),
    WaitReply {
        reply_message: Value,
        session_id: String,
        timeout_secs: u32,
        callback_id: String,
        plugin_name: String,
        event_context: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum PluginWebAccessPolicy {
    /// 公开回调接口；插件必须自行校验请求签名或敏感载荷。
    Public,
    /// 要求已登录的 Web 控制台会话。
    Authenticated,
    /// 要求具备 `Capability::ManageRuntime` 权限的管理员会话。
    ManageRuntime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginWebRoute {
    pub method: http::Method,
    pub path: String,
    pub policy: PluginWebAccessPolicy,
    /// 请求体最大字节数，由宿主在读取缓冲请求体前强制拦截。
    /// 默认为 2 MiB；允许声明的范围为 1 字节至 32 MiB。
    pub max_body_bytes: usize,
}

impl PluginWebRoute {
    pub fn new(
        method: http::Method,
        path: impl Into<String>,
        policy: PluginWebAccessPolicy,
    ) -> Self {
        Self {
            method,
            path: path.into(),
            policy,
            max_body_bytes: 2 * 1024 * 1024,
        }
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginWebUser {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub user_id: i64,
    pub username: String,
    pub role: String,
}

impl PluginWebUser {
    /// 将持久化角色字符串解析为强类型 [`crate::web::Role`]。
    pub fn role_enum(&self) -> crate::web::Role {
        crate::web::Role::from_db_value(&self.role)
    }

    /// 当前用户角色是否具备指定框架内置能力或插件扩展能力。
    ///
    /// 未知或非法的角色字符串一律返回 `false`，避免隐式降级绕过权限检查。
    pub fn has_capability(&self, capability: &str) -> bool {
        let Some(role) = crate::web::Role::parse(&self.role) else {
            return false;
        };
        role.capabilities()
            .iter()
            .any(|cap| cap.as_str() == capability)
            || nuono_app::auth::has_extension_capability(role, capability)
    }

    /// 要求当前用户具备指定框架内置能力或插件扩展能力，否则返回 [`crate::NuonoError::PermissionDenied`]。
    pub fn require_capability(&self, capability: &str) -> crate::NuonoResult<()> {
        if self.has_capability(capability) {
            Ok(())
        } else {
            Err(crate::NuonoError::PermissionDenied(format!(
                "缺少所需权限: {capability}"
            )))
        }
    }
}

pub struct PluginWebRequest {
    pub method: http::Method,
    pub path: String,
    pub query: String,
    pub headers: http::HeaderMap,
    pub body: Vec<u8>,
    pub user: Option<PluginWebUser>,
}

impl std::fmt::Debug for PluginWebRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginWebRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("has_query", &!self.query.is_empty())
            .field("header_count", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .field("has_user", &self.user.is_some())
            .finish()
    }
}

impl PluginWebRequest {
    /// 构造一个基础插件 Web 请求（便于测试与构造器链式调用）。
    pub fn new(method: http::Method, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            query: String::new(),
            headers: http::HeaderMap::new(),
            body: Vec::new(),
            user: None,
        }
    }

    pub fn with_query(mut self, query: impl Into<String>) -> Self {
        self.query = query.into();
        self
    }

    pub fn with_headers(mut self, headers: http::HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    pub fn with_json_body(mut self, value: &impl serde::Serialize) -> crate::NuonoResult<Self> {
        self.body = serde_json::to_vec(value)?;
        Ok(self)
    }

    pub fn with_user(mut self, user: Option<PluginWebUser>) -> Self {
        self.user = user;
        self
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "data")]
#[non_exhaustive]
pub enum PluginWebResponse {
    Html(String),
    Json(Value),
    Raw {
        content_type: String,
        body: Vec<u8>,
    },
    /// 自定义完整 HTTP 响应。宿主会校验状态码与响应头格式，并拒绝传输层/分帧相关的响应头（如 `Content-Length`）。
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    Status(u16, String),
    Redirect(String),
    NotFound,
}

impl std::fmt::Debug for PluginWebResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Html(html) => f.debug_struct("Html").field("bytes", &html.len()).finish(),
            Self::Json(_) => f.debug_struct("Json").finish_non_exhaustive(),
            Self::Raw { content_type, body } => f
                .debug_struct("Raw")
                .field("content_type", content_type)
                .field("bytes", &body.len())
                .finish(),
            Self::Http {
                status,
                headers,
                body,
            } => f
                .debug_struct("Http")
                .field("status", status)
                .field("header_count", &headers.len())
                .field("bytes", &body.len())
                .finish(),
            Self::Status(code, _) => f
                .debug_struct("Status")
                .field("code", code)
                .finish_non_exhaustive(),
            Self::Redirect(_) => f.debug_struct("Redirect").finish_non_exhaustive(),
            Self::NotFound => f.write_str("NotFound"),
        }
    }
}

impl PluginWebResponse {
    pub fn not_found() -> Self {
        PluginWebResponse::NotFound
    }
}

/// 插件声明自己关心的入站事件类别。
///
/// 宿主在派发前按此过滤：未声明类别的事件根本不会进入 `on_event`，插件无需再写
/// `if event.post_type() != "message"` 这类前置判断。默认为 [`PluginEventFilter::MESSAGES`]，
/// 确保纯消息插件不会意外收到通知/请求事件；需要接收通知时请显式组合 [`PluginEventFilter::NOTICES`]：
///
/// ```rust
/// use nuono_plugin::{PluginDescriptor, PluginEventFilter};
///
/// let descriptor = PluginDescriptor::new("MyPlugin", "1.0.0", "事件过滤示例")
///     .event_filter(PluginEventFilter::MESSAGES | PluginEventFilter::NOTICES);
/// assert!(descriptor.event_filter.accepts("message"));
/// assert!(descriptor.event_filter.accepts("notice"));
/// assert!(!descriptor.event_filter.accepts("request"));
/// assert!(!descriptor.event_filter.accepts("meta_event"));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PluginEventFilter(u8);

impl PluginEventFilter {
    /// 不接收任何事件（纯命令/工具型插件可用）。
    pub const NONE: Self = Self(0);
    /// 消息事件（`post_type == "message"`）。
    pub const MESSAGES: Self = Self(0b0001);
    /// 通知事件（戳一戳、群成员变动等）。
    pub const NOTICES: Self = Self(0b0010);
    /// 请求事件（好友/加群申请）。
    pub const REQUESTS: Self = Self(0b0100);
    /// 元事件（lifecycle、heartbeat）。
    pub const META_EVENTS: Self = Self(0b1000);
    /// 全部事件（需在 [`crate::PluginDescriptor::event_filter`] 中显式开启）。
    pub const ALL: Self = Self(0b1111);

    /// 该类别的事件是否会被派发给插件。未知 `post_type` 只被 [`Self::ALL`] 接收。
    pub fn accepts(&self, post_type: &str) -> bool {
        let bit = match post_type {
            "message" => Self::MESSAGES.0,
            "notice" => Self::NOTICES.0,
            "request" => Self::REQUESTS.0,
            "meta_event" => Self::META_EVENTS.0,
            _ => return self.0 == Self::ALL.0,
        };
        self.0 & bit != 0
    }
}

impl std::ops::BitOr for PluginEventFilter {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for PluginEventFilter {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
