//! 按角色与作用域隔离的人格自我演化层持久化（支持版本历史、锁定与回滚）。
use nuono_app::agent::store::{PersonaEvolutionRecord, PersonaEvolutionRevision};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

use super::Database;
use crate::entity::agent_persona_evolutions as evolutions;
use crate::error::{NuonoError, Result};

const MAX_EVOLUTION_HISTORY: usize = 10;

fn to_record(row: evolutions::Model) -> PersonaEvolutionRecord {
    let history = serde_json::from_str::<Vec<PersonaEvolutionRevision>>(&row.history_json)
        .unwrap_or_default();
    PersonaEvolutionRecord {
        persona_id: row.persona_id,
        scope_type: row.scope_type,
        scope_key: row.scope_key,
        notes: row.notes,
        version: row.version,
        locked: row.locked,
        history,
        source_fingerprint: row.source_fingerprint,
        updated_at: crate::clock::load_time(row.updated_at),
    }
}

impl Database {
    /// 读取指定角色与作用域下的人格演化记录。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn agent_persona_evolution(
        &self,
        persona_id: &str,
        scope_type: &str,
        scope_key: &str,
    ) -> Result<Option<PersonaEvolutionRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let row = evolutions::Entity::find_by_id((
            persona_id.to_owned(),
            scope_type.to_owned(),
            scope_key.to_owned(),
        ))
        .one(self.orm())
        .await?;
        Ok(row.map(to_record))
    }

    /// 按可选条件列出人格演化记录（按更新时间倒序）。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_persona_evolutions(
        &self,
        persona_id: Option<&str>,
        scope_type: Option<&str>,
        scope_key: Option<&str>,
        limit: u64,
    ) -> Result<Vec<PersonaEvolutionRecord>> {
        if limit == 0 || !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let mut query = evolutions::Entity::find();
        if let Some(persona_id) = persona_id {
            query = query.filter(evolutions::Column::PersonaId.eq(persona_id));
        }
        if let Some(scope_type) = scope_type {
            query = query.filter(evolutions::Column::ScopeType.eq(scope_type));
        }
        if let Some(scope_key) = scope_key {
            query = query.filter(evolutions::Column::ScopeKey.eq(scope_key));
        }
        let rows = query
            .order_by_desc(evolutions::Column::UpdatedAt)
            .limit(limit.min(200))
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(to_record).collect())
    }

    /// 原子保存或更新人格演化记录；若该记录已被管理员锁定，则拒绝覆写并返回 `Ok(false)`。
    #[tracing::instrument(skip(self, record), err(Debug))]
    pub async fn save_persona_evolution(&self, mut record: PersonaEvolutionRecord) -> Result<bool> {
        self.ensure_ai_module().await?;
        if !matches!(record.scope_type.as_str(), "user" | "group") {
            return Err(NuonoError::Validation(
                "人格演化层作用域仅支持 user 或 group".into(),
            ));
        }
        if record.history.len() > MAX_EVOLUTION_HISTORY {
            let drain = record.history.len() - MAX_EVOLUTION_HISTORY;
            record.history.drain(..drain);
        }
        let history_json = serde_json::to_string(&record.history)?;
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, &record.scope_key).await?;
        let mut query = evolutions::Entity::find_by_id((
            record.persona_id.clone(),
            record.scope_type.clone(),
            record.scope_key.clone(),
        ));
        if self.backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let existing = query.one(&tx).await?;
        match existing {
            Some(current) => {
                if current.locked {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let mut active: evolutions::ActiveModel = current.into();
                active.notes = Set(record.notes);
                active.version = Set(record.version.max(1));
                active.history_json = Set(history_json);
                active.source_fingerprint = Set(record.source_fingerprint);
                active.updated_at = Set(crate::clock::store_time(record.updated_at));
                active.update(&tx).await?;
            }
            None => {
                evolutions::ActiveModel {
                    persona_id: Set(record.persona_id),
                    scope_type: Set(record.scope_type),
                    scope_key: Set(record.scope_key),
                    notes: Set(record.notes),
                    version: Set(record.version.max(1)),
                    locked: Set(record.locked),
                    history_json: Set(history_json),
                    source_fingerprint: Set(record.source_fingerprint),
                    updated_at: Set(crate::clock::store_time(record.updated_at)),
                }
                .insert(&tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 锁定或解锁指定人格演化记录，防止睡眠整理继续改写。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn set_persona_evolution_locked(
        &self,
        persona_id: &str,
        scope_type: &str,
        scope_key: &str,
        locked: bool,
    ) -> Result<Option<PersonaEvolutionRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, scope_key).await?;
        let mut query = evolutions::Entity::find_by_id((
            persona_id.to_owned(),
            scope_type.to_owned(),
            scope_key.to_owned(),
        ));
        if self.backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let Some(current) = query.one(&tx).await? else {
            return Ok(None);
        };
        let mut active: evolutions::ActiveModel = current.into();
        active.locked = Set(locked);
        active.updated_at = Set(crate::clock::store_time(crate::clock::db_now()));
        let updated = active.update(&tx).await?;
        tx.commit().await?;
        Ok(Some(to_record(updated)))
    }

    /// 将指定人格演化记录回滚到历史中的目标版本；`target_version` 为 `None` 时清空当前演化笔记。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn rollback_persona_evolution(
        &self,
        persona_id: &str,
        scope_type: &str,
        scope_key: &str,
        target_version: Option<i64>,
        reason: &str,
    ) -> Result<Option<PersonaEvolutionRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, scope_key).await?;
        let mut query = evolutions::Entity::find_by_id((
            persona_id.to_owned(),
            scope_type.to_owned(),
            scope_key.to_owned(),
        ));
        if self.backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let Some(current) = query.one(&tx).await? else {
            return Ok(None);
        };
        let mut history =
            serde_json::from_str::<Vec<PersonaEvolutionRevision>>(&current.history_json)
                .unwrap_or_default();
        let next_notes = match target_version {
            Some(version) => history
                .iter()
                .find(|rev| rev.version == version)
                .map(|rev| rev.notes.clone())
                .ok_or_else(|| NuonoError::NotFound(format!("未找到历史版本 v{version}")))?,
            None => String::new(),
        };
        let now = crate::clock::db_now();
        history.push(PersonaEvolutionRevision {
            version: current.version,
            notes: current.notes.clone(),
            reason: if reason.trim().is_empty() {
                "管理员回滚前快照".into()
            } else {
                reason.trim().to_owned()
            },
            updated_at: crate::clock::load_time(current.updated_at),
        });
        if history.len() > MAX_EVOLUTION_HISTORY {
            let drain = history.len() - MAX_EVOLUTION_HISTORY;
            history.drain(..drain);
        }
        let next_version = current.version.saturating_add(1);
        let mut active: evolutions::ActiveModel = current.into();
        active.notes = Set(next_notes);
        active.version = Set(next_version);
        active.history_json = Set(serde_json::to_string(&history)?);
        // 回滚后清空指纹，避免睡眠任务误以为内容无变化而跳过或冲突。
        active.source_fingerprint = Set(String::new());
        active.updated_at = Set(crate::clock::store_time(now));
        let updated = active.update(&tx).await?;
        tx.commit().await?;
        Ok(Some(to_record(updated)))
    }
}
