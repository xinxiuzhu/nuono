//! AI 服务商真实调用量汇总与总览趋势接口（绝不暴露提示词正文、密钥凭据或未经实测的 Token 估算值）。
use crate::api::input::ApiQuery as Query;
use crate::{AppState, api::ApiResponse};
use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, header},
};
use serde::{Deserialize, Serialize};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/usage", axum::routing::get(get_usage))
        .route("/usage/trend", axum::routing::get(get_usage_trend))
}
#[derive(Deserialize)]
struct UsageQuery {
    #[serde(default = "default_days")]
    days: u32,
}
fn default_days() -> u32 {
    30
}

#[derive(Debug, Default, Deserialize)]
struct UsageTrendQuery {
    /// 统计窗口：`today`（今天）、`yesterday`（昨天）、`week`（7 天）、`month`（30 天），默认 `today`。
    #[serde(default)]
    range: Option<nuono_runtime::service::messages::MessageTrendRange>,
    /// 客户端相对 UTC 的分钟偏移（如东八区为 `480`），缺省时使用服务器本地时区。
    #[serde(default)]
    tz_offset: Option<i32>,
}

#[derive(Serialize)]
struct TokenTrendItem {
    date: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    input_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    output_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    total_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    requests: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    cached_input_eligible_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    cached_input_matched_tokens: i64,
}

#[derive(Serialize)]
struct TokenTrendModelItem {
    model: String,
    name: String,
    provider: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    input_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    output_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    total_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    requests: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    cached_input_eligible_tokens: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    cached_input_matched_tokens: i64,
}

#[derive(Serialize)]
struct TokenTrendResponse {
    ai_enabled: bool,
    items: Vec<TokenTrendItem>,
    models: Vec<TokenTrendModelItem>,
}

async fn get_usage(
    State(state): State<AppState>,
    Query(query): Query<UsageQuery>,
) -> (HeaderMap, crate::api::ApiReply<serde_json::Value>) {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if !matches!(query.days, 7 | 30 | 90) {
        return (
            headers,
            ApiResponse::bad_request("统计天数只支持 7、30 或 90"),
        );
    }
    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        state.db.ai_usage_summary(query.days),
    )
    .await
    {
        Ok(Ok(summary)) => match serde_json::to_value(summary) {
            Ok(value) => ApiResponse::ok(value),
            Err(_) => ApiResponse::internal("AI 用量统计序列化失败"),
        },
        Ok(Err(nuono_runtime::NuonoError::Validation(message))) => {
            ApiResponse::bad_request(message)
        }
        Ok(Err(_)) => ApiResponse::internal("读取 AI 用量统计失败，请稍后重试"),
        Err(_) => ApiResponse::timeout("读取 AI 用量统计超时，请稍后重试"),
    };
    (headers, response)
}

async fn get_usage_trend(
    State(state): State<AppState>,
    Query(query): Query<UsageTrendQuery>,
) -> (HeaderMap, crate::api::ApiReply<TokenTrendResponse>) {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let range = query.range.unwrap_or_default();
    let tz_offset = query
        .tz_offset
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let ai_enabled = state.config.snapshot().await.ai.enabled;
    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        state.db.ai_token_trend(range, tz_offset),
    )
    .await
    {
        Ok(Ok(report)) => ApiResponse::ok(TokenTrendResponse {
            ai_enabled,
            items: report
                .items
                .into_iter()
                .map(|row| TokenTrendItem {
                    date: row.time,
                    input_tokens: row.input_tokens,
                    output_tokens: row.output_tokens,
                    total_tokens: row.total_tokens,
                    requests: row.requests,
                    cached_input_eligible_tokens: row.cached_input_eligible_tokens,
                    cached_input_matched_tokens: row.cached_input_matched_tokens,
                })
                .collect(),
            models: report
                .models
                .into_iter()
                .map(|row| TokenTrendModelItem {
                    model: row.model,
                    name: row.name,
                    provider: row.provider,
                    input_tokens: row.input_tokens,
                    output_tokens: row.output_tokens,
                    total_tokens: row.total_tokens,
                    requests: row.requests,
                    cached_input_eligible_tokens: row.cached_input_eligible_tokens,
                    cached_input_matched_tokens: row.cached_input_matched_tokens,
                })
                .collect(),
        }),
        Ok(Err(nuono_runtime::NuonoError::Validation(message))) => {
            ApiResponse::bad_request(message)
        }
        Ok(Err(_)) => ApiResponse::internal("读取 Token 趋势失败，请稍后重试"),
        Err(_) => ApiResponse::timeout("读取 Token 趋势超时，请稍后重试"),
    };
    (headers, response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_window_is_thirty_days_and_query_requires_an_unsigned_integer() {
        assert_eq!(
            serde_json::from_value::<UsageQuery>(serde_json::json!({}))
                .unwrap()
                .days,
            30
        );
        assert!(serde_json::from_value::<UsageQuery>(serde_json::json!({"days":-1})).is_err());
        assert!(serde_json::from_value::<UsageQuery>(serde_json::json!({"days":7.5})).is_err());
    }
}
