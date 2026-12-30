use std::collections::{BTreeMap, VecDeque};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};
use tokio::sync::broadcast;
use tracing_subscriber::{
    Layer,
    filter::LevelFilter,
    fmt::{self, time::LocalTime},
    layer::Context,
    layer::SubscriberExt,
    reload,
    util::SubscriberInitExt,
};

mod console;
mod context;
pub mod log_files;

pub use console::ConsoleFormat;

/// 将一条 `tracing::Event` 采集为脱敏后的运行时日志事件（供下游格式化与集成测试复用）。
pub fn capture_runtime_event(event: &tracing::Event<'_>) -> RuntimeLogEvent {
    let mut visitor = LogVisitor::for_level(event.metadata().level());
    event.record(&mut visitor);
    visitor.fallback_message(event.metadata());
    visitor.into_event(event.metadata())
}

/// 剥离字符串中的 ANSI 终端控制转义序列。
pub fn strip_ansi_codes(text: &str) -> std::borrow::Cow<'_, str> {
    ANSI_RE.replace_all(text, "")
}

/// 预留插件加载列表的名称列宽，分类标签和其他日志不参与对齐。
pub fn register_console_plugin_names<'a>(names: impl IntoIterator<Item = &'a str>) {
    console::register_plugin_names(&console::PLUGIN_NAMES, names);
}

/// 日志缓存容量（最近 500 条）与总内存预算（默认 4 MiB），避免大字段日志撑爆常驻内存。
const LOG_CACHE_SIZE: usize = 500;
const LOG_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const LOG_MESSAGE_MAX_BYTES: usize = 16 * 1024;
const LOG_FIELD_MAX_BYTES: usize = 8 * 1024;
const LOG_EVENT_MAX_BYTES: usize = 64 * 1024;
const LOG_FIELD_MAX_COUNT: usize = 64;
const REDACTED: &str = "[REDACTED]";

static PRIVATE_MESSAGE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\[(?:RECV|SEND|接收|发送)\]\[[^\]\r\n]+\] (?:私聊|会话|消息)\([^\r\n]*")
        .expect("private message log pattern is valid")
});

static SENSITIVE_FIELD_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(password|passwd|token|secret|api[_-]?key|authorization|cookie|session|webui[_-]?token|qr|credential)",
    )
    .expect("敏感字段正则应有效")
});
static BEARER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+").expect("认证方案正则应有效")
});
static ASSIGNMENT_SECRET_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)\b([\w.-]*(?:password|passwd|token|secret|api[_-]?key|authorization|cookie|session|webui[_-]?token|qr|credential)[\w.-]*)["']?\s*[:=]\s*(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\r\n]*)"#,
    )
    .expect("secret 赋值正则应有效")
});
static ANSI_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("ANSI 正则应有效"));
static TEXT_FIELDS_JSON_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?is)\bfields_json\s*[:=].*$").expect("fields_json 正则应有效")
});
static TEXT_AUTH_HEADER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(authorization|cookie|set-cookie)\s*[:=][^\r\n]*")
        .expect("认证头正则应有效")
});
static TELEGRAM_TOKEN_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(/bot|\bbot)(\d{5,}:[A-Za-z0-9_-]{20,})")
        .expect("Telegram token 正则应有效")
});
static URL_CREDENTIAL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(https?://)[^\s/@:]+:[^\s/@]+@").expect("URL credential 正则应有效")
});

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeLogEvent {
    pub id: u64,
    pub level: String,
    pub bot_id: String,
    pub target: String,
    /// 与终端一致的中文模块来源标签（如「核心/启动」「消息/接收」「插件/xxx」）。
    #[serde(default)]
    pub source: String,
    pub message: String,
    /// 与终端一致的可读事件摘要，保留原始 `message` 供结构化检查与导出使用。
    #[serde(default)]
    pub summary: String,
    pub fields: BTreeMap<String, serde_json::Value>,
    #[serde(with = "nuono_domain::scalar::utc_millis")]
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub truncated: bool,
}

/// 全局日志广播通道（用于 WebSocket 实时推送）
static LOG_BROADCAST_TX: OnceLock<broadcast::Sender<RuntimeLogEvent>> = OnceLock::new();

/// 全局日志内存缓存（用于历史查询，不落地数据库）
static LOG_CACHE: OnceLock<LogCache> = OnceLock::new();

/// 运行时日志过滤器句柄（允许 WebUI 调整日志等级，无需重启）
static LOG_FILTER_RELOAD: OnceLock<
    reload::Handle<tracing_subscriber::EnvFilter, tracing_subscriber::Registry>,
> = OnceLock::new();

static LOG_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_FILTER: OnceLock<RwLock<String>> = OnceLock::new();
static LOG_FILTER_UPDATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 本进程实际使用的文件输出配置，关闭输出后仍可查看该目录中的历史日志。
#[derive(Debug, Clone)]
pub(crate) struct FileLogSettings {
    pub enabled: bool,
    pub retention_days: u64,
    pub max_total_mb: u64,
    pub directory: PathBuf,
}

struct FileLogOrigin {
    enabled: bool,
    directory: PathBuf,
}

static FILE_LOG_ORIGIN: OnceLock<FileLogOrigin> = OnceLock::new();
static FILE_LOG_RETENTION_DAYS: AtomicU64 = AtomicU64::new(7);
static FILE_LOG_MAX_TOTAL_MB: AtomicU64 = AtomicU64::new(0);

/// 更新运行期日志文件留存策略（立即生效，无需重启）。
pub fn update_retention_policy(retention_days: u64, max_total_mb: u64) {
    FILE_LOG_RETENTION_DAYS.store(retention_days, Ordering::Release);
    FILE_LOG_MAX_TOTAL_MB.store(max_total_mb, Ordering::Release);
}

pub(crate) fn file_log_settings() -> Option<FileLogSettings> {
    let origin = FILE_LOG_ORIGIN.get()?;
    Some(FileLogSettings {
        enabled: origin.enabled,
        retention_days: FILE_LOG_RETENTION_DAYS.load(Ordering::Acquire),
        max_total_mb: FILE_LOG_MAX_TOTAL_MB.load(Ordering::Acquire),
        directory: origin.directory.clone(),
    })
}

/// 返回当前正在写入的按天滚动日志文件名（`tracing_appender` 按 UTC 日期切分 `YYYY-MM-DD.log`）。
pub(crate) fn active_log_file_name(enabled: bool) -> Option<String> {
    enabled.then(|| chrono::Utc::now().format("%Y-%m-%d.log").to_string())
}

const NOISY_LOG_TARGETS: &[&str] = &[
    "sqlx",
    "tower_http",
    "hyper",
    "h2",
    "reqwest",
    "rustls",
    "sea_orm_migration",
    "bpi_rs",
];

/// 订阅供 WebSocket 日志查看器使用的实时广播。
///
/// 广播容量固定为 1024，慢订阅者会收到 lag 错误并丢失旧事件；需要补历史时应从
/// [`get_recent_logs`] 读取最多 500 条进程内缓存。该接口要求先成功调用 [`init`]。
pub fn log_broadcast_subscribe() -> broadcast::Receiver<RuntimeLogEvent> {
    LOG_BROADCAST_TX
        .get()
        .expect("telemetry not initialized")
        .subscribe()
}

/// 获取最近 N 条缓存日志（用于历史查询）
pub fn get_recent_logs(n: usize) -> Vec<RuntimeLogEvent> {
    LOG_CACHE.get().map(|c| c.get_recent(n)).unwrap_or_default()
}

pub fn validate_filter(level: &str) -> Result<String, String> {
    let normalized = normalize_filter(level);
    tracing_subscriber::EnvFilter::try_new(&normalized)
        .map_err(|e| format!("无效日志等级: {e}"))?;
    Ok(normalized)
}

pub fn current_filter() -> String {
    ACTIVE_FILTER
        .get()
        .and_then(|filter| filter.read().ok().map(|filter| filter.clone()))
        .unwrap_or_else(|| "info".to_string())
}

pub async fn acquire_filter_update_lock() -> tokio::sync::MutexGuard<'static, ()> {
    LOG_FILTER_UPDATE.lock().await
}

pub async fn update_filter_serialized(level: &str) -> Result<(), String> {
    let _guard = acquire_filter_update_lock().await;
    reload_filter(level)
}

pub fn reload_filter(level: &str) -> Result<(), String> {
    let normalized = validate_filter(level)?;
    let filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse(&normalized)
        .map_err(|e| format!("无效日志等级: {e}"))?;

    let handle = LOG_FILTER_RELOAD
        .get()
        .ok_or_else(|| "日志系统尚未初始化".to_string())?;

    handle
        .reload(filter)
        .map_err(|e| format!("更新日志等级失败: {}", e))?;
    if let Some(active) = ACTIVE_FILTER.get() {
        *active
            .write()
            .map_err(|_| "日志等级状态锁已损坏".to_string())? = level.trim().to_string();
    }
    Ok(())
}

pub fn normalize_filter(level: &str) -> String {
    let trimmed = level.trim();
    let mut filter = if trimmed.is_empty() {
        "info".to_string()
    } else if trimmed.contains(',') || trimmed.contains('=') {
        trimmed.to_string()
    } else {
        trimmed.to_ascii_lowercase()
    };

    let lower = filter.to_ascii_lowercase();
    for target in NOISY_LOG_TARGETS {
        if !filter_mentions_target(&lower, target) {
            filter.push_str(&format!(",{}=warn", target));
        }
    }

    filter
}

fn filter_mentions_target(filter: &str, target: &str) -> bool {
    filter
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .any(|part| part == target || part.starts_with(&format!("{}=", target)))
}

fn estimated_json_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            std::mem::size_of::<serde_json::Value>()
        }
        serde_json::Value::String(text) => {
            std::mem::size_of::<serde_json::Value>() + text.capacity()
        }
        serde_json::Value::Array(items) => {
            std::mem::size_of::<serde_json::Value>()
                + items.iter().map(estimated_json_bytes).sum::<usize>()
        }
        serde_json::Value::Object(map) => {
            std::mem::size_of::<serde_json::Value>()
                + map
                    .iter()
                    .map(|(k, v)| k.capacity() + estimated_json_bytes(v) + 32)
                    .sum::<usize>()
        }
    }
}

fn estimated_log_event_bytes(event: &RuntimeLogEvent) -> usize {
    std::mem::size_of::<RuntimeLogEvent>()
        + event.level.capacity()
        + event.bot_id.capacity()
        + event.target.capacity()
        + event.source.capacity()
        + event.message.capacity()
        + event.summary.capacity()
        + event
            .fields
            .iter()
            .map(|(k, v)| k.capacity() + estimated_json_bytes(v) + 32)
            .sum::<usize>()
}

struct LogCacheInner {
    entries: VecDeque<(RuntimeLogEvent, usize)>,
    total_bytes: usize,
}

/// 进程内日志环形缓存（参考 AstrBot LogBroker）。
///
/// 同时受条数上限与总字节预算约束：任一达限时淘汰最旧记录，查询返回按时间从旧到新排列的最近 N 条。
/// 锁使用标准库 `Mutex`，因为 tracing layer 的 `on_event` 是同步回调且临界区仅包含内存操作。
#[derive(Clone)]
pub struct LogCache {
    inner: Arc<Mutex<LogCacheInner>>,
    capacity: usize,
    max_bytes: usize,
}

impl LogCache {
    pub fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, LOG_CACHE_MAX_BYTES)
    }

    pub fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LogCacheInner {
                entries: VecDeque::with_capacity(capacity.min(64)),
                total_bytes: 0,
            })),
            capacity: capacity.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn push(&self, log: RuntimeLogEvent) {
        let entry_bytes = estimated_log_event_bytes(&log);
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        while inner.entries.len() >= self.capacity
            || (!inner.entries.is_empty()
                && inner.total_bytes.saturating_add(entry_bytes) > self.max_bytes)
        {
            let Some((_, evicted_bytes)) = inner.entries.pop_front() else {
                break;
            };
            inner.total_bytes = inner.total_bytes.saturating_sub(evicted_bytes);
        }
        inner.total_bytes = inner.total_bytes.saturating_add(entry_bytes);
        inner.entries.push_back((log, entry_bytes));
    }

    pub fn get_recent(&self, n: usize) -> Vec<RuntimeLogEvent> {
        let inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let start = inner.entries.len().saturating_sub(n);
        inner
            .entries
            .iter()
            .skip(start)
            .map(|(event, _)| event.clone())
            .collect()
    }

    /// 返回当前缓存估算占用的总字节数（供监控与测试校验内存预算）。
    pub fn estimated_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .total_bytes
    }
}

/// 将 tracing 日志事件转换为统一 JSON 格式并广播到 WebSocket
struct LogBroadcastLayer;

impl<S> Layer<S> for LogBroadcastLayer
where
    S: tracing::Subscriber,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let target = event.metadata().target();
        // 过滤掉数据库/ORM 内部查询日志、HTTP 中间件日志等噪音，
        // 这些日志对前端查看器没有价值，但保留在文件/控制台中
        if target.starts_with("sqlx")
            || target.starts_with("tower_http")
            || target.starts_with("hyper")
            || target.starts_with("h2")
            || target.starts_with("reqwest")
        {
            return;
        }

        let mut visitor = LogVisitor::for_level(event.metadata().level());
        event.record(&mut visitor);
        visitor.fallback_message(event.metadata());

        let log_entry = visitor.into_event(event.metadata());

        if let Some(cache) = LOG_CACHE.get() {
            cache.push(log_entry.clone());
        }
        if let Some(tx) = LOG_BROADCAST_TX.get() {
            let _ = tx.send(log_entry);
        }
    }
}

struct LogVisitor {
    message: String,
    bot_id: Option<String>,
    has_message: bool,
    fields: BTreeMap<String, serde_json::Value>,
    truncated: bool,
    hide_private: bool,
}

impl Default for LogVisitor {
    fn default() -> Self {
        Self {
            message: String::new(),
            bot_id: None,
            has_message: false,
            fields: BTreeMap::new(),
            truncated: false,
            hide_private: true,
        }
    }
}

impl LogVisitor {
    pub(crate) fn for_level(level: &tracing::Level) -> Self {
        Self {
            hide_private: !allows_private_preview(level),
            ..Self::default()
        }
    }
}

/// 仅 `WARN` / `ERROR` 级别允许展示脱敏后的私聊正文；`INFO` 及以下级别一律隐藏私聊正文。
pub(crate) fn allows_private_preview(level: &tracing::Level) -> bool {
    matches!(*level, tracing::Level::WARN | tracing::Level::ERROR)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}…", &value[..end]), true)
}

pub fn redact_text(value: &str) -> String {
    redact_text_with_private_policy(value, true)
}

pub(crate) fn redact_text_for_level(value: &str, level: &tracing::Level) -> String {
    redact_text_with_private_policy(value, !allows_private_preview(level))
}

fn redact_text_with_private_policy(value: &str, hide_private: bool) -> String {
    let value = ANSI_RE.replace_all(value, "");
    let value = if hide_private {
        PRIVATE_MESSAGE_RE.replace_all(&value, "[私人消息正文已隐藏]")
    } else {
        value
    };
    // Debug 格式可能把任意字段内的 JSON 再次转义，无法可靠地分辨值边界。
    // 这类文本含敏感字段时整体隐藏，避免只遮住第一个单词而泄漏剩余凭据。
    if (value.contains("\\\"") || value.contains("\\'")) && SENSITIVE_FIELD_RE.is_match(&value) {
        return "[包含转义敏感字段的日志已隐藏]".to_string();
    }
    // Text formatter 会对 fields_json 再加引号/转义，不能安全地按普通 key=value 拆分。
    // 保守隐藏该字段及其余部分；JSON formatter 的对应字段由递归 JSON 脱敏保留结构。
    let value = TEXT_FIELDS_JSON_RE.replace_all(&value, "fields_json=[REDACTED]");
    let value = TEXT_AUTH_HEADER_RE.replace_all(&value, "$1=[REDACTED]");
    let value = BEARER_RE.replace_all(&value, "$1 [REDACTED]");
    let value = ASSIGNMENT_SECRET_RE.replace_all(&value, "$1=[REDACTED]");
    let value = TELEGRAM_TOKEN_RE
        .replace_all(&value, "$1[REDACTED]")
        .into_owned();
    URL_CREDENTIAL_RE
        .replace_all(&value, "$1[REDACTED]@")
        .into_owned()
}

#[cfg(test)]
fn sanitize_value(name: &str, value: serde_json::Value) -> (serde_json::Value, bool) {
    sanitize_value_with_private_policy(name, value, true)
}

fn sanitize_value_with_private_policy(
    name: &str,
    value: serde_json::Value,
    hide_private: bool,
) -> (serde_json::Value, bool) {
    if matches!(
        name,
        "tokens" | "prompt_tokens" | "completion_tokens" | "total_tokens"
    ) && value.is_number()
    {
        return (value, false);
    }
    if SENSITIVE_FIELD_RE.is_match(name) {
        return (serde_json::Value::String(REDACTED.to_string()), false);
    }
    match value {
        serde_json::Value::String(value) => {
            let redacted = redact_text_with_private_policy(&value, hide_private);
            let (value, truncated) = truncate_utf8(&redacted, LOG_FIELD_MAX_BYTES);
            (serde_json::Value::String(value), truncated)
        }
        serde_json::Value::Object(values) => {
            let mut output = serde_json::Map::new();
            let mut truncated = values.len() > LOG_FIELD_MAX_COUNT;
            for (key, value) in values.into_iter().take(LOG_FIELD_MAX_COUNT) {
                let (value, value_truncated) =
                    sanitize_value_with_private_policy(&key, value, hide_private);
                truncated |= value_truncated;
                output.insert(key, value);
            }
            (serde_json::Value::Object(output), truncated)
        }
        serde_json::Value::Array(values) => {
            let mut truncated = values.len() > LOG_FIELD_MAX_COUNT;
            let output = values
                .into_iter()
                .take(LOG_FIELD_MAX_COUNT)
                .enumerate()
                .map(|(index, value)| {
                    let (value, value_truncated) =
                        sanitize_value_with_private_policy(&index.to_string(), value, hide_private);
                    truncated |= value_truncated;
                    value
                })
                .collect();
            (serde_json::Value::Array(output), truncated)
        }
        other => (other, false),
    }
}

/// 仅检查文本日志头部的级别标记（首词或时间戳后的次词），防止消息正文里手打 `ERROR` 绕过隐藏策略。
fn text_line_allows_private_preview(line: &str) -> bool {
    let mut tokens = line.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let is_warn_or_error = |token: &str| {
        let bare = token.trim_matches(|ch| matches!(ch, '[' | ']' | ':'));
        bare.eq_ignore_ascii_case("WARN")
            || bare.eq_ignore_ascii_case("WARNING")
            || bare.eq_ignore_ascii_case("ERROR")
    };
    if is_warn_or_error(first) {
        return true;
    }
    let looks_like_timestamp = first.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && (first.contains(':') || first.contains('-'));
    looks_like_timestamp && tokens.next().is_some_and(is_warn_or_error)
}

/// 文件查看与实时日志共用字段、文本脱敏规则。残缺 JSON 不作为纯文本回显。
/// `INFO` 及以下级别隐藏私聊正文，`WARN` / `ERROR` 保留脱敏后的私聊正文以便排障。
pub fn sanitize_file_line(line: &str) -> (String, bool) {
    let line = ANSI_RE.replace_all(line, "");
    let trimmed = line.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return ("[日志 JSON 不完整或无效，内容已隐藏]".to_string(), true);
        };
        let hide_private = !value
            .get("level")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|level| {
                level.eq_ignore_ascii_case("WARN")
                    || level.eq_ignore_ascii_case("WARNING")
                    || level.eq_ignore_ascii_case("ERROR")
            });
        fn unpack_fields(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(fields) => {
                    for (key, value) in fields {
                        if key == "fields_json"
                            && let Some(raw) = value.as_str()
                        {
                            *value = serde_json::from_str(raw).unwrap_or_else(|_| {
                                serde_json::Value::String(REDACTED.to_string())
                            });
                        }
                        unpack_fields(value);
                    }
                }
                serde_json::Value::Array(values) => values.iter_mut().for_each(unpack_fields),
                _ => {}
            }
        }
        unpack_fields(&mut value);
        let (value, truncated) = sanitize_value_with_private_policy("", value, hide_private);
        (value.to_string(), truncated)
    } else {
        let hide_private = !text_line_allows_private_preview(&line);
        (redact_text_with_private_policy(&line, hide_private), false)
    }
}

impl LogVisitor {
    fn explicit_plugin(&self) -> Option<&str> {
        ["plugin", "plugin_name"].into_iter().find_map(|name| {
            self.fields
                .get(name)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
        })
    }

    fn inherit_plugin_context(&mut self) {
        if self.explicit_plugin().is_none()
            && let Some(plugin) = nuono_app::log_context::current_plugin()
        {
            // 即使第三方依赖的日志字段已占满配额，也要优先保留 plugin 归属字段。
            if self.fields.len() >= LOG_FIELD_MAX_COUNT {
                self.fields.pop_last();
                self.truncated = true;
            }
            self.insert_field("plugin", plugin.into());
        }
    }

    fn fallback_message(&mut self, meta: &tracing::Metadata<'_>) {
        self.inherit_plugin_context();
        if !self.has_message {
            self.message = format!("[{}] {}", meta.target(), meta.name());
        }
    }

    fn push_field(&mut self, field: &tracing::field::Field, value: serde_json::Value) {
        if matches!(field.name(), "bot_id" | "message") {
            return;
        }
        if field.name() == "fields_json"
            && let Some(raw) = value.as_str()
        {
            if raw.len() > LOG_EVENT_MAX_BYTES {
                self.truncated = true;
                self.insert_field(
                    field.name(),
                    serde_json::Value::String(REDACTED.to_string()),
                );
                return;
            }
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) {
                let (parsed, truncated) =
                    sanitize_value_with_private_policy(field.name(), parsed, self.hide_private);
                self.truncated |= truncated;
                self.insert_field("fields", parsed);
                return;
            }
            self.truncated = true;
            self.insert_field(
                field.name(),
                serde_json::Value::String(REDACTED.to_string()),
            );
            return;
        }
        self.insert_field(field.name(), value);
    }

    fn insert_field(&mut self, name: &str, value: serde_json::Value) {
        if self.fields.len() >= LOG_FIELD_MAX_COUNT {
            self.truncated = true;
            return;
        }
        let (value, truncated) = sanitize_value_with_private_policy(name, value, self.hide_private);
        self.truncated |= truncated;
        self.fields.insert(name.to_string(), value);
    }

    fn into_event(mut self, meta: &tracing::Metadata<'_>) -> RuntimeLogEvent {
        self.inherit_plugin_context();
        let message = redact_text_for_level(&self.message, meta.level());
        let (message, message_truncated) = truncate_utf8(&message, LOG_MESSAGE_MAX_BYTES);
        self.truncated |= message_truncated;

        let display = console::display_for_event(meta, &self, &console::PLUGIN_NAMES, &message);
        let (source, source_truncated) = truncate_utf8(&display.source, LOG_FIELD_MAX_BYTES);
        let (summary, summary_truncated) = truncate_utf8(&display.summary, LOG_MESSAGE_MAX_BYTES);
        self.truncated |= source_truncated || summary_truncated;

        let bot_id = self.bot_id.unwrap_or_else(|| "system".to_string());
        let (bot_id, bot_truncated) = truncate_utf8(&redact_text(&bot_id), LOG_FIELD_MAX_BYTES);
        let (target, target_truncated) = truncate_utf8(meta.target(), LOG_FIELD_MAX_BYTES);
        self.truncated |= bot_truncated || target_truncated;

        let mut event = RuntimeLogEvent {
            id: LOG_ID.fetch_add(1, Ordering::Relaxed),
            level: meta.level().to_string(),
            bot_id,
            target,
            source,
            message,
            summary,
            fields: self.fields,
            timestamp: nuono_app::clock::db_now(),
            truncated: self.truncated,
        };

        while serde_json::to_vec(&event).map_or(0, |bytes| bytes.len()) > LOG_EVENT_MAX_BYTES {
            let Some(key) = event.fields.keys().next_back().cloned() else {
                break;
            };
            event.fields.remove(&key);
            event.truncated = true;
        }
        event
    }
}

impl tracing::field::Visit for LogVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let val = format!("{value:?}");
        let val = if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
            val[1..val.len() - 1].to_string()
        } else {
            val
        };

        match field.name() {
            "bot_id" => self.bot_id = Some(redact_text(&val)),
            "message" => {
                self.has_message = true;
                self.message = val;
            }
            _ => self.push_field(field, serde_json::Value::String(val)),
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "bot_id" => self.bot_id = Some(redact_text(value)),
            "message" => {
                self.has_message = true;
                self.message = value.to_string();
            }
            _ => self.push_field(field, serde_json::Value::String(value.to_string())),
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if field.name() == "bot_id" {
            self.bot_id = Some(value.to_string());
        } else {
            self.push_field(field, serde_json::Value::Number(value.into()));
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "bot_id" {
            self.bot_id = Some(value.to_string());
        } else {
            self.push_field(field, serde_json::Value::Number(value.into()));
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.push_field(field, serde_json::Value::Bool(value));
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        let value = serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null);
        self.push_field(field, value);
    }
}

/// 日志输出格式
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFormat {
    /// 人类可读的紧凑格式
    #[default]
    Compact,
    /// 人类可读的漂亮格式（带颜色）
    Pretty,
    /// 机器可读的 JSON 格式（适合日志收集）
    Json,
}

/// 日志配置
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// 日志级别
    pub level: String,
    /// 是否输出到控制台
    pub console_output: bool,
    /// 控制台输出格式
    pub console_format: LogFormat,
    /// 是否输出到文件
    pub file_output: bool,
    /// 日志文件目录
    pub file_dir: PathBuf,
    /// 文件日志格式
    pub file_format: LogFormat,
    /// 是否包含源码位置（文件名、行号）
    pub include_location: bool,
    /// 是否包含目标模块名
    pub include_target: bool,
    /// 日志保留天数（默认 7 天，0 表示不按天数清理）
    pub retention_days: u64,
    /// 日志目录总容量上限（MiB，0 表示不限制）
    pub max_total_mb: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info,sqlx=warn,tower_http=warn,hyper=warn,h2=warn,reqwest=warn".to_string(),
            console_output: true,
            console_format: LogFormat::Pretty,
            file_output: true,
            file_dir: PathBuf::from("logs"),
            file_format: LogFormat::Json,
            include_location: true,
            include_target: true,
            retention_days: 7,
            max_total_mb: 0,
        }
    }
}

/// 通过软链接指向的目录不追着收紧权限，避免破坏部署者与其他服务共享目录的既有权限设置。
#[cfg(unix)]
fn restrict_private_dir(path: &std::path::Path) {
    use std::{
        fs, io,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                tracing::debug!(path = %path.display(), "私有日志目录是软链接，跳过权限收紧");
                return;
            }
            if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
                tracing::warn!(path = %path.display(), %error, "收紧私有日志目录权限失败");
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Err(error) = builder.create(path) {
                tracing::warn!(path = %path.display(), %error, "创建私有日志目录失败");
            }
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "检查私有日志目录状态失败");
        }
    }
}

#[cfg(not(unix))]
fn restrict_private_dir(_path: &std::path::Path) {}

/// 仅接受按天生成的 YYYY-MM-DD.log 文件名。
pub(crate) fn is_log_file_name(name: &str) -> bool {
    let Some(date) = name.strip_suffix(".log") else {
        return false;
    };
    date.len() == 10
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .is_ok_and(|parsed| parsed.format("%Y-%m-%d").to_string() == date)
}

/// tracing 后台 writer 的生命周期守卫。
///
/// 主程序应持有到退出流程结束，drop 时会刷新尚未写出的文件日志。
pub struct TelemetryGuard {
    _file_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

/// 初始化 Nuono 的 tracing 基础设施。
///
/// 这是进程级一次性初始化：全局 sender/cache/reload handle 使用 `OnceLock`，而
/// subscriber 的 `.init()` 也要求未安装过全局 subscriber。调用方应只初始化一次并
/// 持有返回的 [`TelemetryGuard`] 至 shutdown 完成，否则非阻塞文件 writer 可能尚未
/// 刷新。
///
/// 支持：
/// - 控制台彩色输出（开发友好）
/// - 文件滚动日志（按天切割）
/// - JSON 格式输出（对接 ELK/Loki）
/// - 结构化字段
/// - 自动清理过期日志
///
/// # 示例
/// ```no_run
/// use nuono_telemetry::{self as telemetry, LogConfig};
///
/// telemetry::init(LogConfig::default());
/// ```
pub fn init(mut cfg: LogConfig) -> TelemetryGuard {
    cfg.file_dir = std::path::absolute(&cfg.file_dir).expect("无法确定日志目录的绝对路径");
    // 确保日志目录存在；日志文件本体未脱敏（脱敏发生在读取/下载出口），目录按 0700
    // 创建/收紧，挡住同机其他用户直接读文件。过期清理延后至数据库运行配置加载后执行，
    // 避免启动早期用默认留存天数误删用户配置保留更久的日志。
    if cfg.file_output {
        restrict_private_dir(&cfg.file_dir);
    }
    // 接受部署时配置的目录软链接，但之后固定在它当时指向的实际目录。
    cfg.file_dir = cfg.file_dir.canonicalize().unwrap_or(cfg.file_dir);
    update_retention_policy(cfg.retention_days, cfg.max_total_mb);
    let _ = FILE_LOG_ORIGIN.set(FileLogOrigin {
        enabled: cfg.file_output,
        directory: cfg.file_dir.clone(),
    });

    // 构建 EnvFilter，支持模块级控制
    // 例如：RUST_LOG=nuono=debug,tower_http=warn,sqlx=error
    let env_filter = match std::env::var("RUST_LOG") {
        Ok(level) if !level.trim().is_empty() => {
            let filter = tracing_subscriber::EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .parse_lossy(normalize_filter(&level));
            let _ = ACTIVE_FILTER.set(RwLock::new(level.trim().to_string()));
            filter
        }
        _ => {
            let _ = ACTIVE_FILTER.set(RwLock::new(cfg.level.clone()));
            tracing_subscriber::EnvFilter::new(normalize_filter(&cfg.level))
        }
    };
    let (env_filter, reload_handle) = reload::Layer::new(env_filter);
    let _ = LOG_FILTER_RELOAD.set(reload_handle);

    let console_layer = if cfg.console_output {
        Some(match cfg.console_format {
            LogFormat::Pretty => fmt::layer()
                .with_target(cfg.include_target)
                .with_file(cfg.include_location)
                .with_line_number(cfg.include_location)
                .with_timer(LocalTime::rfc_3339())
                .with_ansi(false)
                .map_event_format(context::WithPluginContext::text)
                .boxed(),
            LogFormat::Compact => fmt::layer()
                .event_format(console::ConsoleFormat {
                    include_target: cfg.include_target,
                    include_location: cfg.include_location,
                    plugins: Arc::clone(&console::PLUGIN_NAMES),
                })
                .with_ansi(
                    std::io::stdout().is_terminal()
                        && std::env::var_os("NO_COLOR").is_none()
                        && std::env::var("TERM").as_deref() != Ok("dumb"),
                )
                .boxed(),
            LogFormat::Json => fmt::layer()
                .json()
                .with_target(cfg.include_target)
                .with_file(cfg.include_location)
                .with_line_number(cfg.include_location)
                .with_timer(LocalTime::rfc_3339())
                // JSON 不应该带 ANSI 颜色
                .with_ansi(false)
                .map_event_format(context::WithPluginContext::json)
                .boxed(),
        })
    } else {
        None
    };

    // WebSocket 实时日志广播层
    let (log_tx, _log_rx) = broadcast::channel(1024);
    let _ = LOG_BROADCAST_TX.set(log_tx);
    let _ = LOG_CACHE.set(LogCache::new(LOG_CACHE_SIZE));

    let broadcast_layer = LogBroadcastLayer;

    // 文件日志层按天滚动，文件名格式为 YYYY-MM-DD.log
    let registry = tracing_subscriber::registry()
        .with(env_filter)
        .with(console_layer)
        .with(broadcast_layer);

    if cfg.file_output {
        let file_appender = tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_suffix("log")
            .build(&cfg.file_dir)
            .expect("无法创建日志文件");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

        let file_layer = match cfg.file_format {
            LogFormat::Json => fmt::layer()
                .json()
                .with_writer(non_blocking)
                .with_target(true)
                .with_file(true)
                .with_line_number(true)
                .with_timer(LocalTime::rfc_3339())
                .with_ansi(false)
                .map_event_format(context::WithPluginContext::json)
                .boxed(),
            _ => fmt::layer()
                .with_writer(non_blocking)
                .with_target(true)
                .with_file(true)
                .with_line_number(true)
                .with_timer(LocalTime::rfc_3339())
                .with_ansi(false)
                .map_event_format(context::WithPluginContext::text)
                .boxed(),
        };

        registry.with(file_layer).init();
        TelemetryGuard {
            _file_guard: Some(guard),
        }
    } else {
        registry.init();
        TelemetryGuard { _file_guard: None }
    }
}

/// 快速初始化：开发环境默认配置
pub fn init_dev() -> TelemetryGuard {
    init(LogConfig {
        level: std::env::var("RUST_LOG").unwrap_or_else(|_| "debug".to_string()),
        console_format: LogFormat::Pretty,
        file_output: false,
        ..Default::default()
    })
}

/// 快速初始化：生产环境默认配置
pub fn init_prod() -> TelemetryGuard {
    init(LogConfig {
        level: std::env::var("RUST_LOG").unwrap_or_else(|_| {
            "info,sqlx=warn,tower_http=warn,hyper=warn,h2=warn,reqwest=warn".to_string()
        }),
        console_format: LogFormat::Compact,
        file_output: true,
        file_format: LogFormat::Json,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        LogVisitor, RuntimeLogEvent, normalize_filter, redact_text, sanitize_value, truncate_utf8,
        validate_filter,
    };
    use serde_json::json;
    use tracing_subscriber::prelude::*;

    #[test]
    fn normalizes_plain_level_with_noisy_targets() {
        let filter = normalize_filter("INFO");

        assert!(filter.starts_with("info"));
        assert!(filter.contains("sqlx=warn"));
        assert!(filter.contains("tower_http=warn"));
    }

    #[test]
    fn accepts_presets_and_rejects_invalid_filters() {
        assert!(validate_filter("DEBUG").is_ok());
        assert!(validate_filter("info,nuono_runtime=trace").is_ok());
        assert!(validate_filter("this is not a filter[").is_err());
    }

    #[test]
    fn bilibili_request_details_are_opt_in_but_warnings_and_business_logs_remain_visible() {
        for (filter, details) in [("info", false), ("info,bpi_rs=debug", true)] {
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<RuntimeLogEvent>));
            let subscriber = tracing_subscriber::registry()
                .with(tracing_subscriber::EnvFilter::new(normalize_filter(filter)))
                .with(TestLayer(captured.clone()));
            tracing::subscriber::with_default(subscriber, || {
                tracing::info!(target: "bpi_rs::request", "sending Bilibili request");
                assert_eq!(
                    captured.lock().unwrap().take().is_some(),
                    details,
                    "{filter}"
                );
                tracing::debug!(target: "bpi_rs::request", "request details");
                assert_eq!(
                    captured.lock().unwrap().take().is_some(),
                    details,
                    "{filter}"
                );
                tracing::warn!(target: "bpi_rs::request", "request failed");
                assert!(captured.lock().unwrap().take().is_some(), "{filter}");
                tracing::info!(target: "demo_plugin", "视频下载已排队");
                assert!(captured.lock().unwrap().take().is_some(), "{filter}");
            });
        }
    }

    #[test]
    fn redacts_secret_fields_and_common_token_text() {
        let (secret, truncated) = sanitize_value("api_token", json!("abcdef"));
        assert_eq!(secret, json!("[REDACTED]"));
        assert!(!truncated);

        let (nested, nested_truncated) =
            sanitize_value("fields", json!({"password": "open-sesame", "attempt": 2}));
        assert_eq!(nested["password"], json!("[REDACTED]"));
        assert_eq!(nested["attempt"], json!(2));
        assert!(!nested_truncated);

        let text = redact_text(
            "Authorization: Bearer abc.def password=hunter2 access_token=public-looking client_secret=hidden /bot123456:abcdefghijklmnopqrstuvwxyzABCDEFGHI/getMe",
        );
        assert!(!text.contains("abc.def"));
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("public-looking"));
        assert!(!text.contains("hidden"));
        assert!(!text.contains("123456:"));
        assert!(!redact_text("https://user:password@example.test/x").contains("user:password"));
        assert!(text.contains("[REDACTED]"));
    }

    #[test]
    fn truncates_on_utf8_boundaries() {
        let (value, truncated) = truncate_utf8("消息日志", 5);
        assert!(truncated);
        assert_eq!(value, "消…");
    }

    #[test]
    fn log_cache_enforces_byte_budget_on_large_events() {
        let cache = super::LogCache::with_limits(500, 32 * 1024);
        for id in 1..=50_u64 {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("payload".into(), json!("x".repeat(4096)));
            cache.push(RuntimeLogEvent {
                id,
                level: "INFO".into(),
                bot_id: "1".into(),
                target: "probe".into(),
                source: "核心".into(),
                message: format!("msg-{id}"),
                summary: format!("sum-{id}"),
                fields,
                timestamp: chrono::Utc::now(),
                truncated: false,
            });
        }
        assert!(cache.estimated_bytes() <= 32 * 1024);
        let recent = cache.get_recent(500);
        assert!(!recent.is_empty());
        assert!(recent.len() < 10);
        assert_eq!(recent.last().unwrap().id, 50);
    }

    #[test]
    fn visitor_preserves_scalar_field_types() {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<RuntimeLogEvent>));
        let subscriber = tracing_subscriber::registry().with(TestLayer(captured.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(count = 3_u64, ok = true, message = "done");
        });
        let event = captured.lock().unwrap().clone().unwrap();
        assert_eq!(event.fields.get("count"), Some(&json!(3)));
        assert_eq!(event.fields.get("ok"), Some(&json!(true)));
        assert_eq!(event.message, "done");
    }

    struct TestLayer(std::sync::Arc<std::sync::Mutex<Option<RuntimeLogEvent>>>);

    impl<S> tracing_subscriber::Layer<S> for TestLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut visitor = LogVisitor::for_level(event.metadata().level());
            event.record(&mut visitor);
            visitor.fallback_message(event.metadata());
            *self.0.lock().unwrap() = Some(visitor.into_event(event.metadata()));
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/privacy.rs"]
mod privacy_tests;
