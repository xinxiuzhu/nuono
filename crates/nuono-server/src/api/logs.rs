use crate::api::input::{ApiJson as Json, ApiPath as UrlPath};
use axum::{
    Extension,
    body::Body,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use nuono_runtime::config::{MAX_LOG_RETENTION_DAYS, MAX_LOG_TOTAL_MB};
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::AppState;
use crate::api::ApiResponse;
use crate::middleware::CallerIdentity;

const LOG_LEVEL_PRESETS: &[&str] = &["error", "warn", "info", "debug", "trace"];

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(files))
        .routes(routes!(file_content))
        .routes(routes!(download_file))
        .routes(routes!(delete_file))
        .routes(routes!(get_settings, update_settings))
}

#[derive(Debug, Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[schema(as = api::logs::LogFileQuery)]
#[into_params(parameter_in = Query)]
pub struct LogFileQuery {
    /// 仅接受 YYYY-MM-DD.log，不接受路径。
    name: String,
    /// 从该字节位置向前读取；缺省时从当前文件末尾开始。
    before: Option<u64>,
    /// 默认 200 行，范围 1–500。
    limit: Option<usize>,
    /// 脱敏后的文本关键字；最多 256 字节，区分大小写。
    q: Option<String>,
    /// 精确匹配显式插件归属，最多 256 字节；留空表示全部。
    plugin: Option<String>,
    /// 定位指定行的字节起点并读取前后上下文；不能与 before、q 或 plugin 同用。
    around: Option<u64>,
}

#[utoipa::path(
    get, path = "/files", operation_id = "logs_files", tag = "logs",
    responses((status = 200, description = "文件输出状态、留存策略、总占用及可读历史文件；即使关闭文件输出也可查看历史", body = ApiResponse<nuono_runtime::service::log_files::LogFileList>))
)]
async fn files(
    State(state): State<AppState>,
) -> crate::api::ApiReply<nuono_runtime::service::log_files::LogFileList> {
    let log_cfg = &state.config.snapshot().await.log;
    nuono_runtime::telemetry::update_retention_policy(log_cfg.retention_days, log_cfg.max_total_mb);
    match nuono_runtime::service::log_files::list_files().await {
        Ok(files) => ApiResponse::ok(files),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    get, path = "/files/content", operation_id = "logs_file_content", tag = "logs",
    params(LogFileQuery),
    responses((status = 200, description = "有界分页，内容已脱敏；搜索最多扫描约 1 MiB，上下文定位每侧最多约 1 MiB；空命中页仍需根据 next_before 继续搜索", body = ApiResponse<nuono_runtime::service::log_files::LogFilePage>))
)]
async fn file_content(
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<LogFileQuery>,
) -> crate::api::ApiReply<nuono_runtime::service::log_files::LogFilePage> {
    match nuono_runtime::service::log_files::read_content(
        query.name,
        query.before,
        query.limit.unwrap_or(200),
        query.q,
        query.around,
        query.plugin,
    )
    .await
    {
        Ok(page) => ApiResponse::ok(page),
        Err(error) => ApiResponse::from_err(&error),
    }
}

fn no_store_error(error: &nuono_runtime::NuonoError) -> Response {
    let mut response = ApiResponse::<()>::from_err(error).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn download_status_error(status: StatusCode, message: impl Into<String>) -> Response {
    let mut response = crate::api::ApiReply::<()>::error(status, message).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[utoipa::path(
    get,
    path = "/files/{name}/download",
    operation_id = "logs_download_file",
    tag = "logs",
    params(("name" = String, Path, description = "日志文件名（YYYY-MM-DD.log）")),
    responses(
        (status = 200, description = "逐行脱敏后的日志文件流式附件", content_type = "text/plain; charset=utf-8", body = String),
        (status = 400, description = "日志文件名无效", body = ApiResponse<crate::api::docs::Empty>),
        (status = 404, description = "日志文件不存在", body = ApiResponse<crate::api::docs::Empty>),
        (status = 500, description = "下载或审计失败", body = ApiResponse<crate::api::docs::Empty>)
    )
)]
async fn download_file(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    caller: Option<Extension<CallerIdentity>>,
) -> Response {
    let file = match nuono_runtime::service::log_files::open_for_download(name.clone()).await {
        Ok(file) => file,
        Err(error) => return no_store_error(&error),
    };
    let actor = caller
        .as_ref()
        .map(|Extension(identity)| identity.username.as_str())
        .unwrap_or("local-admin");
    if let Err(error) = nuono_runtime::audit::record_event(
        &state.db,
        "logs.file_download_requested",
        None,
        Some(actor),
        serde_json::json!({ "filename": name }),
    )
    .await
    {
        tracing::warn!(%error, "日志文件下载审计失败");
        return download_status_error(StatusCode::INTERNAL_SERVER_ERROR, "写入下载审计失败");
    }

    let disposition = match HeaderValue::from_str(&format!(
        "attachment; filename=\"nuono-log.log\"; filename*=UTF-8''{}",
        urlencoding::encode(&name)
    )) {
        Ok(value) => value,
        Err(_) => {
            return download_status_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "日志文件名无法用于下载",
            );
        }
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(32);
    tokio::task::spawn_blocking(move || {
        nuono_runtime::service::log_files::stream_sanitized_file(file, tx);
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item.map(axum::body::Bytes::from), rx))
    });
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[utoipa::path(
    delete,
    path = "/files/{name}",
    operation_id = "logs_delete_file",
    tag = "logs",
    params(("name" = String, Path, description = "历史日志文件名（YYYY-MM-DD.log），不允许删除当天活跃文件")),
    responses((status = 200, description = "删除结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
async fn delete_file(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    caller: Option<Extension<CallerIdentity>>,
) -> crate::api::ApiReply<String> {
    let actor = caller
        .as_ref()
        .map(|Extension(identity)| identity.username.as_str())
        .unwrap_or("local-admin");
    if let Err(error) = nuono_runtime::audit::record_event(
        &state.db,
        "logs.file_delete_requested",
        None,
        Some(actor),
        serde_json::json!({ "filename": name }),
    )
    .await
    {
        tracing::warn!(%error, "日志文件删除审计失败");
        return ApiResponse::internal("写入删除审计失败，日志文件已保留");
    }
    let freed_bytes = match nuono_runtime::service::log_files::delete_file(name.clone()).await {
        Ok(bytes) => bytes,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) = nuono_runtime::audit::record_event(
        &state.db,
        "logs.file_deleted",
        None,
        Some(actor),
        serde_json::json!({ "filename": name, "freed_bytes": freed_bytes }),
    )
    .await
    {
        tracing::warn!(%name, %error, "日志文件已删除，但完成审计写入失败");
    }
    ApiResponse::ok(format!("已删除日志文件 {name}"))
}

#[derive(Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[schema(as = api::logs::LogQuery)]
#[into_params(parameter_in = Query)]
pub struct LogQuery {
    limit: Option<u64>,
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "logs_list",
    tag = "logs",
    params(LogQuery),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<nuono_runtime::service::logs::LogRecord>>))
)]
pub async fn list(
    State(state): State<AppState>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<LogQuery>,
) -> crate::api::ApiReply<Vec<nuono_runtime::service::logs::LogRecord>> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    match nuono_runtime::service::logs::get_logs(&state.db, limit).await {
        Ok(logs) => ApiResponse::ok(logs),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::logs::LogSettings)]
pub struct LogSettings {
    filter: String,
    preset: Option<String>,
    levels: &'static [&'static str],
    retention_days: u64,
    max_total_mb: u64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::logs::UpdateLogSettings)]
pub struct UpdateLogSettings {
    filter: Option<String>,
    retention_days: Option<u64>,
    max_total_mb: Option<u64>,
}

fn preset_for(filter: &str) -> Option<String> {
    let trimmed = filter.trim().to_ascii_lowercase();
    LOG_LEVEL_PRESETS
        .iter()
        .find(|level| trimmed == **level)
        .map(|level| (*level).to_string())
}

#[utoipa::path(
    get,
    path = "/settings",
    operation_id = "logs_get_settings",
    tag = "logs",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<LogSettings>))
)]
async fn get_settings(State(state): State<AppState>) -> crate::api::ApiReply<LogSettings> {
    let filter = nuono_runtime::telemetry::current_filter();
    let log_cfg = &state.config.snapshot().await.log;
    ApiResponse::ok(LogSettings {
        preset: preset_for(&filter),
        filter,
        levels: LOG_LEVEL_PRESETS,
        retention_days: log_cfg.retention_days,
        max_total_mb: log_cfg.max_total_mb,
    })
}

#[utoipa::path(
    patch,
    path = "/settings",
    operation_id = "logs_update_settings",
    tag = "logs",
    request_body = UpdateLogSettings,
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<LogSettings>))
)]
async fn update_settings(
    State(state): State<AppState>,
    Json(body): Json<UpdateLogSettings>,
) -> crate::api::ApiReply<LogSettings> {
    if body.filter.is_none() && body.retention_days.is_none() && body.max_total_mb.is_none() {
        return ApiResponse::bad_request("请至少提供一项日志设置");
    }
    let requested_filter = match body.filter.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return ApiResponse::bad_request("日志采集等级不能为空");
            }
            if let Err(error) = nuono_runtime::telemetry::validate_filter(trimmed) {
                return ApiResponse::bad_request(error);
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    if let Some(days) = body.retention_days
        && days > MAX_LOG_RETENTION_DAYS
    {
        return ApiResponse::bad_request(format!(
            "日志保留天数必须在 0 到 {MAX_LOG_RETENTION_DAYS} 之间"
        ));
    }
    if let Some(max_mb) = body.max_total_mb
        && max_mb > MAX_LOG_TOTAL_MB
    {
        return ApiResponse::bad_request(format!(
            "日志容量上限必须在 0 到 {MAX_LOG_TOTAL_MB} MiB 之间"
        ));
    }

    let _update_guard = nuono_runtime::telemetry::acquire_filter_update_lock().await;
    let old_filter = nuono_runtime::telemetry::current_filter();
    if let Some(ref requested) = requested_filter
        && let Err(error) = nuono_runtime::telemetry::reload_filter(requested)
    {
        return ApiResponse::internal(error);
    }

    let mut log_patch = serde_json::Map::new();
    if let Some(ref requested) = requested_filter {
        log_patch.insert("level".into(), serde_json::json!(requested));
    }
    if let Some(days) = body.retention_days {
        log_patch.insert("retention_days".into(), serde_json::json!(days));
    }
    if let Some(max_mb) = body.max_total_mb {
        log_patch.insert("max_total_mb".into(), serde_json::json!(max_mb));
    }

    // 显式补丁：只落库请求给出的字段；候选配置在事务内校验，
    // 落库失败时回滚数据库并把运行期过滤器一并还原。
    let patch = nuono_runtime::db::RuntimeConfigPatch {
        settings: serde_json::json!({ "log": serde_json::Value::Object(log_patch) }),
        secrets: vec![],
    };
    if let Err(error) = state.config.update_patch(patch).await {
        if requested_filter.is_some() {
            let _ = nuono_runtime::telemetry::reload_filter(&old_filter);
        }
        return ApiResponse::from_err(&error);
    }

    let updated = &state.config.snapshot().await.log;
    nuono_runtime::telemetry::update_retention_policy(updated.retention_days, updated.max_total_mb);
    let filter = requested_filter.unwrap_or(old_filter);
    ApiResponse::ok(LogSettings {
        preset: preset_for(&filter),
        filter,
        levels: LOG_LEVEL_PRESETS,
        retention_days: updated.retention_days,
        max_total_mb: updated.max_total_mb,
    })
}

#[cfg(test)]
mod tests {
    use super::preset_for;

    #[test]
    fn recognizes_only_plain_level_presets() {
        assert_eq!(preset_for("INFO").as_deref(), Some("info"));
        assert_eq!(preset_for("debug").as_deref(), Some("debug"));
        assert_eq!(preset_for("info,nuono_runtime=debug"), None);
    }
}
