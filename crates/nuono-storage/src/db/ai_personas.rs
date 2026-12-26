//! AI 角色卡（Persona）目录与群组精确绑定持久化。
//! 角色卡的文本配置与媒体资源变更均受乐观锁版本号（`revision`）保护；外键约束阻止删除仍绑定在群组上的角色卡。
use super::Database;
use crate::entity::{ai_persona_bindings, ai_personas, global_configs};
use crate::error::{NuonoError, Result};
use nuono_app::persona::{
    DEFAULT_ASSISTANT_PERSONA_DESC, DEFAULT_ASSISTANT_PERSONA_ID, DEFAULT_ASSISTANT_PERSONA_NAME,
    DEFAULT_ASSISTANT_PERSONA_PROMPT, PersonaAssetKind, PersonaBinding, PersonaBindingKey,
    PersonaCapabilityTier, PersonaExpressionStyle, PersonaInput, PersonaOutputMode,
    PersonaQuoteReply, PersonaRecord, PersonaScope, PersonaSticker, normalize_lorebook,
    normalize_trigger_keywords, validate_asset_filename, validate_optional_sticker_label,
    validate_persona_id, validate_sticker_description,
};
use sea_orm::sea_query::{OnConflict, Query};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DbBackend, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TryInsertResult,
};

const DEFAULT_PERSONA_SEEDED_KEY: &str = "ai.default_persona.seeded.v1";

impl From<ai_personas::Model> for PersonaRecord {
    fn from(row: ai_personas::Model) -> Self {
        Self {
            id: row.id,
            name: row.name,
            description: row.description,
            system_prompt: row.system_prompt,
            enabled: row.enabled,
            avatar_filename: row.avatar_filename,
            portrait_filename: row.portrait_filename,
            reference_audio_filename: row.reference_audio_filename,
            reference_text: row.reference_text,
            language: row.language,
            tts_provider: row.tts_provider,
            voice_id: row.voice_id,
            scope: PersonaScope::from_db(&row.scope),
            trigger_keywords: serde_json::from_str(&row.trigger_keywords).unwrap_or_default(),
            capability_tier: PersonaCapabilityTier::from_db(&row.capability_tier),
            output_mode: PersonaOutputMode::from_db(&row.output_mode),
            quote_reply: PersonaQuoteReply::from_db(&row.quote_reply),
            expression_style: PersonaExpressionStyle::from_db(&row.expression_style),
            max_output_tokens: row.max_output_tokens.and_then(|v| u32::try_from(v).ok()),
            run_max_tokens: row.run_max_tokens.and_then(|v| u64::try_from(v).ok()),
            quota_day_tokens: row.quota_day_tokens.and_then(|v| u64::try_from(v).ok()),
            quota_month_tokens: row.quota_month_tokens.and_then(|v| u64::try_from(v).ok()),
            quota_exceeded_reply: row.quota_exceeded_reply,
            error_reply: row.error_reply,
            stickers: serde_json::from_str(&row.stickers).unwrap_or_default(),
            lorebook: serde_json::from_str(&row.lorebook).unwrap_or_default(),
            revision: row.revision,
            updated_at: crate::clock::format_wire_ts(row.updated_at),
        }
    }
}

impl From<ai_persona_bindings::Model> for PersonaBinding {
    fn from(row: ai_persona_bindings::Model) -> Self {
        Self {
            platform: row.platform,
            bot_id: row.bot_id,
            group_id: row.group_id,
            namespace: row.namespace,
            persona_id: row.persona_id,
        }
    }
}

fn revision_after(expected: i64) -> Result<i64> {
    if expected < 1 {
        return Err(NuonoError::Validation("角色版本无效".into()));
    }
    expected
        .checked_add(1)
        .ok_or_else(|| NuonoError::Conflict("角色版本已达上限".into()))
}

fn write_error(error: sea_orm::DbErr) -> NuonoError {
    match error.sql_err() {
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => {
            NuonoError::Conflict("角色或群绑定已存在".into())
        }
        Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_)) => {
            NuonoError::Conflict("角色的群绑定已发生变化，请刷新后重试".into())
        }
        _ => error.into(),
    }
}

impl Database {
    async fn locked_persona(
        &self,
        id: &str,
        tx: &sea_orm::DatabaseTransaction,
    ) -> Result<ai_personas::Model> {
        let mut query =
            ai_personas::Entity::find_by_id(id).filter(ai_personas::Column::OwnerUserId.is_null());
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        query
            .one(tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("角色不存在".into()))
    }

    pub async fn list_ai_personas(&self) -> Result<Vec<PersonaRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        Ok(ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .order_by_asc(ai_personas::Column::Name)
            .order_by_asc(ai_personas::Column::Id)
            .all(self.orm())
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    pub async fn get_ai_persona(&self, id: &str) -> Result<Option<PersonaRecord>> {
        validate_persona_id(id)?;
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        Ok(ai_personas::Entity::find_by_id(id)
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .one(self.orm())
            .await?
            .map(Into::into))
    }

    /// 当某角色启用并担任全局群聊或全局私聊兜底时，自动收窄其他已担任同一兜底范围的公共角色，避免多个全局角色冲突。
    async fn demote_conflicting_scopes(
        &self,
        tx: &sea_orm::DatabaseTransaction,
        self_id: &str,
        new_scope: PersonaScope,
        new_enabled: bool,
    ) -> Result<()> {
        if !new_enabled || new_scope == PersonaScope::AssignedGroups {
            return Ok(());
        }
        let mut query = ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .filter(ai_personas::Column::Id.ne(self_id))
            .filter(ai_personas::Column::Scope.ne(PersonaScope::AssignedGroups.as_str()));
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let now = crate::clock::store_time(crate::clock::db_now());
        for other in query.all(tx).await? {
            let mut adjusted = PersonaScope::from_db(&other.scope);
            if new_scope.covers_groups() {
                adjusted = adjusted.without_groups();
            }
            if new_scope.covers_private() {
                adjusted = adjusted.without_private();
            }
            if adjusted.as_str() != other.scope {
                let next_rev = revision_after(other.revision)?;
                ai_personas::ActiveModel {
                    id: Set(other.id),
                    scope: Set(adjusted.as_str().to_owned()),
                    revision: Set(next_rev),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .update(tx)
                .await
                .map_err(write_error)?;
            }
        }
        Ok(())
    }

    /// 首次启用 AI 模块或首次加载角色库时，幂等创建一张开箱即用的「默认助手」全局角色卡。
    /// 写入标记后即使管理员后续修改或删除该角色卡，也不会再次自动重建。
    pub async fn seed_default_ai_persona_once(&self) -> Result<bool> {
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let now = crate::clock::db_now();
        let inserted = matches!(
            global_configs::Entity::insert(global_configs::ActiveModel {
                key: Set(DEFAULT_PERSONA_SEEDED_KEY.into()),
                value: Set("1".into()),
                updated_at: Set(crate::clock::store_time(now)),
                created_at_ms: Set(now.timestamp_millis()),
                ..Default::default()
            })
            .on_conflict_do_nothing()
            .exec_without_returning(&tx)
            .await?,
            TryInsertResult::Inserted(rows) if rows > 0
        );
        if !inserted {
            tx.commit().await?;
            return Ok(false);
        }
        let has_fallback = ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .filter(ai_personas::Column::Scope.ne(PersonaScope::AssignedGroups.as_str()))
            .count(&tx)
            .await?
            > 0;
        let seeded = if has_fallback {
            false
        } else {
            let exists_id = ai_personas::Entity::find_by_id(DEFAULT_ASSISTANT_PERSONA_ID)
                .one(&tx)
                .await?
                .is_some();
            if exists_id {
                false
            } else {
                ai_personas::ActiveModel {
                    id: Set(DEFAULT_ASSISTANT_PERSONA_ID.to_owned()),
                    owner_user_id: Set(None),
                    name: Set(DEFAULT_ASSISTANT_PERSONA_NAME.to_owned()),
                    description: Set(DEFAULT_ASSISTANT_PERSONA_DESC.to_owned()),
                    system_prompt: Set(DEFAULT_ASSISTANT_PERSONA_PROMPT.to_owned()),
                    user_address: Set(String::new()),
                    enabled: Set(true),
                    avatar_filename: Set(None),
                    portrait_filename: Set(None),
                    reference_audio_filename: Set(None),
                    reference_text: Set(String::new()),
                    language: Set("zh".to_owned()),
                    tts_provider: Set(None),
                    voice_id: Set(None),
                    scope: Set(PersonaScope::Global.as_str().to_owned()),
                    trigger_keywords: Set("[]".to_owned()),
                    capability_tier: Set(PersonaCapabilityTier::FollowGlobal.as_str().to_owned()),
                    output_mode: Set(PersonaOutputMode::FollowGlobal.as_str().to_owned()),
                    quote_reply: Set(PersonaQuoteReply::FollowGlobal.as_str().to_owned()),
                    expression_style: Set(PersonaExpressionStyle::FollowGlobal.as_str().to_owned()),
                    max_output_tokens: Set(None),
                    run_max_tokens: Set(None),
                    quota_day_tokens: Set(None),
                    quota_month_tokens: Set(None),
                    quota_exceeded_reply: Set(None),
                    error_reply: Set(None),
                    stickers: Set("[]".to_owned()),
                    lorebook: Set("[]".to_owned()),
                    revision: Set(1),
                    updated_at: Set(crate::clock::store_time(now)),
                }
                .insert(&tx)
                .await
                .map_err(write_error)?;
                true
            }
        };
        tx.commit().await?;
        Ok(seeded)
    }

    pub async fn create_ai_persona(&self, id: &str, input: PersonaInput) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        input.validate()?;
        let keywords_json =
            serde_json::to_string(&normalize_trigger_keywords(&input.trigger_keywords)?)?;
        let lorebook_json = serde_json::to_string(&normalize_lorebook(&input.lorebook)?)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        self.demote_conflicting_scopes(&tx, id, input.scope, input.enabled)
            .await?;
        let row = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            owner_user_id: Set(None),
            name: Set(input.name),
            description: Set(input.description),
            system_prompt: Set(input.system_prompt),
            user_address: Set(String::new()),
            enabled: Set(input.enabled),
            avatar_filename: Set(None),
            portrait_filename: Set(None),
            reference_audio_filename: Set(None),
            reference_text: Set(input.reference_text),
            language: Set(input.language),
            tts_provider: Set(input.tts_provider),
            voice_id: Set(input.voice_id),
            scope: Set(input.scope.as_str().to_owned()),
            trigger_keywords: Set(keywords_json),
            capability_tier: Set(input.capability_tier.as_str().to_owned()),
            output_mode: Set(input.output_mode.as_str().to_owned()),
            quote_reply: Set(input.quote_reply.as_str().to_owned()),
            expression_style: Set(input.expression_style.as_str().to_owned()),
            max_output_tokens: Set(input.max_output_tokens.map(i64::from)),
            run_max_tokens: Set(input.run_max_tokens.map(|v| v as i64)),
            quota_day_tokens: Set(input.quota_day_tokens.map(|v| v as i64)),
            quota_month_tokens: Set(input.quota_month_tokens.map(|v| v as i64)),
            quota_exceeded_reply: Set(nuono_app::persona::normalize_quota_exceeded_reply(
                input.quota_exceeded_reply.as_deref(),
            )),
            error_reply: Set(nuono_app::persona::normalize_error_reply(
                input.error_reply.as_deref(),
            )),
            stickers: Set("[]".to_owned()),
            lorebook: Set(lorebook_json),
            revision: Set(1),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
        }
        .insert(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn update_ai_persona(
        &self,
        id: &str,
        expected_revision: i64,
        input: PersonaInput,
    ) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        input.validate()?;
        let keywords_json =
            serde_json::to_string(&normalize_trigger_keywords(&input.trigger_keywords)?)?;
        let lorebook_json = serde_json::to_string(&normalize_lorebook(&input.lorebook)?)?;
        self.ensure_ai_module().await?;
        let revision = revision_after(expected_revision)?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        self.demote_conflicting_scopes(&tx, id, input.scope, input.enabled)
            .await?;
        let row = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            name: Set(input.name),
            description: Set(input.description),
            system_prompt: Set(input.system_prompt),
            enabled: Set(input.enabled),
            reference_text: Set(input.reference_text),
            language: Set(input.language),
            tts_provider: Set(input.tts_provider),
            voice_id: Set(input.voice_id),
            scope: Set(input.scope.as_str().to_owned()),
            trigger_keywords: Set(keywords_json),
            capability_tier: Set(input.capability_tier.as_str().to_owned()),
            output_mode: Set(input.output_mode.as_str().to_owned()),
            quote_reply: Set(input.quote_reply.as_str().to_owned()),
            expression_style: Set(input.expression_style.as_str().to_owned()),
            max_output_tokens: Set(input.max_output_tokens.map(i64::from)),
            run_max_tokens: Set(input.run_max_tokens.map(|v| v as i64)),
            quota_day_tokens: Set(input.quota_day_tokens.map(|v| v as i64)),
            quota_month_tokens: Set(input.quota_month_tokens.map(|v| v as i64)),
            quota_exceeded_reply: Set(nuono_app::persona::normalize_quota_exceeded_reply(
                input.quota_exceeded_reply.as_deref(),
            )),
            error_reply: Set(nuono_app::persona::normalize_error_reply(
                input.error_reply.as_deref(),
            )),
            lorebook: Set(lorebook_json),
            revision: Set(revision),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            ..Default::default()
        }
        .update(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn delete_ai_persona(&self, id: &str, expected_revision: i64) -> Result<()> {
        validate_persona_id(id)?;
        revision_after(expected_revision)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        if ai_persona_bindings::Entity::find()
            .filter(ai_persona_bindings::Column::PersonaId.eq(id))
            .count(&tx)
            .await?
            > 0
        {
            return Err(NuonoError::Conflict(
                "请先解除此角色的机器人或群组绑定，再删除角色".into(),
            ));
        }
        ai_personas::Entity::delete_by_id(id)
            .exec(&tx)
            .await
            .map_err(write_error)?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_persona_asset(
        &self,
        id: &str,
        kind: PersonaAssetKind,
        filename: Option<String>,
        expected_revision: i64,
    ) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        if let Some(filename) = &filename {
            validate_asset_filename(kind, filename)?;
        }
        let revision = revision_after(expected_revision)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        let mut model = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            revision: Set(revision),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            ..Default::default()
        };
        match kind {
            PersonaAssetKind::Avatar => model.avatar_filename = Set(filename),
            PersonaAssetKind::Portrait => model.portrait_filename = Set(filename),
            PersonaAssetKind::ReferenceAudio => model.reference_audio_filename = Set(filename),
            PersonaAssetKind::Sticker => {
                return Err(NuonoError::Validation(
                    "表情包请使用专属上传与删除接口管理".into(),
                ));
            }
        }
        let row = model.update(&tx).await.map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn add_persona_sticker(
        &self,
        id: &str,
        mut sticker: PersonaSticker,
        expected_revision: i64,
    ) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        validate_persona_id(&sticker.id)?;
        sticker.label = validate_optional_sticker_label(&sticker.label)?;
        sticker.description = validate_sticker_description(&sticker.description)?;
        validate_asset_filename(PersonaAssetKind::Sticker, &sticker.filename)?;
        let revision = revision_after(expected_revision)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        let mut stickers: Vec<PersonaSticker> =
            serde_json::from_str(&current.stickers).unwrap_or_default();
        stickers.push(sticker);
        let row = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            stickers: Set(serde_json::to_string(&stickers)?),
            revision: Set(revision),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            ..Default::default()
        }
        .update(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn update_persona_sticker(
        &self,
        id: &str,
        sticker_id: &str,
        label: &str,
        description: &str,
        expected_revision: i64,
    ) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        validate_persona_id(sticker_id)?;
        let label = validate_optional_sticker_label(label)?;
        let description = validate_sticker_description(description)?;
        let revision = revision_after(expected_revision)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        let mut stickers: Vec<PersonaSticker> =
            serde_json::from_str(&current.stickers).unwrap_or_default();
        let Some(target) = stickers.iter_mut().find(|item| item.id == sticker_id) else {
            return Err(NuonoError::NotFound("表情包不存在".into()));
        };
        target.label = label;
        target.description = description;
        let row = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            stickers: Set(serde_json::to_string(&stickers)?),
            revision: Set(revision),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            ..Default::default()
        }
        .update(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn remove_persona_sticker(
        &self,
        id: &str,
        sticker_id: &str,
        expected_revision: i64,
    ) -> Result<PersonaRecord> {
        validate_persona_id(id)?;
        validate_persona_id(sticker_id)?;
        let revision = revision_after(expected_revision)?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        let current = self.locked_persona(id, &tx).await?;
        if current.revision != expected_revision {
            return Err(NuonoError::Conflict("角色已被修改，请刷新后重试".into()));
        }
        let mut stickers: Vec<PersonaSticker> =
            serde_json::from_str(&current.stickers).unwrap_or_default();
        let before = stickers.len();
        stickers.retain(|item| item.id != sticker_id);
        if stickers.len() == before {
            return Err(NuonoError::NotFound("表情包不存在".into()));
        }
        let row = ai_personas::ActiveModel {
            id: Set(id.to_owned()),
            stickers: Set(serde_json::to_string(&stickers)?),
            revision: Set(revision),
            updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            ..Default::default()
        }
        .update(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(row.into())
    }

    pub async fn list_ai_persona_bindings(&self) -> Result<Vec<PersonaBinding>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        Ok(ai_persona_bindings::Entity::find()
            .order_by_asc(ai_persona_bindings::Column::Platform)
            .order_by_asc(ai_persona_bindings::Column::BotId)
            .order_by_asc(ai_persona_bindings::Column::GroupId)
            .order_by_asc(ai_persona_bindings::Column::TargetKey)
            .all(self.orm())
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    pub async fn upsert_ai_persona_binding(&self, binding: PersonaBinding) -> Result<()> {
        binding.validate()?;
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        // 对目标角色卡加锁，配合外键 ON DELETE RESTRICT 使「绑定群组」与「删除角色卡」严格串行化。
        self.locked_persona(&binding.persona_id, &tx).await?;
        let target_key = binding.key().canonical_key();
        ai_persona_bindings::Entity::insert(ai_persona_bindings::ActiveModel {
            target_key: Set(target_key),
            platform: Set(binding.platform),
            bot_id: Set(binding.bot_id),
            group_id: Set(binding.group_id),
            namespace: Set(binding.namespace),
            persona_id: Set(binding.persona_id),
        })
        .on_conflict(
            OnConflict::column(ai_persona_bindings::Column::TargetKey)
                .update_column(ai_persona_bindings::Column::PersonaId)
                .to_owned(),
        )
        .exec(&tx)
        .await
        .map_err(write_error)?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_ai_persona_binding(&self, key: &PersonaBindingKey) -> Result<()> {
        key.validate()?;
        if !self.is_ai_module_installed().await? {
            return Ok(());
        }
        ai_persona_bindings::Entity::delete_by_id(key.canonical_key())
            .exec(self.orm())
            .await?;
        Ok(())
    }

    /// 按管理员界面当前看到的绑定关系执行条件解绑：若期间该群组已被并发改绑到其他角色卡，则拒绝删除并提示刷新。
    pub async fn remove_ai_persona_binding_if(
        &self,
        key: &PersonaBindingKey,
        expected_persona_id: &str,
    ) -> Result<()> {
        key.validate()?;
        validate_persona_id(expected_persona_id)?;
        if !self.is_ai_module_installed().await? {
            return Ok(());
        }
        let target_key = key.canonical_key();
        let tx = self.begin_write().await?;
        let mut query = ai_persona_bindings::Entity::find_by_id(&target_key);
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        if let Some(current) = query.one(&tx).await? {
            if current.persona_id != expected_persona_id {
                return Err(NuonoError::Conflict(
                    "该目标已分配给其他角色，请刷新后重试".into(),
                ));
            }
            let deleted = ai_persona_bindings::Entity::delete_many()
                .filter(ai_persona_bindings::Column::TargetKey.eq(target_key))
                .filter(ai_persona_bindings::Column::PersonaId.eq(expected_persona_id))
                .exec(&tx)
                .await?;
            if deleted.rows_affected != 1 {
                return Err(NuonoError::Conflict(
                    "角色分配已发生变化，请刷新后重试".into(),
                ));
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn resolve_ai_persona(
        &self,
        key: &PersonaBindingKey,
    ) -> Result<Option<PersonaRecord>> {
        key.validate()?;
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        // 使用单条带子查询的 SQL 在同一快照内完成绑定关系查找与已启用角色卡的解析。
        let mut binding = Query::select();
        binding
            .column(ai_persona_bindings::Column::PersonaId)
            .from(ai_persona_bindings::Entity)
            .and_where(ai_persona_bindings::Column::TargetKey.eq(key.canonical_key()))
            .and_where(ai_persona_bindings::Column::Platform.eq(&key.platform))
            .and_where(ai_persona_bindings::Column::BotId.eq(&key.bot_id))
            .and_where(ai_persona_bindings::Column::GroupId.eq(&key.group_id));
        if let Some(namespace) = &key.namespace {
            binding.and_where(ai_persona_bindings::Column::Namespace.eq(namespace));
        } else {
            binding.and_where(ai_persona_bindings::Column::Namespace.is_null());
        }
        Ok(ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .filter(ai_personas::Column::Enabled.eq(true))
            .filter(ai_personas::Column::Id.in_subquery(binding.to_owned()))
            .one(self.orm())
            .await?
            .map(Into::into))
    }

    /// 供后台睡眠整理按 `(platform, group_id)` 查找群绑定的启用角色卡。
    pub async fn resolve_persona_for_group_scope(
        &self,
        platform: &str,
        group_id: &str,
    ) -> Result<Option<PersonaRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let mut binding = Query::select();
        binding
            .column(ai_persona_bindings::Column::PersonaId)
            .from(ai_persona_bindings::Entity)
            .and_where(ai_persona_bindings::Column::Platform.eq(platform))
            .and_where(ai_persona_bindings::Column::GroupId.eq(group_id));
        Ok(ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .filter(ai_personas::Column::Enabled.eq(true))
            .filter(ai_personas::Column::Id.in_subquery(binding.to_owned()))
            .order_by_desc(ai_personas::Column::UpdatedAt)
            .one(self.orm())
            .await?
            .map(Into::into))
    }

    /// 按会话类型（群聊/频道 或 私聊）解析全局兜底角色卡；专用范围优先于 `global`。
    pub async fn resolve_default_ai_persona(
        &self,
        is_group: bool,
    ) -> Result<Option<PersonaRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let dedicated = if is_group {
            PersonaScope::AllGroups.as_str()
        } else {
            PersonaScope::AllPrivate.as_str()
        };
        let rows = ai_personas::Entity::find()
            .filter(ai_personas::Column::OwnerUserId.is_null())
            .filter(ai_personas::Column::Enabled.eq(true))
            .filter(ai_personas::Column::Scope.is_in([dedicated, PersonaScope::Global.as_str()]))
            .order_by_asc(ai_personas::Column::Id)
            .all(self.orm())
            .await?;
        let chosen = rows
            .iter()
            .find(|row| row.scope == dedicated)
            .or_else(|| rows.first())
            .cloned();
        Ok(chosen.map(Into::into))
    }
}
