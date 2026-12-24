//! AI 运行配置读取与补丁更新接口。

use axum::extract::State;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::api::ApiResponse;

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::VectorStoreConfigResponse)]
pub struct VectorStoreConfigResponse {
    pub provider: String,
    pub endpoint: String,
    pub collection: String,
    pub timeout_secs: u64,
    pub has_api_key: bool,
    /// 已打码的密钥；完整值不会回显。
    pub api_key: String,
}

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
    /// AI 异常时是否私聊通知站长。
    pub notify_owner_on_error: bool,
    pub provider_fallback_chain: Vec<String>,
    pub judge_fallback_chain: Vec<String>,
    pub provider_auto_fallback: bool,
    pub provider_retry_count: u32,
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
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub rerank_model_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub decision_model_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub image_gen_model_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub video_gen_model_id: Option<i64>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    pub tts_model_id: Option<i64>,
    pub agent_memory_enabled: bool,
    pub agent_memory_policy: serde_json::Value,
    pub agent_memory_auto_extract_enabled: bool,
    pub vector_store: VectorStoreConfigResponse,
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
        notify_owner_on_error: ai.notify_owner_on_error,
        provider_fallback_chain: ai.provider_fallback_chain,
        judge_fallback_chain: ai.judge_fallback_chain,
        provider_auto_fallback: ai.provider_auto_fallback,
        provider_retry_count: ai.provider_retry_count.min(3),
        provider_timeout_secs: ai.provider_timeout_secs,
        provider_health_fuse_enabled: ai.provider_health_fuse_enabled,
        provider_health_window_events: ai.provider_health_window_events,
        provider_health_min_attempts: ai.provider_health_min_attempts,
        provider_health_max_failure_rate: ai.provider_health_max_failure_rate,
        chat_model_alias: ai.chat_model_alias,
        judge_model_alias: ai.judge_model_alias,
        embedding_model_id: ai.embedding_model_id,
        rerank_model_id: ai.rerank_model_id,
        decision_model_id: ai.decision_model_id,
        image_gen_model_id: ai.image_gen_model_id,
        video_gen_model_id: ai.video_gen_model_id,
        tts_model_id: ai.tts_model_id,
        agent_memory_enabled: ai.agent_memory_enabled,
        agent_memory_policy: serde_json::to_value(ai.agent_memory_policy)
            .expect("policy serializes"),
        agent_memory_auto_extract_enabled: ai.agent_memory_auto_extract_enabled,
        vector_store: VectorStoreConfigResponse {
            provider: ai.vector_store.provider.as_str().to_string(),
            endpoint: ai.vector_store.endpoint.clone(),
            collection: ai.vector_store.effective_collection().to_string(),
            timeout_secs: ai.vector_store.effective_timeout_secs(),
            has_api_key: ai
                .vector_store
                .api_key
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
            api_key: ai
                .vector_store
                .api_key
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .map(mask_api_key)
                .unwrap_or_default(),
        },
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

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[schema(as = api::ai::UpdateVectorStorePayload)]
pub struct UpdateVectorStorePayload {
    pub provider: Option<String>,
    pub endpoint: Option<String>,
    pub collection: Option<String>,
    pub timeout_secs: Option<u64>,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    /// 显式清空已保存的向量库 API Key。
    #[serde(default)]
    pub clear_api_key: bool,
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
    #[serde(default)]
    pub notify_owner_on_error: Option<bool>,
    pub provider_fallback_chain: Option<Vec<String>>,
    #[serde(default)]
    pub judge_fallback_chain: Option<Vec<String>>,
    #[serde(default)]
    pub provider_auto_fallback: Option<bool>,
    #[serde(default)]
    pub provider_retry_count: Option<u32>,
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
    /// 显式传入字符串编号以启用冷记忆重排序精排，传入 `null` 清空重排序模型；省略则保持原值。
    #[serde(default)]
    pub rerank_model_id: Option<serde_json::Value>,
    /// 显式传入字符串编号以启用结构化决策模型，传入 `null` 清空；省略则保持原值。
    #[serde(default)]
    pub decision_model_id: Option<serde_json::Value>,
    /// 显式传入字符串编号以启用文生图模型，传入 `null` 清空；省略则保持原值。
    #[serde(default)]
    pub image_gen_model_id: Option<serde_json::Value>,
    /// 显式传入字符串编号以启用文生视频模型，传入 `null` 清空；省略则保持原值。
    #[serde(default)]
    pub video_gen_model_id: Option<serde_json::Value>,
    /// 显式传入字符串编号以启用语音合成（TTS）模型，传入 `null` 清空；省略则保持原值。
    #[serde(default)]
    pub tts_model_id: Option<serde_json::Value>,
    pub agent_memory_enabled: Option<bool>,
    pub agent_memory_policy: Option<serde_json::Value>,
    pub agent_memory_auto_extract_enabled: Option<bool>,
    #[serde(default)]
    pub vector_store: Option<UpdateVectorStorePayload>,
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
) -> Result<nuono_runtime::db::RuntimeConfigPatch, String> {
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
        notify_owner_on_error,
        provider_fallback_chain,
        judge_fallback_chain,
        provider_auto_fallback,
        provider_retry_count,
        provider_timeout_secs,
        provider_health_fuse_enabled,
        provider_health_window_events,
        provider_health_min_attempts,
        provider_health_max_failure_rate,
        chat_model_alias,
        judge_model_alias,
        embedding_model_id,
        rerank_model_id,
        decision_model_id,
        image_gen_model_id,
        video_gen_model_id,
        tts_model_id,
        agent_memory_enabled,
        agent_memory_policy,
        agent_memory_auto_extract_enabled,
        vector_store,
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
    if let Some(v) = notify_owner_on_error {
        insert("notify_owner_on_error", serde_json::json!(v));
    }
    if let Some(v) = provider_fallback_chain {
        insert(
            "provider_fallback_chain",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = judge_fallback_chain {
        insert(
            "judge_fallback_chain",
            serde_json::json!(normalize_policy_list(v)),
        );
    }
    if let Some(v) = provider_auto_fallback {
        insert("provider_auto_fallback", serde_json::json!(v));
    }
    if let Some(v) = provider_retry_count {
        insert("provider_retry_count", serde_json::json!(v.min(3)));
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
    if let Some(v) = rerank_model_id {
        insert("rerank_model_id", v);
    }
    if let Some(v) = decision_model_id {
        insert("decision_model_id", v);
    }
    if let Some(v) = image_gen_model_id {
        insert("image_gen_model_id", v);
    }
    if let Some(v) = video_gen_model_id {
        insert("video_gen_model_id", v);
    }
    if let Some(v) = tts_model_id {
        insert("tts_model_id", v);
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
    if let Some(vs) = vector_store {
        let mut vs_map = serde_json::Map::new();
        if let Some(provider) = vs.provider {
            let normalized = provider.trim();
            match normalized {
                "builtin" | "qdrant" => {
                    vs_map.insert("provider".into(), serde_json::json!(normalized));
                }
                _ => {
                    return Err(format!(
                        "无效的向量存储类型 `{normalized}`，仅支持 builtin 或 qdrant"
                    ));
                }
            }
        }
        if let Some(endpoint) = vs.endpoint {
            vs_map.insert(
                "endpoint".into(),
                serde_json::json!(endpoint.trim().trim_end_matches('/')),
            );
        }
        if let Some(collection) = vs.collection {
            let trimmed = collection.trim();
            let final_name = if trimmed.is_empty() {
                nuono_app::vector_store::DEFAULT_QDRANT_COLLECTION
            } else {
                trimmed
            };
            vs_map.insert("collection".into(), serde_json::json!(final_name));
        }
        if let Some(timeout_secs) = vs.timeout_secs {
            vs_map.insert(
                "timeout_secs".into(),
                serde_json::json!(timeout_secs.clamp(1, 60)),
            );
        }
        if vs.clear_api_key {
            secrets.push((
                nuono_app::vector_store::VECTOR_STORE_API_KEY_SECRET.into(),
                None,
            ));
        } else if let Some(key) = vs.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() && !trimmed.contains("****") {
                secrets.push((
                    nuono_app::vector_store::VECTOR_STORE_API_KEY_SECRET.into(),
                    Some(trimmed.to_string()),
                ));
            }
        }
        if !vs_map.is_empty() {
            insert("vector_store", serde_json::Value::Object(vs_map));
        }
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

    Ok(nuono_runtime::db::RuntimeConfigPatch {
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
    #[serde(default)]
    pub window_secs: Option<u64>,
    #[serde(default)]
    pub window_tokens: Option<u64>,
    #[serde(default)]
    pub window_requests: Option<u64>,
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
        window_secs: body.window_secs,
        window_tokens: body.window_tokens,
        window_requests: body.window_requests,
    };
    let saved = match state.db.set_default_user_ai_quota(&limits).await {
        Ok(saved) => saved,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let _ = nuono_runtime::audit::record_event(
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

/// GET /api/ai/default-group-quota
///
/// 读取全站默认群组 AI 周期配额（未单独配置单群配额的群组自动继承）。
#[utoipa::path(
    get,
    path = "/default-group-quota",
    operation_id = "ai_get_default_group_quota",
    tag = "ai",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<crate::api::docs::AnyJson>))
)]
pub(super) async fn get_default_group_quota(
    State(state): State<AppState>,
) -> crate::api::ApiReply<serde_json::Value> {
    match state.db.get_default_group_ai_quota_limits().await {
        Ok(limits) => ApiResponse::ok(serde_json::json!({
            "limits": limits,
            "usage": nuono_app::entitlement::AiTokenQuotaUsage::default(),
        })),
        Err(error) => ApiResponse::from_err(&error),
    }
}

/// PUT /api/ai/default-group-quota
///
/// 更新或清空全站默认群组 AI 周期配额（支持自然周期与自定义滚动窗口）。
#[utoipa::path(
    put,
    path = "/default-group-quota",
    operation_id = "ai_set_default_group_quota",
    tag = "ai",
    request_body = SetDefaultUserQuotaPayload,
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<crate::api::docs::AnyJson>))
)]
pub(super) async fn set_default_group_quota(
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
        window_secs: body.window_secs,
        window_tokens: body.window_tokens,
        window_requests: body.window_requests,
    };
    let saved = match state.db.set_default_group_ai_quota(&limits).await {
        Ok(saved) => saved,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "ai.default_group_quota_changed",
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

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[schema(as = api::ai::TestVectorStorePayload)]
pub struct TestVectorStorePayload {
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::ai::VectorStoreTestResponse)]
pub struct VectorStoreTestResponse {
    pub latency_ms: u64,
    pub collection_exists: bool,
    pub points_count: Option<u64>,
    pub vector_size: Option<usize>,
    pub detail: String,
}

/// POST /api/ai/vector-store/test
///
/// 使用草稿或已保存的 Qdrant 接入参数测试连通性与集合状态（支持 Qdrant Cloud 与自部署实例）。
#[utoipa::path(
    post,
    path = "/vector-store/test",
    operation_id = "ai_test_vector_store",
    tag = "ai",
    request_body = TestVectorStorePayload,
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<VectorStoreTestResponse>))
)]
pub(super) async fn test_vector_store(
    State(state): State<AppState>,
    crate::api::input::ApiJson(body): crate::api::input::ApiJson<TestVectorStorePayload>,
) -> crate::api::ApiReply<VectorStoreTestResponse> {
    use nuono_app::vector_store::{
        MemoryVectorStorePort, VectorStoreProvider, VectorStoreSettings,
    };

    let saved = state.config.snapshot().await.ai.vector_store.clone();
    let endpoint = body
        .endpoint
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| saved.endpoint.clone());
    let collection = body
        .collection
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| saved.effective_collection().to_string());
    let timeout_secs = body
        .timeout_secs
        .unwrap_or_else(|| saved.effective_timeout_secs())
        .clamp(1, 60);
    let api_key = if body.clear_api_key {
        None
    } else if let Some(raw) = body.api_key {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains("****") {
            saved.api_key
        } else {
            Some(trimmed.to_string())
        }
    } else {
        saved.api_key
    };

    let candidate = VectorStoreSettings {
        provider: VectorStoreProvider::Qdrant,
        endpoint,
        collection,
        api_key,
        timeout_secs,
    };
    if let Err(error) = candidate.validate() {
        return ApiResponse::from_err(&error);
    }

    let store = nuono_runtime::ai::vector_store::QdrantVectorStore::new();
    match store.test_connection(&candidate).await {
        Ok(report) => ApiResponse::ok(VectorStoreTestResponse {
            latency_ms: report.latency_ms,
            collection_exists: report.collection_exists,
            points_count: report.points_count,
            vector_size: report.vector_size,
            detail: report.detail,
        }),
        Err(error) => ApiResponse::from_err(&error),
    }
}
