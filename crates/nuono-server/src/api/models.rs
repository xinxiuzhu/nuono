//! AI 模型渠道、模型目录、远端探测与按能力分流的连通性测试 API。
//!
//! 返回值始终掩码 API Key，更新请求中的掩码占位符不会覆盖已存密钥。远端模型探测
//! 只接受 HTTPS 且拒绝显式的本机/私网 IP；生产环境仍应通过出口代理、DNS 策略和网络
//! ACL 防止域名重绑定或受控域名解析到内部地址。

use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{FromRef, Query, State};
use nuono_app::model_catalog::{
    AiModelRecord, AiProviderRecord, CreateAiModel, CreateAiProvider, ModelCapability, ModelChange,
    ModelProfile, ProviderChange, UpdateAiModel, UpdateAiProvider,
};
use nuono_runtime::db::Database;
use nuono_runtime::error::NuonoError;
use nuono_runtime::service::ai_models::test_model_connection;
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::input::{ApiJson as Json, ApiPath as Path};
use crate::AppState;
use crate::api::{ApiReply, ApiResponse};

#[derive(Clone)]
struct ModelState {
    db: nuono_runtime::db::Database,
    config: Arc<nuono_runtime::config::ConfigManager>,
}

impl FromRef<AppState> for ModelState {
    fn from_ref(state: &AppState) -> Self {
        Self {
            db: state.db.clone(),
            config: state.config.clone(),
        }
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list_providers, create_provider))
        .routes(routes!(get_provider, update_provider, delete_provider))
        .routes(routes!(fetch_saved_provider_models))
        .routes(routes!(list_models, create_model))
        .routes(routes!(list_provider_health))
        .routes(routes!(fetch_provider_models))
        .routes(routes!(get_model, update_model, delete_model))
        .routes(routes!(test_model))
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::models::AiProviderResponse)]
pub struct AiProviderResponse {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub id: i64,
    pub name: String,
    pub vendor: String,
    pub protocol: String,
    pub base_url: String,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    pub has_api_key: bool,
    pub enabled: bool,
    pub model_count: i64,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::models::AiModelResponse)]
pub struct AiModelResponse {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub id: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub provider_id: i64,
    pub provider_name: String,
    pub vendor: String,
    pub protocol: String,
    pub provider_protocol: String,
    pub protocol_override: Option<String>,
    pub reasoning_effort: Option<String>,
    pub supports_vision: bool,
    pub supports_audio: bool,
    pub supports_video: bool,
    pub supports_tools: bool,
    pub max_concurrency: Option<u32>,
    pub context_window: Option<u32>,
    pub base_url: String,
    pub provider_enabled: bool,
    pub has_api_key: bool,
    pub name: String,
    pub model_id: String,
    pub capability: String,
    pub enabled: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::models::ModelTestResponse)]
pub struct ModelTestResponse {
    pub capability: String,
    pub latency_ms: u64,
    pub detail: String,
}

fn mask_api_key(key: &Option<String>) -> String {
    match key {
        // 按字符切片，避免非 ASCII 密钥在字节边界 panic。
        Some(k) if k.chars().count() > 8 => {
            let head: String = k.chars().take(4).collect();
            let tail: String = k
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}****{tail}")
        }
        Some(k) if !k.trim().is_empty() => "****".to_string(),
        _ => String::new(),
    }
}

fn provider_to_response(p: &AiProviderRecord) -> AiProviderResponse {
    let has_api_key = p
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty());
    AiProviderResponse {
        id: p.id,
        name: p.name.clone(),
        vendor: p.vendor.clone(),
        protocol: p.protocol.clone(),
        base_url: p.base_url.clone(),
        api_key: Some(mask_api_key(&p.api_key)),
        has_api_key,
        enabled: p.enabled,
        model_count: p.model_count,
        created_at: p.created_at.map(nuono_runtime::clock::format_wire_ts),
        updated_at: p.updated_at.map(nuono_runtime::clock::format_wire_ts),
    }
}

fn model_to_response(m: &AiModelRecord) -> AiModelResponse {
    AiModelResponse {
        id: m.id,
        provider_id: m.provider_id,
        provider_name: m.provider_name.clone(),
        vendor: m.vendor.clone(),
        protocol: m.protocol.clone(),
        provider_protocol: m.provider_protocol.clone(),
        protocol_override: m.protocol_override.clone(),
        reasoning_effort: m.reasoning_effort.clone(),
        supports_vision: m.supports_vision,
        supports_audio: m.supports_audio,
        supports_video: m.supports_video,
        supports_tools: m.supports_tools,
        max_concurrency: m.max_concurrency,
        context_window: m.context_window,
        base_url: m.base_url.clone(),
        provider_enabled: m.provider_enabled,
        has_api_key: m
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty()),
        name: m.name.clone(),
        model_id: m.model_id.clone(),
        capability: m.capability.as_str().to_string(),
        enabled: m.enabled,
        created_at: m.created_at.map(nuono_runtime::clock::format_wire_ts),
        updated_at: m.updated_at.map(nuono_runtime::clock::format_wire_ts),
    }
}

// ==================== 渠道管理 ====================

#[utoipa::path(
    get,
    path = "/providers",
    operation_id = "models_list_providers",
    tag = "models",
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<Vec<AiProviderResponse>>))
)]
async fn list_providers(State(state): State<ModelState>) -> ApiReply<Vec<AiProviderResponse>> {
    match state.db.list_ai_providers().await {
        Ok(providers) => ApiResponse::ok(providers.iter().map(provider_to_response).collect()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::models::CreateProviderPayload)]
pub struct CreateProviderPayload {
    pub name: String,
    #[serde(default = "default_vendor")]
    pub vendor: String,
    #[serde(default = "default_protocol")]
    pub protocol: String,
    pub base_url: String,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    pub enabled: Option<bool>,
}

fn default_vendor() -> String {
    "custom".to_string()
}

fn default_protocol() -> String {
    "openai_compatible".to_string()
}

#[utoipa::path(
    post,
    path = "/providers",
    operation_id = "models_create_provider",
    tag = "models",
    request_body = CreateProviderPayload,
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiProviderResponse>))
)]
async fn create_provider(
    State(state): State<ModelState>,
    Json(body): Json<CreateProviderPayload>,
) -> ApiReply<AiProviderResponse> {
    match state
        .config
        .change_ai_provider(
            ProviderChange::Create {
                input: CreateAiProvider {
                    name: &body.name,
                    vendor: &body.vendor,
                    protocol: &body.protocol,
                    base_url: &body.base_url,
                    api_key: body.api_key.as_deref(),
                },
                enabled: body.enabled.unwrap_or(true),
            },
            Default::default(),
        )
        .await
    {
        Ok(Some(provider)) => ApiResponse::ok(provider_to_response(&provider)),
        Ok(None) => ApiResponse::from_err(&NuonoError::Internal("创建渠道未返回记录".into())),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    get,
    path = "/providers/{id}",
    operation_id = "models_get_provider",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiProviderResponse>))
)]
async fn get_provider(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
) -> ApiReply<AiProviderResponse> {
    match state.db.get_ai_provider(id).await {
        Ok(Some(provider)) => ApiResponse::ok(provider_to_response(&provider)),
        Ok(None) => ApiResponse::from_err(&NuonoError::NotFound(format!("渠道 #{id}"))),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::models::UpdateProviderPayload)]
pub struct UpdateProviderPayload {
    pub name: Option<String>,
    pub vendor: Option<String>,
    pub protocol: Option<String>,
    pub base_url: Option<String>,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    pub enabled: Option<bool>,
}

#[utoipa::path(
    put,
    path = "/providers/{id}",
    operation_id = "models_update_provider",
    tag = "models",
    request_body = UpdateProviderPayload,
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiProviderResponse>))
)]
async fn update_provider(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateProviderPayload>,
) -> ApiReply<AiProviderResponse> {
    let api_key = body
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty() && !key.contains("****"));
    match state
        .config
        .change_ai_provider(
            ProviderChange::Update {
                id,
                patch: UpdateAiProvider {
                    name: body.name.as_deref(),
                    vendor: body.vendor.as_deref(),
                    protocol: body.protocol.as_deref(),
                    base_url: body.base_url.as_deref(),
                    api_key,
                    enabled: body.enabled,
                },
            },
            Default::default(),
        )
        .await
    {
        Ok(Some(provider)) => ApiResponse::ok(provider_to_response(&provider)),
        Ok(None) => ApiResponse::from_err(&NuonoError::Internal("更新渠道未返回记录".into())),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    delete,
    path = "/providers/{id}",
    operation_id = "models_delete_provider",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<super::docs::Empty>))
)]
async fn delete_provider(State(state): State<ModelState>, Path(id): Path<i64>) -> ApiReply<()> {
    match state
        .config
        .change_ai_provider(ProviderChange::Delete { id }, Default::default())
        .await
    {
        Ok(_) => ApiResponse::ok(()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    post,
    path = "/providers/{id}/fetch",
    operation_id = "models_fetch_saved_provider_models",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<Vec<ProviderModelItem>>))
)]
async fn fetch_saved_provider_models(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
) -> ApiReply<Vec<ProviderModelItem>> {
    let provider = match state.db.get_ai_provider(id).await {
        Ok(Some(provider)) => provider,
        Ok(None) => return ApiResponse::from_err(&NuonoError::NotFound(format!("渠道 #{id}"))),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let base_url = match validate_provider_base_url(&provider.base_url) {
        Ok(url) => url,
        Err(error) => return ApiResponse::bad_request(error),
    };
    let Some(api_key) = provider
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    else {
        return ApiResponse::from_err(&NuonoError::Validation("该渠道尚未配置 API Key".into()));
    };
    fetch_remote_model_list(&base_url, api_key, &provider.protocol).await
}

// ==================== 模型目录与测试 ====================

#[derive(Debug, Deserialize, Default)]
struct ListModelsQuery {
    capability: Option<String>,
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "models_list_models",
    tag = "models",
    params(("capability" = Option<String>, Query, description = "按模型能力过滤：chat / embedding / stt / tts / rerank")),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<Vec<AiModelResponse>>))
)]
async fn list_models(
    State(state): State<ModelState>,
    Query(query): Query<ListModelsQuery>,
) -> ApiReply<Vec<AiModelResponse>> {
    let filter = match query
        .capability
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ModelCapability::from_str(raw) {
            Ok(cap) => Some(cap),
            Err(error) => return ApiResponse::from_err(&error),
        },
        None => None,
    };
    match state.db.list_ai_models().await {
        Ok(models) => ApiResponse::ok(
            models
                .iter()
                .filter(|model| filter.is_none_or(|cap| model.capability == cap))
                .map(model_to_response)
                .collect(),
        ),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    get,
    path = "/provider-health",
    operation_id = "models_list_provider_health",
    tag = "models",
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<Vec<super::docs::ProviderHealthSchema>>))
)]
async fn list_provider_health(
    State(state): State<ModelState>,
) -> ApiReply<Vec<nuono_runtime::audit::ProviderHealthRecord>> {
    match nuono_runtime::audit::list_provider_health(&state.db, 500).await {
        Ok(records) => ApiResponse::ok(records),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    get,
    path = "/{id}",
    operation_id = "models_get_model",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiModelResponse>))
)]
async fn get_model(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
) -> ApiReply<AiModelResponse> {
    match state.db.get_ai_model(id).await {
        Ok(Some(model)) => ApiResponse::ok(model_to_response(&model)),
        Ok(None) => ApiResponse::from_err(&NuonoError::NotFound(format!("模型 #{id}"))),
        Err(error) => ApiResponse::from_err(&error),
    }
}

fn deserialize_patch_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(Some(
        value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
    ))
}

fn deserialize_patch_u32<'de, D>(deserializer: D) -> Result<Option<Option<u32>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<u32>::deserialize(deserializer)?;
    Ok(Some(value))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::models::CreateModelPayload)]
pub struct CreateModelPayload {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    #[schema(value_type = String)]
    pub provider_id: i64,
    pub name: String,
    pub model_id: String,
    #[serde(default = "default_capability")]
    pub capability: String,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub protocol_override: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub supports_audio: Option<bool>,
    #[serde(default)]
    pub supports_video: Option<bool>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    #[serde(default)]
    pub context_window: Option<u32>,
}

fn default_capability() -> String {
    ModelCapability::Chat.as_str().to_string()
}

#[utoipa::path(
    post,
    path = "/",
    operation_id = "models_create_model",
    tag = "models",
    request_body = CreateModelPayload,
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiModelResponse>))
)]
async fn create_model(
    State(state): State<ModelState>,
    Json(body): Json<CreateModelPayload>,
) -> ApiReply<AiModelResponse> {
    let capability = match ModelCapability::from_str(&body.capability) {
        Ok(cap) => cap,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let defaults = ModelProfile::default();
    match state
        .config
        .change_ai_model(
            ModelChange::Create {
                input: CreateAiModel {
                    provider_id: body.provider_id,
                    name: &body.name,
                    model_id: &body.model_id,
                    capability,
                    profile: ModelProfile {
                        protocol_override: body.protocol_override,
                        reasoning_effort: body.reasoning_effort,
                        supports_vision: body.supports_vision.unwrap_or(defaults.supports_vision),
                        supports_audio: body.supports_audio.unwrap_or(defaults.supports_audio),
                        supports_video: body.supports_video.unwrap_or(defaults.supports_video),
                        supports_tools: body.supports_tools.unwrap_or(defaults.supports_tools),
                        max_concurrency: body.max_concurrency,
                        context_window: body.context_window,
                    },
                },
                enabled: body.enabled.unwrap_or(true),
            },
            Default::default(),
        )
        .await
    {
        Ok(Some(model)) => ApiResponse::ok(model_to_response(&model)),
        Ok(None) => ApiResponse::from_err(&NuonoError::Internal("创建模型未返回记录".into())),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::models::UpdateModelPayload)]
pub struct UpdateModelPayload {
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    #[serde(default)]
    pub provider_id: Option<i64>,
    pub name: Option<String>,
    pub model_id: Option<String>,
    pub capability: Option<String>,
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[schema(value_type = Option<String>)]
    pub protocol_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[schema(value_type = Option<String>)]
    pub reasoning_effort: Option<Option<String>>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub supports_audio: Option<bool>,
    #[serde(default)]
    pub supports_video: Option<bool>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch_u32")]
    #[schema(value_type = Option<u32>)]
    pub max_concurrency: Option<Option<u32>>,
    #[serde(default, deserialize_with = "deserialize_patch_u32")]
    #[schema(value_type = Option<u32>)]
    pub context_window: Option<Option<u32>>,
}

#[utoipa::path(
    put,
    path = "/{id}",
    operation_id = "models_update_model",
    tag = "models",
    request_body = UpdateModelPayload,
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<AiModelResponse>))
)]
async fn update_model(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateModelPayload>,
) -> ApiReply<AiModelResponse> {
    let capability = match body.capability.as_deref() {
        Some(raw) => match ModelCapability::from_str(raw) {
            Ok(cap) => Some(cap),
            Err(error) => return ApiResponse::from_err(&error),
        },
        None => None,
    };
    let protocol_override = body
        .protocol_override
        .as_ref()
        .map(|inner| inner.as_deref());
    let reasoning_effort = body.reasoning_effort.as_ref().map(|inner| inner.as_deref());
    match state
        .config
        .change_ai_model(
            ModelChange::Update {
                id,
                patch: UpdateAiModel {
                    provider_id: body.provider_id,
                    name: body.name.as_deref(),
                    model_id: body.model_id.as_deref(),
                    capability,
                    enabled: body.enabled,
                    protocol_override,
                    reasoning_effort,
                    supports_vision: body.supports_vision,
                    supports_audio: body.supports_audio,
                    supports_video: body.supports_video,
                    supports_tools: body.supports_tools,
                    max_concurrency: body.max_concurrency,
                    context_window: body.context_window,
                },
            },
            Default::default(),
        )
        .await
    {
        Ok(Some(model)) => ApiResponse::ok(model_to_response(&model)),
        Ok(None) => ApiResponse::from_err(&NuonoError::Internal("更新模型未返回记录".into())),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    delete,
    path = "/{id}",
    operation_id = "models_delete_model",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<super::docs::Empty>))
)]
async fn delete_model(State(state): State<ModelState>, Path(id): Path<i64>) -> ApiReply<()> {
    match state
        .config
        .change_ai_model(ModelChange::Delete { id }, Default::default())
        .await
    {
        Ok(_) => ApiResponse::ok(()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[utoipa::path(
    post,
    path = "/{id}/test",
    operation_id = "models_test_model",
    tag = "models",
    params(("id" = String, Path)),
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<ModelTestResponse>))
)]
async fn test_model(
    State(state): State<ModelState>,
    Path(id): Path<i64>,
) -> ApiReply<ModelTestResponse> {
    match test_model_connection(&state.db, id).await {
        Ok(outcome) => ApiResponse::ok(ModelTestResponse {
            capability: outcome.capability.as_str().to_string(),
            latency_ms: outcome.latency_ms,
            detail: outcome.detail,
        }),
        Err(error) => ApiResponse::from_err(&error),
    }
}

// ==================== 远端模型探测 ====================

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[schema(as = api::models::FetchModelsPayload)]
pub struct FetchModelsPayload {
    pub base_url: String,
    #[schema(write_only, format = Password)]
    pub api_key: Option<String>,
    /// 留空密钥时复用指定渠道已保存的密钥；仅允许发往该渠道原地址。
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[schema(value_type = Option<String>)]
    #[serde(default)]
    pub provider_id: Option<i64>,
    #[serde(default)]
    pub protocol: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::models::ProviderModelItem)]
pub struct ProviderModelItem {
    pub id: String,
    pub name: String,
}

/// 对 provider 探测目标做最小 SSRF 防护。
///
/// 检查 URL 语法、HTTPS、userinfo 和字面量 IP；fetch 客户端的每一跳重定向都会
/// 重新经过这里。域名解析后的地址不在此处复核（DNS rebinding），生产环境仍需出口策略。
fn validate_provider_base_url(base_url: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(base_url).map_err(|_| "base_url 不是有效 URL".to_string())?;
    if !matches!(url.scheme(), "https") {
        return Err("base_url 必须使用 https".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("base_url 不能包含用户名或密码".to_string());
    }

    let host = url
        .host_str()
        .ok_or_else(|| "base_url 缺少 host".to_string())?;
    if host.eq_ignore_ascii_case("localhost") {
        return Err("base_url 不能指向 localhost".to_string());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        let blocked = match ip {
            IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_broadcast()
                    || v4.is_documentation()
                    || v4.is_unspecified()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || matches!(v6.segments()[0] & 0xfe00, 0xfc00)
                    || matches!(v6.segments()[0] & 0xffc0, 0xfe80)
            }
        };
        if blocked {
            return Err("base_url 不能指向内网、本机或保留地址".to_string());
        }
    }

    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[utoipa::path(
    post,
    path = "/fetch",
    operation_id = "models_fetch_provider_models",
    tag = "models",
    request_body = FetchModelsPayload,
    responses((status = 200, description = "成功；失败使用对应的 4xx/5xx 状态码与相同 JSON 信封", body = ApiResponse<Vec<ProviderModelItem>>))
)]
async fn fetch_provider_models(
    State(state): State<ModelState>,
    Json(body): Json<FetchModelsPayload>,
) -> ApiReply<Vec<ProviderModelItem>> {
    let base_url = match validate_provider_base_url(&body.base_url) {
        Ok(url) => url,
        Err(e) => return ApiResponse::bad_request(e),
    };
    let (api_key, saved_protocol) = match resolve_discovery_key(&state.db, &body, &base_url).await {
        Ok(resolved) => resolved,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let protocol = body
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(saved_protocol.as_deref())
        .unwrap_or("openai_compatible");
    fetch_remote_model_list(&base_url, &api_key, protocol).await
}

async fn fetch_remote_model_list(
    base_url: &str,
    api_key: &str,
    protocol: &str,
) -> ApiReply<Vec<ProviderModelItem>> {
    // Fish Audio 的语音引擎标识（model 请求头）并非社区声线目录，直接返回官方可用引擎清单。
    if protocol == "fish_audio" {
        return ApiResponse::ok(vec![
            ProviderModelItem {
                id: "s3-pro".into(),
                name: "s3-pro（推荐最新旗舰）".into(),
            },
            ProviderModelItem {
                id: "s3-pro-free".into(),
                name: "s3-pro-free（免费体验档）".into(),
            },
            ProviderModelItem {
                id: "s2.1-pro".into(),
                name: "s2.1-pro".into(),
            },
            ProviderModelItem {
                id: "s2.1-pro-free".into(),
                name: "s2.1-pro-free（免费体验档）".into(),
            },
            ProviderModelItem {
                id: "s2-pro".into(),
                name: "s2-pro".into(),
            },
            ProviderModelItem {
                id: "drama-3".into(),
                name: "drama-3".into(),
            },
        ]);
    }

    // 重定向逐跳复检，防止通过 302 把密钥带到内网或本机管理面。
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("重定向次数过多");
            }
            if let Err(message) = validate_provider_base_url(attempt.url().as_str()) {
                return attempt.error(format!("重定向目标被 SSRF 防护拒绝: {message}"));
            }
            attempt.follow()
        }))
        .build();
    let client = match client {
        Ok(c) => c,
        Err(e) => return ApiResponse::from_err(&NuonoError::Internal(e.to_string())),
    };

    let request = match protocol {
        "anthropic" => {
            let url = if let Ok(parsed) = reqwest::Url::parse(base_url)
                && matches!(parsed.path(), "" | "/")
            {
                format!("{base_url}/v1/models")
            } else {
                format!("{base_url}/models")
            };
            client
                .get(&url)
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
        }
        "gemini" => {
            let base = base_url.strip_suffix("/openai").unwrap_or(base_url);
            let url = format!("{base}/models");
            client.get(&url).header("x-goog-api-key", api_key)
        }
        "elevenlabs" => {
            let url = if let Ok(parsed) = reqwest::Url::parse(base_url)
                && matches!(parsed.path(), "" | "/")
            {
                format!("{base_url}/v1/models")
            } else {
                format!("{base_url}/models")
            };
            client.get(&url).header("xi-api-key", api_key)
        }
        _ => {
            let url = format!("{base_url}/models");
            client
                .get(&url)
                .header("Authorization", format!("Bearer {api_key}"))
        }
    };

    match request
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            let body_text = match resp.text().await {
                Ok(t) => t,
                Err(e) => return ApiResponse::from_err(&NuonoError::Http(e.to_string())),
            };

            if !status.is_success() {
                return ApiResponse::from_err(&NuonoError::Http(format!(
                    "模型目录上游返回 HTTP {status}"
                )));
            }

            let models = match parse_remote_model_list(&body_text, protocol) {
                Ok(list) => list,
                Err(error) => return ApiResponse::from_err(&NuonoError::Http(error)),
            };

            ApiResponse::ok(models)
        }
        Err(e) => ApiResponse::from_err(&if e.is_timeout() {
            NuonoError::Timeout("模型目录探测".into())
        } else {
            NuonoError::Http(e.to_string())
        }),
    }
}

fn parse_remote_model_list(
    body_text: &str,
    protocol: &str,
) -> Result<Vec<ProviderModelItem>, String> {
    if protocol == "gemini" {
        #[derive(Debug, serde::Deserialize)]
        struct GeminiModelsResponse {
            #[serde(default)]
            models: Vec<GeminiModelObject>,
        }
        #[derive(Debug, serde::Deserialize)]
        struct GeminiModelObject {
            name: String,
            #[serde(rename = "displayName")]
            display_name: Option<String>,
        }
        let parsed: GeminiModelsResponse =
            serde_json::from_str(body_text).map_err(|e| e.to_string())?;
        return Ok(parsed
            .models
            .into_iter()
            .map(|m| {
                let id = m.name.strip_prefix("models/").unwrap_or(&m.name).to_owned();
                let name = m
                    .display_name
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or_else(|| id.clone());
                ProviderModelItem { id, name }
            })
            .collect());
    }

    if protocol == "elevenlabs" {
        #[derive(Debug, serde::Deserialize)]
        struct ElevenLabsModelObject {
            model_id: String,
            name: Option<String>,
            #[serde(default = "default_true")]
            can_do_text_to_speech: bool,
        }
        fn default_true() -> bool {
            true
        }
        let parsed: Vec<ElevenLabsModelObject> =
            serde_json::from_str(body_text).map_err(|e| e.to_string())?;
        return Ok(parsed
            .into_iter()
            .filter(|m| m.can_do_text_to_speech && !m.model_id.trim().is_empty())
            .map(|m| {
                let name = m
                    .name
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or_else(|| m.model_id.clone());
                ProviderModelItem {
                    id: m.model_id,
                    name,
                }
            })
            .collect());
    }

    #[derive(Debug, serde::Deserialize)]
    struct ModelsResponse {
        data: Vec<ModelObject>,
    }
    #[derive(Debug, serde::Deserialize)]
    struct ModelObject {
        id: String,
        display_name: Option<String>,
    }

    let models_resp: ModelsResponse = match serde_json::from_str(body_text) {
        Ok(r) => r,
        Err(_) => match serde_json::from_str::<Vec<ModelObject>>(body_text) {
            Ok(arr) => ModelsResponse { data: arr },
            Err(e) => return Err(e.to_string()),
        },
    };

    Ok(models_resp
        .data
        .into_iter()
        .map(|m| {
            let name = m
                .display_name
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| m.id.clone());
            ProviderModelItem { id: m.id, name }
        })
        .collect())
}

async fn resolve_discovery_key(
    db: &Database,
    body: &FetchModelsPayload,
    base_url: &str,
) -> Result<(String, Option<String>), NuonoError> {
    if let Some(key) = body.api_key.as_deref().map(str::trim)
        && !key.is_empty()
        && !key.contains("****")
    {
        return Ok((key.to_owned(), None));
    }
    let Some(provider_id) = body.provider_id else {
        return Err(NuonoError::Validation("需要提供 API Key".into()));
    };
    let provider = db
        .get_ai_provider(provider_id)
        .await?
        .ok_or_else(|| NuonoError::NotFound("渠道不存在".into()))?;
    // 复用的密钥只能发给原服务地址；修改地址后必须显式输入密钥。
    if validate_provider_base_url(&provider.base_url).as_deref() != Ok(base_url) {
        return Err(NuonoError::Validation(
            "服务地址与已保存的渠道不一致，请填写 API Key 后重试".into(),
        ));
    }
    let key = provider
        .api_key
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| NuonoError::Validation("该渠道尚未配置 API Key".into()))?;
    Ok((key, Some(provider.protocol)))
}

#[cfg(test)]
#[path = "../../tests/unit/api/models/tests.rs"]
mod tests;
