//! AI 运行配置读取与补丁更新接口。

use axum::extract::State;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::api::ApiResponse;

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::AiConfigResponse)]
pub struct AiConfigResponse {
    /// 全局默认 AI 回复呈现策略；角色卡显式指定回复方式时优先于此默认值。
    pub output: serde_json::Value,
    pub provider: String,
    pub model: String,
    /// 已打码的密钥；完整值不会回显。
    pub api_key: String,
    pub endpoint: Option<String>,
    pub temperature: f32,
    pub max_tokens: u32,
    pub run_max_rounds: u32,
    pub run_max_tool_calls: u32,
    pub run_max_tokens: u64,
    pub run_timeout_secs: u64,
    /// 全站 AI 总开关。
    pub enabled: bool,
    /// 机器人自动回复子开关。
    pub reply_enabled: bool,
    pub provider_fallback_chain: Vec<String>,
    pub provider_timeout_secs: u64,
    pub provider_health_fuse_enabled: bool,
    pub provider_health_window_events: u64,
    pub provider_health_min_attempts: u64,
    pub provider_health_max_failure_rate: f32,
    pub chat_model_alias: String,
    pub judge_model_alias: String,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub embedding_model_id: Option<i64>,
    pub agent_memory_enabled: bool,
    pub agent_memory_policy: serde_json::Value,
    pub agent_memory_auto_extract_enabled: bool,
    pub agent_autonomy: String,
    pub agent_allowed_platforms: Vec<String>,
    pub agent_denied_platforms: Vec<String>,
    pub agent_allowed_tools: Vec<String>,
    pub agent_denied_tools: Vec<String>,
    pub agent_allowed_plugins: Vec<String>,
    pub agent_denied_plugins: Vec<String>,
}

pub(super) fn mask_api_key(key: &str) -> String {
    if key.chars().count() <= 8 {
        "****".to_string()
    } else {
        let head: String = key.chars().take(4).collect();
        let tail: String = key
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{head}****{tail}")
    }
}

#[utoipa::path(
    get,
    path = "/config",
    operation_id = "ai_get_ai_config",
    tag = "ai",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<AiConfigResponse>))
)]
pub(super) async fn get_ai_config(
    State(state): State<AppState>,
) -> crate::api::ApiReply<AiConfigResponse> {
    let cfg = state.config.get().await;
    let ai = cfg.ai;
    ApiResponse::ok(AiConfigResponse {
        output: serde_json::to_value(ai.output).expect("output settings serialize"),
        provider: ai.provider,
        model: ai.model,
        api_key: ai.api_key.as_deref().map(mask_api_key).unwrap_or_default(),
        endpoint: ai.endpoint,
        temperature: ai.temperature,
        max_tokens: if ai.max_tokens == 0 {
            2048
        } else {
            ai.max_tokens
        },
        run_max_rounds: ai.run_max_rounds.clamp(1, 100),
        run_max_tool_calls: ai.run_max_tool_calls.clamp(1, 256),
        run_max_tokens: ai.run_max_tokens.clamp(1_000, 2_000_000),
        run_timeout_secs: ai.run_timeout_secs.clamp(10, 900),
        enabled: ai.enabled,
        reply_enabled: ai.reply_enabled,
        provider_fallback_chain: ai.provider_fallback_chain,
        provider_timeout_secs: ai.provider_timeout_secs,
        provider_health_fuse_enabled: ai.provider_health_fuse_enabled,
        provider_health_window_events: ai.provider_health_window_events,
        provider_health_min_attempts: ai.provider_health_min_attempts,
        provider_health_max_failure_rate: ai.provider_health_max_failure_rate,
        chat_model_alias: ai.chat_model_alias,
        judge_model_alias: ai.judge_model_alias,
        embedding_model_id: ai.embedding_model_id,
        agent_memory_enabled: ai.agent_memory_enabled,
        agent_memory_policy: serde_json::to_value(ai.agent_memory_policy)
            .expect("policy serializes"),
        agent_memory_auto_extract_enabled: ai.agent_memory_auto_extract_enabled,
        agent_autonomy: if ai.agent_autonomy.is_empty() {
            "reply_only".to_string()
        } else {
            ai.agent_autonomy.clone()
        },
        agent_allowed_platforms: ai.agent_allowed_platforms,
        agent_denied_platforms: ai.agent_denied_platforms,
        agent_allowed_tools: ai.agent_allowed_tools,
        agent_denied_tools: ai.agent_denied_tools,
        agent_allowed_plugins: ai.agent_allowed_plugins,
        agent_denied_plugins: ai.agent_denied_plugins,
    })
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::ai::UpdateAiConfigPayload)]
pub struct UpdateAiConfigPayload {
    /// 显式更新输出策略；mode 为 complete/native/segmented，省略字段保留存储值。
    pub output: Option<serde_json::Value>,
    pub provider: Option<String>,
    pub model: Option<String>,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    pub endpoint: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub run_max_rounds: Option<u32>,
    pub run_max_tool_calls: Option<u32>,
    pub run_max_tokens: Option<u64>,
    pub run_timeout_secs: Option<u64>,
    pub enabled: Option<bool>,
    pub reply_enabled: Option<bool>,
    pub provider_fallback_chain: Option<Vec<String>>,
    pub provider_timeout_secs: Option<u64>,
    pub provider_health_fuse_enabled: Option<bool>,
    pub provider_health_window_events: Option<u64>,
    pub provider_health_min_attempts: Option<u64>,
    pub provider_health_max_failure_rate: Option<f32>,
    pub chat_model_alias: Option<String>,
    pub judge_model_alias: Option<String>,
    /// 显式传入字符串编号以启用语义检索，传入 `null` 清空嵌入模型；省略则保持原值。
    #[serde(default)]
    pub embedding_model_id: Option<serde_json::Value>,
    pub agent_memory_enabled: Option<bool>,
    pub agent_memory_policy: Option<serde_json::Value>,
    pub agent_memory_auto_extract_enabled: Option<bool>,
    pub agent_autonomy: Option<String>,
    pub agent_allowed_platforms: Option<Vec<String>>,
    pub agent_denied_platforms: Option<Vec<String>>,
    pub agent_allowed_tools: Option<Vec<String>>,
    pub agent_denied_tools: Option<Vec<String>>,
    pub agent_allowed_plugins: Option<Vec<String>>,
    pub agent_denied_plugins: Option<Vec<String>>,
}

/// 把 AI 设置请求转成显式补丁：请求给出的字段才落库。
///
/// `ai.api_key` 是密钥，走 `runtime_secrets`；读取接口回显打码值（含 `****`），原样回传
/// 或留空表示保持不变，清除密钥请走 `/config/secrets`。其余字段执行范围夹取、空白裁剪、
/// 去重与自治等级合法性校验；遇到非法自治等级时返回错误，避免静默降级覆盖原配置。
pub(super) fn build_ai_config_patch(
    body: UpdateAiConfigPayload,
) -> Result<nuono_core::db::RuntimeConfigPatch, String> {
    let UpdateAiConfigPayload {
        output,
        provider,
        model,
        api_key,
        endpoint,
        temperature,
        max_tokens,
        run_max_rounds,
        run_max_tool_calls,
        run_max_tokens,
        run_timeout_secs,
        enabled,
        reply_enabled,
        provider_fallback_chain,
        provider_timeout_secs,
        provider_health_fuse_enabled,
        provider_health_window_events,
        provider_health_min_attempts,
        provider_health_max_failure_rate,
        chat_model_alias,
        judge_model_alias,
        embedding_model_id,
        agent_memory_enabled,
        agent_memory_policy,
        agent_memory_auto_extract_enabled,
        agent_autonomy,
        agent_allowed_platforms,
        agent_denied_platforms,
        agent_allowed_tools,
        agent_denied_tools,
        agent_allowed_plugins,
        agent_denied_plugins,
    } = body;

    let mut secrets: Vec<(String, Option<String>)> = Vec::new();
    if let Some(v) = api_key
        && !v.contains("****")
        && !v.is_empty()
    {
        secrets.push(("ai.api_key".into(), Some(v)));
    }

    let mut ai = serde_json::Map::new();
    let mut insert = |key: &str, value: serde_json::Value| {
        ai.insert(key.to_string(), value);
    };
    if let Some(v) = provider {
        insert("provider", serde_json::json!(v));
    }
    if let Some(v) = model {
        insert("model", serde_json::json!(v));
    }
    if let Some(v) = endpoint {
        insert("endpoint", serde_json::json!(v));
    }
    if let Some(v) = temperature {
        insert("temperature", serde_json::json!(v.clamp(0.0, 2.0)));
    }
    if let Some(v) = max_tokens {
        insert("max_tokens", serde_json::json!(v.max(1)));
    }
    if let Some(v) = run_max_rounds {
        insert("run_max_rounds", serde_json::json!(v.clamp(1, 100)));
    }
    if let Some(v) = run_max_tool_calls {
        insert("run_max_tool_calls", serde_json::json!(v.clamp(1, 256)));
    }
    if let Some(v) = run_max_tokens {
        insert(
            "run_max_tokens",
            serde_json::json!(v.clamp(1_000, 2_000_000)),
        );
    }
    if let Some(v) = run_timeout_secs {
        insert("run_timeout_secs", serde_json::json!(v.clamp(10, 900)));
    }
    if let Some(v) = enabled {
        insert("enabled", serde_json::json!(v));
    }
    if let Some(v) = reply_enabled {
        insert("reply_enabled", serde_json::json!(v));
    }
    if let Some(v) = provider_fallback_chain {
        insert(
            "provider_fallback_chain",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = provider_timeout_secs {
        insert("provider_timeout_secs", serde_json::json!(v.clamp(1, 300)));
    }
    if let Some(v) = provider_health_fuse_enabled {
        insert("provider_health_fuse_enabled", serde_json::json!(v));
    }
    if let Some(v) = provider_health_window_events {
        insert(
            "provider_health_window_events",
            serde_json::json!(v.clamp(50, 1000)),
        );
    }
    if let Some(v) = provider_health_min_attempts {
        insert(
            "provider_health_min_attempts",
            serde_json::json!(v.clamp(1, 100)),
        );
    }
    if let Some(v) = provider_health_max_failure_rate {
        insert(
            "provider_health_max_failure_rate",
            serde_json::json!(v.clamp(0.0, 1.0)),
        );
    }
    if let Some(v) = chat_model_alias {
        insert("chat_model_alias", serde_json::json!(v.trim()));
    }
    if let Some(v) = judge_model_alias {
        insert("judge_model_alias", serde_json::json!(v.trim()));
    }
    if let Some(v) = embedding_model_id {
        insert("embedding_model_id", v);
    }

    if let Some(v) = agent_memory_enabled {
        insert("agent_memory_enabled", serde_json::json!(v));
    }
    if let Some(v) = output {
        insert("output", v);
    }
    if let Some(v) = agent_memory_policy {
        insert("agent_memory_policy", v);
    }
    if let Some(v) = agent_memory_auto_extract_enabled {
        insert("agent_memory_auto_extract_enabled", serde_json::json!(v));
    }
    if let Some(v) = agent_autonomy {
        let normalized = v.trim();
        match normalized {
            "reply_only" | "low_risk_tools" | "approved_tools" | "admin_approved" => {
                insert("agent_autonomy", serde_json::json!(normalized));
            }
            _ => {
                return Err(format!(
                    "无效的自治等级 `{normalized}`，仅支持 reply_only、low_risk_tools、approved_tools 或 admin_approved"
                ));
            }
        }
    }
    if let Some(v) = agent_allowed_platforms {
        insert(
            "agent_allowed_platforms",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = agent_denied_platforms {
        insert(
            "agent_denied_platforms",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = agent_allowed_tools {
        insert(
            "agent_allowed_tools",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = agent_denied_tools {
        insert(
            "agent_denied_tools",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = agent_allowed_plugins {
        insert(
            "agent_allowed_plugins",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = agent_denied_plugins {
        insert(
            "agent_denied_plugins",
            serde_json::json!(normalize_policy_list(v)),
        );
    }

    Ok(nuono_core::db::RuntimeConfigPatch {
        settings: serde_json::json!({ "ai": serde_json::Value::Object(ai) }),
        secrets,
    })
}

#[utoipa::path(
    post,
    path = "/config",
    operation_id = "ai_update_ai_config",
    tag = "ai",
    request_body = UpdateAiConfigPayload,
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<crate::api::docs::Empty>))
)]
pub(super) async fn update_ai_config(
    State(state): State<AppState>,
    crate::api::input::ApiJson(body): crate::api::input::ApiJson<UpdateAiConfigPayload>,
) -> crate::api::ApiReply<()> {
    let patch = match build_ai_config_patch(body) {
        Ok(patch) => patch,
        Err(message) => return ApiResponse::bad_request(message),
    };
    match state.config.update_patch(patch).await {
        Ok(()) => {
            if state.config.snapshot().await.ai.enabled {
                let _ = state.db.seed_default_ai_persona_once().await;
            }
            ApiResponse::ok(())
        }
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub(super) fn normalize_policy_list(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[schema(as = api::ai::SetDefaultUserQuotaPayload)]
pub(super) struct SetDefaultUserQuotaPayload {
    #[serde(default)]
    pub minute_tokens: Option<u64>,
    #[serde(default)]
    pub hour_tokens: Option<u64>,
    #[serde(default)]
    pub day_tokens: Option<u64>,
    #[serde(default)]
    pub month_tokens: Option<u64>,
    #[serde(default)]
    pub minute_requests: Option<u64>,
    #[serde(default)]
    pub hour_requests: Option<u64>,
    #[serde(default)]
    pub day_requests: Option<u64>,
    #[serde(default)]
    pub month_requests: Option<u64>,
}

/// GET /api/ai/default-user-quota
///
/// 读取全站默认用户 AI 周期配额（未单独配置个人限额的账号自动继承）。
#[utoipa::path(
    get,
    path = "/default-user-quota",
    operation_id = "ai_get_default_user_quota",
    tag = "ai",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<crate::api::docs::AnyJson>))
)]
pub(super) async fn get_default_user_quota(
    State(state): State<AppState>,
) -> crate::api::ApiReply<serde_json::Value> {
    match state.db.get_default_user_ai_quota_limits().await {
        Ok(limits) => ApiResponse::ok(serde_json::json!({
            "limits": limits,
            "usage": nuono_app::entitlement::AiTokenQuotaUsage::default(),
        })),
        Err(error) => ApiResponse::from_err(&error),
    }
}

/// PUT /api/ai/default-user-quota
///
/// 更新或清空全站默认用户 AI 周期配额（支持按次数或按 Token 预算控额）。
#[utoipa::path(
    put,
    path = "/default-user-quota",
    operation_id = "ai_set_default_user_quota",
    tag = "ai",
    request_body = SetDefaultUserQuotaPayload,
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<crate::api::docs::AnyJson>))
)]
pub(super) async fn set_default_user_quota(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiJson(body): crate::api::input::ApiJson<SetDefaultUserQuotaPayload>,
) -> crate::api::ApiReply<serde_json::Value> {
    let limits = nuono_app::entitlement::AiTokenQuotaLimits {
        minute_tokens: body.minute_tokens,
        hour_tokens: body.hour_tokens,
        day_tokens: body.day_tokens,
        month_tokens: body.month_tokens,
        minute_requests: body.minute_requests,
        hour_requests: body.hour_requests,
        day_requests: body.day_requests,
        month_requests: body.month_requests,
    };
    let saved = match state.db.set_default_user_ai_quota(&limits).await {
        Ok(saved) => saved,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let _ = nuono_core::audit::record_event(
        &state.db,
        "ai.default_user_quota_changed",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "limits": saved,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(serde_json::json!({
        "limits": saved,
        "usage": nuono_app::entitlement::AiTokenQuotaUsage::default(),
    }))
}
