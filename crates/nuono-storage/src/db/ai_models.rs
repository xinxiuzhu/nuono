//! AI 模型渠道与模型目录持久化（SeaORM 双后端：PostgreSQL / SQLite）。

use std::collections::HashMap;
use std::str::FromStr;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseTransaction, DbBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set,
};

use super::Database;
use crate::entity::{ai_models, ai_providers, global_configs};
use crate::error::{NuonoError, Result};
pub use nuono_app::model_catalog::{
    AiModelRecord, AiProviderRecord, CreateAiModel, CreateAiProvider, ModelCapability, ModelChange,
    ModelProfile, ProviderChange, UpdateAiModel, UpdateAiProvider,
};
use nuono_app::model_catalog::{
    parse_provider_headers_json, validate_context_window, validate_max_concurrency,
    validate_model_protocol, validate_provider_headers, validate_reasoning_effort,
    validate_references,
};

fn provider_record(row: ai_providers::Model, model_count: i64) -> AiProviderRecord {
    AiProviderRecord {
        id: row.id,
        name: row.name,
        vendor: row.vendor,
        protocol: row.protocol,
        base_url: row.base_url,
        api_key: row.api_key,
        extra_headers: parse_provider_headers_json(&row.extra_headers),
        enabled: row.enabled,
        model_count,
        created_at: crate::clock::load_time(row.created_at),
        updated_at: crate::clock::load_time(row.updated_at),
    }
}

fn resolve_model(row: ai_models::Model, provider: &ai_providers::Model) -> Result<AiModelRecord> {
    let capability = ModelCapability::from_str(&row.capability)?;
    let protocol_override = row
        .protocol_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_protocol = protocol_override
        .clone()
        .unwrap_or_else(|| provider.protocol.clone());
    Ok(AiModelRecord {
        id: row.id,
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        vendor: provider.vendor.clone(),
        protocol: effective_protocol,
        provider_protocol: provider.protocol.clone(),
        protocol_override,
        reasoning_effort: row.reasoning_effort,
        supports_vision: row.supports_vision,
        supports_audio: row.supports_audio,
        supports_video: row.supports_video,
        supports_tools: row.supports_tools,
        max_concurrency: row.max_concurrency.and_then(|v| u32::try_from(v).ok()),
        context_window: row.context_window.and_then(|v| u32::try_from(v).ok()),
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        extra_headers: parse_provider_headers_json(&provider.extra_headers),
        provider_enabled: provider.enabled,
        name: row.name,
        model_id: row.model_id,
        capability,
        enabled: row.enabled,
        created_at: crate::clock::load_time(row.created_at),
        updated_at: crate::clock::load_time(row.updated_at),
    })
}

/// 获取模型目录写锁：即便模型表为空，也在 `nuono_global_configs` 中维护一行固定锁记录。
/// 全局加锁顺序固定为：模型目录 -> 运行时设置 -> 密钥（secrets）。
/// SQLite 的 `BEGIN IMMEDIATE` 已经在库级串行化写事务；PostgreSQL 则对该锁记录加行级排他锁。
pub(super) async fn lock_catalog(tx: &DatabaseTransaction, backend: DbBackend) -> Result<()> {
    const KEY: &str = "runtime.ai_models.lock.v1";
    global_configs::Entity::insert(global_configs::ActiveModel {
        key: Set(KEY.into()),
        value: Set("{}".into()),
        created_at_ms: Set(crate::clock::db_now().timestamp_millis()),
        updated_at: Set(crate::clock::db_now()),
        ..Default::default()
    })
    .on_conflict_do_nothing()
    .exec_without_returning(tx)
    .await?;
    let mut query = global_configs::Entity::find_by_id(KEY);
    if backend == DbBackend::Postgres {
        query = query.lock_exclusive();
    }
    query
        .one(tx)
        .await?
        .ok_or_else(|| NuonoError::Internal("模型目录锁不存在".into()))?;
    Ok(())
}

pub(super) async fn catalog(tx: &DatabaseTransaction) -> Result<Vec<AiModelRecord>> {
    if !super::migrations::is_ai_module_installed(tx).await? {
        return Ok(Vec::new());
    }
    let providers: HashMap<i64, ai_providers::Model> = ai_providers::Entity::find()
        .all(tx)
        .await?
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    let models = ai_models::Entity::find()
        .order_by_asc(ai_models::Column::Id)
        .all(tx)
        .await?;
    let mut resolved = Vec::with_capacity(models.len());
    for row in models {
        let provider = providers.get(&row.provider_id).ok_or_else(|| {
            NuonoError::Internal(format!(
                "模型 #{} 关联的渠道 #{} 不存在",
                row.id, row.provider_id
            ))
        })?;
        resolved.push(resolve_model(row, provider)?);
    }
    Ok(resolved)
}

impl Database {
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_ai_providers(&self) -> Result<Vec<AiProviderRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let providers = ai_providers::Entity::find()
            .order_by_asc(ai_providers::Column::Id)
            .all(self.orm())
            .await?;
        let models = ai_models::Entity::find().all(self.orm()).await?;
        let mut counts = HashMap::<i64, i64>::new();
        for model in models {
            *counts.entry(model.provider_id).or_default() += 1;
        }
        Ok(providers
            .into_iter()
            .map(|row| {
                let count = counts.get(&row.id).copied().unwrap_or(0);
                provider_record(row, count)
            })
            .collect())
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn get_ai_provider(&self, id: i64) -> Result<Option<AiProviderRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let Some(row) = ai_providers::Entity::find_by_id(id).one(self.orm()).await? else {
            return Ok(None);
        };
        let count = ai_models::Entity::find()
            .filter(ai_models::Column::ProviderId.eq(id))
            .count(self.orm())
            .await?;
        Ok(Some(provider_record(row, count as i64)))
    }

    pub async fn create_ai_provider(
        &self,
        input: CreateAiProvider<'_>,
    ) -> Result<AiProviderRecord> {
        self.change_provider_record(ProviderChange::Create {
            input,
            enabled: true,
        })
        .await?
        .ok_or_else(|| NuonoError::Internal("创建渠道未返回记录".into()))
    }

    pub async fn update_ai_provider(
        &self,
        id: i64,
        input: UpdateAiProvider<'_>,
    ) -> Result<AiProviderRecord> {
        self.change_provider_record(ProviderChange::Update { id, patch: input })
            .await?
            .ok_or_else(|| NuonoError::Internal("更新渠道未返回记录".into()))
    }

    pub async fn delete_ai_provider(&self, id: i64) -> Result<()> {
        self.change_provider_record(ProviderChange::Delete { id })
            .await?;
        Ok(())
    }

    async fn change_provider_record(
        &self,
        change: ProviderChange<'_>,
    ) -> Result<Option<AiProviderRecord>> {
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        lock_catalog(&tx, self.backend()).await?;
        let row = apply_provider_change(&tx, change).await?;
        if let Some(settings) = global_configs::Entity::find_by_id("runtime.settings.v1")
            .one(&tx)
            .await?
        {
            let settings = serde_json::from_str(&settings.value)?;
            validate_references(&settings, &catalog(&tx).await?, false)
                .map_err(reference_conflict)?;
        }
        tx.commit().await?;
        Ok(row)
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_ai_models(&self) -> Result<Vec<AiModelRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let providers: HashMap<i64, ai_providers::Model> = ai_providers::Entity::find()
            .all(self.orm())
            .await?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();
        let rows = ai_models::Entity::find()
            .order_by_asc(ai_models::Column::Id)
            .all(self.orm())
            .await?;
        let mut resolved = Vec::with_capacity(rows.len());
        for row in rows {
            let provider = providers.get(&row.provider_id).ok_or_else(|| {
                NuonoError::Internal(format!(
                    "模型 #{} 关联的渠道 #{} 不存在",
                    row.id, row.provider_id
                ))
            })?;
            resolved.push(resolve_model(row, provider)?);
        }
        Ok(resolved)
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn get_ai_model(&self, id: i64) -> Result<Option<AiModelRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let Some(row) = ai_models::Entity::find_by_id(id).one(self.orm()).await? else {
            return Ok(None);
        };
        let provider = ai_providers::Entity::find_by_id(row.provider_id)
            .one(self.orm())
            .await?
            .ok_or_else(|| {
                NuonoError::Internal(format!(
                    "模型 #{} 关联的渠道 #{} 不存在",
                    row.id, row.provider_id
                ))
            })?;
        Ok(Some(resolve_model(row, &provider)?))
    }

    pub async fn create_ai_model(&self, input: CreateAiModel<'_>) -> Result<AiModelRecord> {
        self.change_model_record(ModelChange::Create {
            input,
            enabled: true,
        })
        .await?
        .ok_or_else(|| NuonoError::Internal("创建模型未返回记录".into()))
    }

    pub async fn update_ai_model(
        &self,
        id: i64,
        input: UpdateAiModel<'_>,
    ) -> Result<AiModelRecord> {
        self.change_model_record(ModelChange::Update { id, patch: input })
            .await?
            .ok_or_else(|| NuonoError::Internal("更新模型未返回记录".into()))
    }

    pub async fn delete_ai_model(&self, id: i64) -> Result<()> {
        self.change_model_record(ModelChange::Delete { id }).await?;
        Ok(())
    }

    async fn change_model_record(&self, change: ModelChange<'_>) -> Result<Option<AiModelRecord>> {
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        lock_catalog(&tx, self.backend()).await?;
        let row = apply_change(&tx, change).await?;
        if let Some(settings) = global_configs::Entity::find_by_id("runtime.settings.v1")
            .one(&tx)
            .await?
        {
            let settings = serde_json::from_str(&settings.value)?;
            validate_references(&settings, &catalog(&tx).await?, false)
                .map_err(reference_conflict)?;
        }
        tx.commit().await?;
        Ok(row)
    }
}

pub(super) fn reference_conflict(error: NuonoError) -> NuonoError {
    match error {
        NuonoError::ConfigValidation(message) => NuonoError::Conflict(message),
        other => other,
    }
}

/// 在调用方已持有模型目录锁的写事务内执行渠道增删改（调用方负责在提交前校验模型引用完整性）。
pub(super) async fn apply_provider_change(
    tx: &DatabaseTransaction,
    change: ProviderChange<'_>,
) -> Result<Option<AiProviderRecord>> {
    let mut row = match change {
        ProviderChange::Delete { id } => {
            let existing = ai_providers::Entity::find_by_id(id)
                .one(tx)
                .await?
                .ok_or_else(|| NuonoError::NotFound(format!("渠道 #{id}")))?;
            let attached = ai_models::Entity::find()
                .filter(ai_models::Column::ProviderId.eq(existing.id))
                .count(tx)
                .await?;
            if attached > 0 {
                return Err(NuonoError::Conflict(format!(
                    "渠道「{}」下仍有 {attached} 个模型，请先删除或迁移关联模型",
                    existing.name
                )));
            }
            ai_providers::Entity::delete_by_id(id).exec(tx).await?;
            return Ok(None);
        }
        ProviderChange::Create { input, enabled } => {
            let vendor = normalize_vendor(input.vendor);
            let extra_headers = match input.extra_headers {
                Some(headers) => serde_json::to_string(&validate_provider_headers(headers)?)?,
                None => "{}".to_owned(),
            };
            ai_providers::ActiveModel {
                name: Set(input.name.trim().into()),
                vendor: Set(vendor),
                protocol: Set(input.protocol.trim().into()),
                base_url: Set(input.base_url.trim().trim_end_matches('/').into()),
                api_key: Set(input
                    .api_key
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)),
                extra_headers: Set(extra_headers),
                enabled: Set(enabled),
                created_at: Set(crate::clock::store_time(Some(crate::clock::db_now()))),
                ..Default::default()
            }
        }
        ProviderChange::Update { id, patch } => {
            let existing = ai_providers::Entity::find_by_id(id)
                .one(tx)
                .await?
                .ok_or_else(|| NuonoError::NotFound(format!("渠道 #{id}")))?;
            let mut row: ai_providers::ActiveModel = existing.into();
            if let Some(v) = patch.name {
                row.name = Set(v.trim().into());
            }
            if let Some(v) = patch.vendor {
                row.vendor = Set(normalize_vendor(v));
            }
            if let Some(v) = patch.protocol {
                row.protocol = Set(v.trim().into());
            }
            if let Some(v) = patch.base_url {
                row.base_url = Set(v.trim().trim_end_matches('/').into());
            }
            if let Some(v) = patch.api_key {
                let trimmed = v.trim();
                row.api_key = Set((!trimmed.is_empty()).then(|| trimmed.to_owned()));
            }
            if let Some(headers) = patch.extra_headers {
                let validated = validate_provider_headers(headers)?;
                row.extra_headers = Set(serde_json::to_string(&validated)?);
            }
            if let Some(v) = patch.enabled {
                row.enabled = Set(v);
            }
            row
        }
    };

    if row.name.as_ref().trim().is_empty() || row.base_url.as_ref().trim().is_empty() {
        return Err(NuonoError::Validation("渠道名称和服务地址不能为空".into()));
    }
    if !matches!(
        row.protocol.as_ref().as_str(),
        "openai_compatible"
            | "responses"
            | "anthropic"
            | "gemini"
            | "systemone"
            | "fish_audio"
            | "elevenlabs"
    ) {
        return Err(NuonoError::Validation(
            "请选择 OpenAI Chat Completions、Anthropic Messages、Google Gemini 原生、OpenAI Responses、SystemOne 决策协议、Fish Audio TTS 或 ElevenLabs TTS".into(),
        ));
    }
    row.updated_at = Set(crate::clock::store_time(Some(crate::clock::db_now())));
    let saved = if row.id.is_not_set() {
        row.insert(tx).await?
    } else {
        row.update(tx).await?
    };
    let count = ai_models::Entity::find()
        .filter(ai_models::Column::ProviderId.eq(saved.id))
        .count(tx)
        .await?;
    Ok(Some(provider_record(saved, count as i64)))
}

fn normalize_vendor(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        "custom".into()
    } else {
        trimmed
    }
}

/// 在调用方已持有模型目录锁的写事务内执行模型增删改（调用方负责在提交前校验模型引用完整性）。
pub(super) async fn apply_change(
    tx: &DatabaseTransaction,
    change: ModelChange<'_>,
) -> Result<Option<AiModelRecord>> {
    let mut row = match change {
        ModelChange::Delete { id } => {
            if ai_models::Entity::delete_by_id(id)
                .exec(tx)
                .await?
                .rows_affected
                == 0
            {
                return Err(NuonoError::NotFound(format!("模型 #{id}")));
            }
            return Ok(None);
        }
        ModelChange::Create { input, enabled } => {
            let protocol_override =
                validate_model_protocol(input.profile.protocol_override.as_deref())?;
            let reasoning_effort =
                validate_reasoning_effort(input.profile.reasoning_effort.as_deref())?;
            let max_concurrency = validate_max_concurrency(input.profile.max_concurrency)?;
            let context_window = validate_context_window(input.profile.context_window)?;
            ai_models::ActiveModel {
                provider_id: Set(input.provider_id),
                name: Set(input.name.trim().into()),
                model_id: Set(input.model_id.trim().into()),
                capability: Set(input.capability.as_str().into()),
                enabled: Set(enabled),
                protocol_override: Set(protocol_override),
                reasoning_effort: Set(reasoning_effort),
                supports_vision: Set(input.profile.supports_vision),
                supports_audio: Set(input.profile.supports_audio),
                supports_video: Set(input.profile.supports_video),
                supports_tools: Set(input.profile.supports_tools),
                max_concurrency: Set(max_concurrency.map(|v| v as i32)),
                context_window: Set(context_window.map(|v| v as i32)),
                created_at: Set(crate::clock::store_time(Some(crate::clock::db_now()))),
                ..Default::default()
            }
        }
        ModelChange::Update { id, patch } => {
            let existing = ai_models::Entity::find_by_id(id)
                .one(tx)
                .await?
                .ok_or_else(|| NuonoError::NotFound(format!("模型 #{id}")))?;
            let mut row: ai_models::ActiveModel = existing.into();
            if let Some(v) = patch.provider_id {
                row.provider_id = Set(v);
            }
            if let Some(v) = patch.name {
                row.name = Set(v.trim().into());
            }
            if let Some(v) = patch.model_id {
                row.model_id = Set(v.trim().into());
            }
            if let Some(v) = patch.capability {
                row.capability = Set(v.as_str().into());
            }
            if let Some(v) = patch.enabled {
                row.enabled = Set(v);
            }
            if let Some(v) = patch.protocol_override {
                row.protocol_override = Set(validate_model_protocol(v)?);
            }
            if let Some(v) = patch.reasoning_effort {
                row.reasoning_effort = Set(validate_reasoning_effort(v)?);
            }
            if let Some(v) = patch.supports_vision {
                row.supports_vision = Set(v);
            }
            if let Some(v) = patch.supports_audio {
                row.supports_audio = Set(v);
            }
            if let Some(v) = patch.supports_video {
                row.supports_video = Set(v);
            }
            if let Some(v) = patch.supports_tools {
                row.supports_tools = Set(v);
            }
            if let Some(v) = patch.max_concurrency {
                row.max_concurrency = Set(validate_max_concurrency(v)?.map(|n| n as i32));
            }
            if let Some(v) = patch.context_window {
                row.context_window = Set(validate_context_window(v)?.map(|n| n as i32));
            }
            row
        }
    };

    if row.name.as_ref().trim().is_empty() || row.model_id.as_ref().trim().is_empty() {
        return Err(NuonoError::Validation("模型名称和模型 ID 不能为空".into()));
    }
    let _ = ModelCapability::from_str(row.capability.as_ref())?;
    let provider_id = *row.provider_id.as_ref();
    let provider = ai_providers::Entity::find_by_id(provider_id)
        .one(tx)
        .await?
        .ok_or_else(|| NuonoError::Validation(format!("所属渠道 #{provider_id} 不存在")))?;

    row.updated_at = Set(crate::clock::store_time(Some(crate::clock::db_now())));
    let saved = if row.id.is_not_set() {
        row.insert(tx).await?
    } else {
        row.update(tx).await?
    };
    Ok(Some(resolve_model(saved, &provider)?))
}
