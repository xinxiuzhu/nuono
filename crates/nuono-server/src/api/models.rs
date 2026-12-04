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
    ProviderChange, UpdateAiModel, UpdateAiProvider,
};
use nuono_core::db::Database;
use nuono_core::error::NuonoError;
use nuono_core::service::ai_models::test_model_connection;
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::input::{ApiJson as Json, ApiPath as Path};
use crate::AppState;
use crate::api::{ApiReply, ApiResponse};

#[derive(Clone)]
struct ModelState {
    db: nuono_core::db::Database,
    config: Arc<nuono_core::config::ConfigManager>,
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
        created_at: p.created_at.map(nuono_core::clock::format_wire_ts),
        updated_at: p.updated_at.map(nuono_core::clock::format_wire_ts),
    }
}

fn model_to_response(m: &AiModelRecord) -> AiModelResponse {
    AiModelResponse {
        id: m.id,
        provider_id: m.provider_id,
        provider_name: m.provider_name.clone(),
        vendor: m.vendor.clone(),
        protocol: m.protocol.clone(),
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
        created_at: m.created_at.map(nuono_core::clock::format_wire_ts),
        updated_at: m.updated_at.map(nuono_core::clock::format_wire_ts),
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
    fetch_remote_model_list(&base_url, api_key).await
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
) -> ApiReply<Vec<nuono_core::audit::ProviderHealthRecord>> {
    match nuono_core::audit::list_provider_health(&state.db, 500).await {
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
    match state
        .config
        .change_ai_model(
            ModelChange::Create {
                input: CreateAiModel {
                    provider_id: body.provider_id,
                    name: &body.name,
                    model_id: &body.model_id,
                    capability,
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
    let api_key = match resolve_discovery_key(&state.db, &body, &base_url).await {
        Ok(key) => key,
        Err(error) => return ApiResponse::from_err(&error),
    };
    fetch_remote_model_list(&base_url, &api_key).await
}

async fn fetch_remote_model_list(
    base_url: &str,
    api_key: &str,
) -> ApiReply<Vec<ProviderModelItem>> {
    // 重定向逐跳复检，防止通过 302 把 Bearer 密钥带到内网或本机管理面。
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
    let url = format!("{base_url}/models");

    match client
        .get(&url)
        .header("Authorization", format!("Bearer {api_key}"))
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

            #[derive(Debug, serde::Deserialize)]
            struct ModelsResponse {
                data: Vec<ModelObject>,
            }
            #[derive(Debug, serde::Deserialize)]
            struct ModelObject {
                id: String,
            }

            let models_resp: ModelsResponse = match serde_json::from_str(&body_text) {
                Ok(r) => r,
                Err(_) => match serde_json::from_str::<Vec<ModelObject>>(&body_text) {
                    Ok(arr) => ModelsResponse { data: arr },
                    Err(e) => return ApiResponse::from_err(&NuonoError::Http(e.to_string())),
                },
            };

            let models: Vec<ProviderModelItem> = models_resp
                .data
                .into_iter()
                .map(|m| ProviderModelItem {
                    id: m.id.clone(),
                    name: m.id,
                })
                .collect();

            ApiResponse::ok(models)
        }
        Err(e) => ApiResponse::from_err(&if e.is_timeout() {
            NuonoError::Timeout("模型目录探测".into())
        } else {
            NuonoError::Http(e.to_string())
        }),
    }
}

async fn resolve_discovery_key(
    db: &Database,
    body: &FetchModelsPayload,
    base_url: &str,
) -> Result<String, NuonoError> {
    if let Some(key) = body.api_key.as_deref().map(str::trim)
        && !key.is_empty()
        && !key.contains("****")
    {
        return Ok(key.to_owned());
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
    provider
        .api_key
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| NuonoError::Validation("该渠道尚未配置 API Key".into()))
}

#[cfg(test)]
#[path = "../../tests/unit/api/models/tests.rs"]
mod tests;
