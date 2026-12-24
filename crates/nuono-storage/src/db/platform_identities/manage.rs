//! 平台身份查询、管理员绑定/解绑、用户解绑与过期挑战清理。

use nuono_domain::IdentityRef;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set, Statement, sea_query::Expr,
};

use super::{
    AccountPlatformIdentityView, CHALLENGE_RETENTION_MS, PlatformIdentityView,
    detach_identity_to_fresh_shadow_on, identities, identity_parts, identity_query,
};
use crate::db::Database;
use crate::db::account_merge::merge_shadow_into_user_on;
use crate::db::account_state::{
    AuditEvent, append_audit_on, cancel_proofs_on, challenges, sessions,
};
use crate::{
    entity::users,
    error::{NuonoError, Result},
    identity_resolver::resolve_canonical_user_id_on,
};

impl Database {
    /// 列出指定账号当前已绑定的所有外部聊天平台身份。
    pub async fn platform_identities(&self, user_id: i64) -> Result<Vec<PlatformIdentityView>> {
        let rows = identities::Entity::find()
            .filter(identities::Column::UserId.eq(user_id))
            .order_by_asc(identities::Column::Id)
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// 列出全站所有已绑定且已验证的外部平台身份及其继承到的聊天权限等级（仅正式注册账号）。
    pub async fn list_account_platform_identities(
        &self,
    ) -> Result<Vec<AccountPlatformIdentityView>> {
        let sql = "SELECT pi.id, pi.user_id, u.username, u.role, u.status, \
                   pi.platform, pi.namespace, pi.identity_kind, pi.native_user_id, \
                   pi.revision, pi.verified_at_ms \
                   FROM nuono_platform_identities pi \
                   JOIN nuono_users u ON u.id = pi.user_id \
                   WHERE pi.verified_at_ms IS NOT NULL AND u.account_kind = 'registered' \
                   ORDER BY CASE u.role WHEN 'owner' THEN 0 WHEN 'admin' THEN 1 ELSE 2 END, \
                            u.username ASC, pi.platform ASC, pi.id ASC";
        let rows = self
            .orm()
            .query_all_raw(Statement::from_string(self.backend(), sql))
            .await?;
        let mut views = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("", "id")?;
            let user_id: i64 = row.try_get("", "user_id")?;
            let username: String = row.try_get("", "username")?;
            let user_role: String = row.try_get("", "role")?;
            let user_status: String = row.try_get("", "status")?;
            let platform: String = row.try_get("", "platform")?;
            let namespace: String = row.try_get("", "namespace")?;
            let identity_kind: String = row.try_get("", "identity_kind")?;
            let native_user_id: String = row.try_get("", "native_user_id")?;
            let revision: i64 = row.try_get("", "revision")?;
            let verified_at_ms: Option<i64> = row.try_get("", "verified_at_ms")?;
            let chat_permission = if user_status == "active" {
                match user_role.as_str() {
                    "owner" => "BotOwner",
                    "admin" => "BotAdmin",
                    _ => "Everyone",
                }
            } else {
                "Everyone"
            }
            .to_owned();
            views.push(AccountPlatformIdentityView {
                id: id.to_string(),
                user_id: user_id.to_string(),
                username,
                user_role,
                user_status,
                platform,
                namespace,
                identity_kind,
                native_user_id,
                revision: revision.to_string(),
                verified_at_ms: verified_at_ms.map(|v| v.to_string()),
                chat_permission,
            });
        }
        Ok(views)
    }

    /// 列出所有活跃站点所有者（`role = 'owner'`）的内部账号 ID，以及他们在指定聊天平台上已验证绑定的原生用户 ID。
    ///
    /// 用于 AI 异常告警：内部账号列表用于站内通知兜底，同平台原生用户 ID 列表用于通过当前机器人私聊直达站长。
    /// `milky` 与 `onebot` 同属 QQ 生态，查询 `milky` 时会兼容匹配站长已绑定的 `onebot` QQ 身份。
    pub async fn active_owner_alert_targets(
        &self,
        platform: &str,
    ) -> Result<(Vec<i64>, Vec<String>)> {
        let owner_ids: Vec<i64> = users::orm::Entity::find()
            .select_only()
            .column(users::orm::Column::Id)
            .filter(users::orm::Column::Role.eq(crate::db::ROLE_OWNER))
            .filter(users::orm::Column::Status.eq("active"))
            .filter(users::orm::Column::AccountKind.eq(users::ACCOUNT_KIND_REGISTERED))
            .order_by_asc(users::orm::Column::Id)
            .into_tuple()
            .all(self.orm())
            .await?;
        if owner_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let canonical = nuono_app::agent::output::normalize_platform_key(platform);
        let mut platform_candidates: Vec<String> = Vec::new();
        let trimmed = platform.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            platform_candidates.push(trimmed);
        }
        if !canonical.is_empty() && !platform_candidates.contains(&canonical) {
            platform_candidates.push(canonical.clone());
        }
        if matches!(canonical.as_str(), "milky" | "onebot") {
            for candidate in ["onebot", "milky"] {
                if !platform_candidates.iter().any(|p| p == candidate) {
                    platform_candidates.push(candidate.to_owned());
                }
            }
        }

        let mut native_targets = Vec::new();
        if !platform_candidates.is_empty() {
            let rows = identities::Entity::find()
                .filter(identities::Column::UserId.is_in(owner_ids.clone()))
                .filter(identities::Column::VerifiedAtMs.is_not_null())
                .filter(identities::Column::Platform.is_in(platform_candidates))
                .order_by_asc(identities::Column::Id)
                .all(self.orm())
                .await?;
            for row in rows {
                let uid = row.native_user_id.trim();
                if !uid.is_empty() && !native_targets.iter().any(|existing| existing == uid) {
                    native_targets.push(uid.to_owned());
                }
            }
        }
        Ok((owner_ids, native_targets))
    }

    /// 由站点所有者直接将外部聊天平台身份绑定到指定活跃正式账号（支持直接新建绑定及自动合并占位账号）。
    pub async fn admin_bind_platform_identity(
        &self,
        actor_user_id: i64,
        target_user_id: i64,
        identity: &IdentityRef,
    ) -> Result<PlatformIdentityView> {
        let (platform, namespace, kind, native) = identity_parts(identity)?;
        let tx = self.begin_write().await?;
        let pre_existing = identity_query(identity)?.one(&tx).await?;
        let mut lock_ids = vec![target_user_id];
        if let Some(ref existing) = pre_existing {
            lock_ids.push(resolve_canonical_user_id_on(&tx, existing.user_id).await?);
        }
        crate::group_authorizations::lock_accounts(&tx, &lock_ids).await?;

        let target_user = users::orm::Entity::find_by_id(target_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("目标账号不存在".into()))?;
        if target_user.status != "active"
            || target_user.account_kind != users::ACCOUNT_KIND_REGISTERED
        {
            return Err(NuonoError::Validation(
                "已停用或非正式账号无法绑定新的平台身份".into(),
            ));
        }

        let now = crate::clock::db_now().timestamp_millis();
        let operation_id = uuid::Uuid::new_v4().to_string();
        let mut query = identity_query(identity)?;
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let existing = query.one(&tx).await?;
        let mut merged_shadow_id: Option<i64> = None;
        let (identity_id, final_revision) = match existing {
            None => {
                // 分支 B：直接插入并归属到目标账号。
                let id = identities::Entity::insert(identities::ActiveModel {
                    platform: Set(platform.clone()),
                    namespace: Set(namespace.clone()),
                    identity_kind: Set(kind.clone()),
                    native_user_id: Set(native.clone()),
                    user_id: Set(target_user_id),
                    verified_at_ms: Set(Some(now)),
                    revision: Set(1),
                    created_at_ms: Set(now),
                    updated_at_ms: Set(now),
                    ..Default::default()
                })
                .exec(&tx)
                .await?
                .last_insert_id;
                (id, 1)
            }
            Some(row) => {
                let owner_id = resolve_canonical_user_id_on(&tx, row.user_id).await?;
                if owner_id == target_user_id && row.verified_at_ms.is_some() {
                    return Err(NuonoError::Conflict("该平台身份已绑定到此账号".into()));
                }
                if owner_id != target_user_id {
                    let owner = users::orm::Entity::find_by_id(owner_id)
                        .one(&tx)
                        .await?
                        .ok_or_else(|| NuonoError::Conflict("原归属账号不存在".into()))?;
                    if owner.account_kind == users::ACCOUNT_KIND_REGISTERED {
                        return Err(NuonoError::Conflict(
                            "该平台身份已绑定到其他账号，请先解除原绑定".into(),
                        ));
                    }
                    merge_shadow_into_user_on(&tx, owner.id, target_user_id, &operation_id, None)
                        .await?;
                    merged_shadow_id = Some(owner.id);
                }
                let updated = identities::Entity::find_by_id(row.id)
                    .one(&tx)
                    .await?
                    .ok_or_else(|| NuonoError::Internal("平台身份读取失败".into()))?;
                let next_rev = updated.revision + 1;
                identities::Entity::update_many()
                    .col_expr(identities::Column::UserId, Expr::value(target_user_id))
                    .col_expr(identities::Column::VerifiedAtMs, Expr::value(now))
                    .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
                    .col_expr(identities::Column::Revision, Expr::value(next_rev))
                    .filter(identities::Column::Id.eq(row.id))
                    .exec(&tx)
                    .await?;
                (row.id, next_rev)
            }
        };

        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(actor_user_id),
                actor_plugin_id: None,
                action: "identity.admin_bound",
                result: "success",
                subject_user_id: Some(target_user_id),
                group_id: None,
                operation_id: Some(&operation_id),
                details: serde_json::json!({
                    "identity_id": identity_id.to_string(),
                    "platform": platform,
                    "namespace": namespace,
                    "native_user_id": native,
                }),
            },
        )
        .await?;
        tx.commit().await?;
        if let Some(shadow_id) = merged_shadow_id {
            self.invalidate_identity_cache_for_user(shadow_id);
        }
        self.invalidate_identity_cache_for_user(target_user_id);
        self.invalidate_identity_cache_for_ref(identity);

        Ok(PlatformIdentityView {
            id: identity_id.to_string(),
            platform,
            namespace,
            identity_kind: kind,
            native_user_id: native,
            revision: final_revision.to_string(),
        })
    }

    /// 由站点所有者解除指定账号的某个外部平台身份绑定（解绑后该平台身份回退至全新独立占位账号）。
    pub async fn admin_unbind_platform_identity(
        &self,
        actor_user_id: i64,
        target_user_id: i64,
        identity_id: i64,
        revision: i64,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        let mut user_query = users::orm::Entity::find_by_id(target_user_id);
        if self.backend() == DbBackend::Postgres {
            user_query = user_query.lock_exclusive();
        }
        let _target_user = user_query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("目标账号不存在".into()))?;
        let now = crate::clock::db_now().timestamp_millis();
        let changed = detach_identity_to_fresh_shadow_on(
            &tx,
            identity_id,
            target_user_id,
            Some(revision),
            now,
        )
        .await?;
        if changed != 1 {
            return Err(NuonoError::Conflict("绑定已经变化，请刷新后重试".into()));
        }
        cancel_proofs_on(&tx, target_user_id).await?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(actor_user_id),
                actor_plugin_id: None,
                action: "identity.admin_unbound",
                result: "success",
                subject_user_id: Some(target_user_id),
                group_id: None,
                operation_id: Some(&operation_id),
                details: serde_json::json!({
                    "identity_id": identity_id.to_string(),
                }),
            },
        )
        .await?;
        tx.commit().await?;
        self.invalidate_identity_cache_for_user(target_user_id);
        Ok(())
    }

    /// 解除单个外部平台身份与账号的绑定（保留账号自身数据及其他已绑定的平台身份）。
    pub async fn unbind_platform_identity(
        &self,
        user_id: i64,
        identity_id: i64,
        revision: i64,
    ) -> Result<()> {
        self.unbind_identity_on_account(user_id, identity_id, revision, None)
            .await
    }
    pub async fn unbind_platform_identity_in_session(
        &self,
        user_id: i64,
        identity_id: i64,
        revision: i64,
        session: &str,
    ) -> Result<()> {
        self.unbind_identity_on_account(user_id, identity_id, revision, Some(session))
            .await
    }
    async fn unbind_identity_on_account(
        &self,
        user_id: i64,
        identity_id: i64,
        revision: i64,
        session: Option<&str>,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        let user = self.binding_account(&tx, user_id).await?;
        if let Some(session) = session {
            self.require_binding_session(&tx, &user, session).await?;
        }
        let now = crate::clock::db_now().timestamp_millis();
        let changed =
            detach_identity_to_fresh_shadow_on(&tx, identity_id, user_id, Some(revision), now)
                .await?;
        if changed != 1 {
            return Err(NuonoError::Conflict("绑定已经变化，请刷新后重试".into()));
        }
        cancel_proofs_on(&tx, user_id).await?;
        self.binding_audit(
            &tx,
            user_id,
            "identity.unbound",
            &uuid::Uuid::new_v4().to_string(),
            identity_id,
            now,
        )
        .await?;
        tx.commit().await?;
        self.invalidate_identity_cache_for_user(user_id);
        Ok(())
    }

    pub(super) async fn binding_audit(
        &self,
        tx: &DatabaseTransaction,
        user_id: i64,
        action: &str,
        operation: &str,
        identity_id: i64,
        now: i64,
    ) -> Result<()> {
        tx.execute_raw(Statement::from_sql_and_values(self.backend(),
            "INSERT INTO nuono_audit_events (occurred_at_ms, actor_user_id, action, result, subject_user_id, operation_id, details_json) VALUES ($1,$2,$3,'success',$2,$4,$5)",
            [now.into(), user_id.into(), action.into(), operation.into(),
                serde_json::json!({"identity_id": identity_id.to_string()}).to_string().into()])).await?;
        Ok(())
    }

    /// 清理已过期超过 24 小时的账号挑战票据与过期会话（保留历史审计事件）。
    pub async fn delete_stale_account_challenges(&self) -> Result<u64> {
        let cutoff = crate::clock::db_now().timestamp_millis() - CHALLENGE_RETENTION_MS;
        let tx = self.begin_write().await?;
        for column in ["source_proof_id", "target_proof_id"] {
            tx.execute_raw(Statement::from_sql_and_values(self.backend(),format!("UPDATE nuono_account_merge_jobs SET {column}=NULL WHERE {column} IN (SELECT id FROM nuono_account_challenges WHERE expires_at_ms<=$1)"),[cutoff.into()])).await?;
        }
        let deleted = challenges::Entity::delete_many()
            .filter(challenges::Column::ExpiresAtMs.lte(cutoff))
            .exec(&tx)
            .await?
            .rows_affected;
        // 先解除挑战记录对过期会话的外键引用并将未完成的挑战置为 cancelled，再删除过期会话行。
        tx.execute_raw(Statement::from_sql_and_values(self.backend(),"UPDATE nuono_account_challenges SET session_id=NULL,state=CASE WHEN state IN ('pending','candidate') THEN 'cancelled' ELSE state END,revision=revision+1,updated_at_ms=$2 WHERE session_id IN (SELECT id FROM nuono_sessions WHERE expires_at_ms<=$1)",[cutoff.into(),crate::clock::db_now().timestamp_millis().into()])).await?;
        sessions::Entity::delete_many()
            .filter(sessions::Column::ExpiresAtMs.lte(cutoff))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// 根据平台适配器提供的完整平台用户身份，解析其当前已验证绑定的活跃正式账号 ID（未绑定或占位账号返回 `None`）。
    pub async fn account_for_platform_identity(
        &self,
        identity: &IdentityRef,
    ) -> Result<Option<i64>> {
        let Some(row) = identity_query(identity)?.one(self.orm()).await? else {
            return Ok(None);
        };
        if row.verified_at_ms.is_none() {
            return Ok(None);
        }
        let canonical = resolve_canonical_user_id_on(self.orm(), row.user_id).await?;
        Ok(users::orm::Entity::find_by_id(canonical)
            .filter(users::orm::Column::Status.eq("active"))
            .filter(users::orm::Column::AccountKind.eq(users::ACCOUNT_KIND_REGISTERED))
            .one(self.orm())
            .await?
            .map(|user| user.id))
    }
}
