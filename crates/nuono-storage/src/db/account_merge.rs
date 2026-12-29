//! 双重身份验证的账号合并：预检快照、核心归属迁移、插件数据迁移与完成回执在同一事务内原子提交。

mod core_merge;
mod guard;
mod participants;
#[cfg(test)]
mod tests;

pub(crate) use guard::ParticipantTransaction;
pub use guard::{AccountMergeView, MergeCredentials};
pub use participants::{AccountMergeExecution, AccountMergeService, MergeExecutionOptions};
pub(crate) use participants::{
    merge_shadow_into_user_on, shadow_merge_plan_digest, shadow_merge_plan_on,
};

use super::{
    Database,
    account_state::{self, AuditEvent, append_audit_on, challenges, session_on, token_hash},
};
use crate::{
    entity::users,
    error::{NuonoError, Result},
};
use core_merge::{merge_core, merge_plan, merge_plugin_state};
use guard::{digest, jobs, proof, rejected, second_factor, validate_proof};
use nuono_app::{account_merge::*, plugin_manifest::AccountMergePolicy};
use participants::{lock_pair, reference_count, retained_plugin_references};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, Statement,
    sea_query::{Expr, ExprTrait},
};
use serde_json::json;

impl Database {
    pub async fn prepare_account_merge(
        &self,
        target_id: i64,
        session_token: &str,
        credentials: MergeCredentials<'_>,
    ) -> Result<AccountMergeView> {
        let source = self
            .verify_user_password(credentials.source_username, credentials.source_password)
            .await?
            .ok_or_else(|| NuonoError::PermissionDenied("来源账号凭据不正确".into()))?;
        let target = self
            .authenticate_session(session_token)
            .await?
            .filter(|u| u.id == target_id)
            .ok_or_else(|| NuonoError::PermissionDenied("会话已失效".into()))?;
        if !self
            .password_work
            .verify(credentials.target_password, &target.password_hash)
            .await?
        {
            return Err(NuonoError::PermissionDenied("保留账号的密码不正确".into()));
        }
        if source.id == target_id {
            return Err(rejected("不能合并同一个账号"));
        }
        let tx = self.begin_write().await?;
        let (source_row, target_row) = lock_pair(&tx, source.id, target_id).await?;
        if source_row.status != "active" || target_row.status != "active" {
            return Err(rejected("账号不可用"));
        }
        if source_row.auth_epoch != source.auth_epoch
            || target_row.auth_epoch != target.auth_epoch
            || source_row.password_hash.as_deref() != Some(source.password_hash.as_str())
            || target_row.password_hash.as_deref() != Some(target.password_hash.as_str())
        {
            return Err(rejected("凭据已变化，请重新验证"));
        }
        if source_row.role == "owner" || target_row.role == "owner" {
            return Err(rejected("owner 账号须先单独完成角色转移，再进行账号合并"));
        }
        let session = session_on(&tx, token_hash(session_token), true)
            .await?
            .filter(|s| s.user_id == target_id && s.auth_epoch == target_row.auth_epoch)
            .ok_or_else(|| rejected("会话已失效"))?;
        let now = crate::clock::db_now().timestamp_millis();
        let recent = jobs::Entity::find()
            .filter(jobs::Column::TargetUserId.eq(target_id))
            .filter(jobs::Column::CreatedAtMs.gt(now - 600_000))
            .all(&tx)
            .await?;
        if recent.len() >= 5 {
            return Err(rejected("账号合并请求过于频繁，请稍后重试"));
        }
        second_factor(&tx, &source_row, credentials.source_second_factor).await?;
        second_factor(&tx, &target_row, credentials.target_second_factor).await?;
        let context = AccountMergeContext {
            operation_id: uuid::Uuid::new_v4().to_string(),
            source_user_id: source.id,
            target_user_id: target_id,
        };
        let plan = merge_plan(&tx, &context, &source_row, &target_row).await?;
        let source_proof = proof(
            &tx,
            &source_row,
            target_id,
            &session.id,
            &context.operation_id,
        )
        .await?;
        let target_proof = proof(
            &tx,
            &target_row,
            target_id,
            &session.id,
            &context.operation_id,
        )
        .await?;
        let job = jobs::ActiveModel {
            id: Set(context.operation_id.clone()),
            source_user_id: Set(source.id),
            target_user_id: Set(target_id),
            source_proof_id: Set(Some(source_proof)),
            target_proof_id: Set(Some(target_proof)),
            status: Set("ready".into()),
            plan_json: Set(plan.to_string()),
            failure_code: Set(None),
            completed_at_ms: Set(None),
            revision: Set(1),
            created_at_ms: Set(now),
            updated_at_ms: Set(now),
        }
        .insert(&tx)
        .await?;
        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(target_id),
                actor_plugin_id: None,
                action: "account.merge_prepared",
                result: "success",
                subject_user_id: Some(source.id),
                group_id: None,
                operation_id: Some(&context.operation_id),
                details: json!({"target_user_id":target_id.to_string()}),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(job.into())
    }
    pub async fn cancel_account_merge(
        &self,
        target_id: i64,
        session_token: &str,
        id: &str,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        let user = account_state::locked_user(&tx, target_id).await?;
        let session = session_on(&tx, token_hash(session_token), true)
            .await?
            .filter(|s| s.user_id == target_id && s.auth_epoch == user.auth_epoch)
            .ok_or_else(|| rejected("会话已失效"))?;
        let job = jobs::Entity::find_by_id(id)
            .filter(jobs::Column::TargetUserId.eq(target_id))
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("合并请求不存在".into()))?;
        if job.status == "completed" {
            return Err(rejected("已完成的合并不能撤销"));
        }
        if job.status != "cancelled" {
            let now = crate::clock::db_now().timestamp_millis();
            for proof_id in [job.source_proof_id, job.target_proof_id]
                .into_iter()
                .flatten()
            {
                challenges::Entity::update_many()
                    .col_expr(challenges::Column::State, Expr::value("cancelled"))
                    .col_expr(
                        challenges::Column::Revision,
                        Expr::col(challenges::Column::Revision).add(1),
                    )
                    .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
                    .filter(challenges::Column::Id.eq(proof_id))
                    .filter(challenges::Column::SessionId.eq(&session.id))
                    .filter(challenges::Column::State.eq("pending"))
                    .exec(&tx)
                    .await?;
            }
            jobs::Entity::update_many()
                .col_expr(jobs::Column::Status, Expr::value("cancelled"))
                .col_expr(
                    jobs::Column::Revision,
                    Expr::col(jobs::Column::Revision).add(1),
                )
                .col_expr(jobs::Column::UpdatedAtMs, Expr::value(now))
                .filter(jobs::Column::Id.eq(id))
                .filter(jobs::Column::Status.ne("completed"))
                .exec(&tx)
                .await?;
            append_audit_on(
                &tx,
                AuditEvent {
                    actor_user_id: Some(target_id),
                    actor_plugin_id: None,
                    action: "account.merge_cancelled",
                    result: "success",
                    subject_user_id: Some(job.source_user_id),
                    group_id: None,
                    operation_id: Some(id),
                    details: json!({}),
                },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn account_merge_history(&self, target_id: i64) -> Result<Vec<AccountMergeView>> {
        Ok(jobs::Entity::find()
            .filter(jobs::Column::TargetUserId.eq(target_id))
            .order_by_desc(jobs::Column::CreatedAtMs)
            .limit(20)
            .all(self.orm())
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }
    pub async fn account_merge_status(&self, target_id: i64, id: &str) -> Result<AccountMergeView> {
        Ok(jobs::Entity::find_by_id(id)
            .filter(jobs::Column::TargetUserId.eq(target_id))
            .one(self.orm())
            .await?
            .ok_or_else(|| NuonoError::NotFound("合并请求不存在".into()))?
            .into())
    }
    pub async fn confirm_account_merge(
        &self,
        target_id: i64,
        session_token: &str,
        id: &str,
        revision: i64,
        plan_digest: &str,
    ) -> Result<AccountMergeView> {
        let outcome = self
            .apply_account_merge(target_id, session_token, id, revision, plan_digest)
            .await;
        if outcome.is_err() {
            // 失败的合并写事务已被销毁回滚；此处另起事务记录失败状态，不会意外提交半途的合并变更。
            let tx = self.begin_write().await?;
            if let Some(job) = jobs::Entity::find_by_id(id)
                .filter(jobs::Column::TargetUserId.eq(target_id))
                .one(&tx)
                .await?
                && job.status == "ready"
            {
                jobs::Entity::update_many()
                    .col_expr(jobs::Column::Status, Expr::value("failed"))
                    .col_expr(
                        jobs::Column::FailureCode,
                        Expr::value("precondition_or_apply_failed"),
                    )
                    .col_expr(
                        jobs::Column::Revision,
                        Expr::col(jobs::Column::Revision).add(1),
                    )
                    .col_expr(
                        jobs::Column::UpdatedAtMs,
                        Expr::value(crate::clock::db_now().timestamp_millis()),
                    )
                    .filter(jobs::Column::Id.eq(id))
                    .filter(jobs::Column::Status.eq("ready"))
                    .exec(&tx)
                    .await?;
                append_audit_on(
                    &tx,
                    AuditEvent {
                        actor_user_id: Some(target_id),
                        actor_plugin_id: None,
                        action: "account.merge",
                        result: "failed",
                        subject_user_id: Some(job.source_user_id),
                        group_id: None,
                        operation_id: Some(id),
                        details: json!({"code":"precondition_or_apply_failed"}),
                    },
                )
                .await?;
            }
            tx.commit().await?;
        }
        outcome
    }
    async fn apply_account_merge(
        &self,
        target_id: i64,
        session_token: &str,
        id: &str,
        revision: i64,
        plan_digest: &str,
    ) -> Result<AccountMergeView> {
        let tx = self.begin_write().await?;
        let initial = jobs::Entity::find_by_id(id)
            .filter(jobs::Column::TargetUserId.eq(target_id))
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("合并请求不存在".into()))?;
        if initial.status == "completed" {
            return Ok(initial.into());
        }
        let (source, target) = lock_pair(&tx, initial.source_user_id, target_id).await?;
        let mut query = jobs::Entity::find_by_id(id);
        if self.backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let job = query
            .one(&tx)
            .await?
            .ok_or_else(|| rejected("合并请求已不存在"))?;
        if job.status == "completed" {
            return Ok(job.into());
        }
        if source.status != "active" || target.status != "active" {
            return Err(rejected("账号不可用"));
        }
        if job.status != "ready"
            || job.revision != revision
            || digest(job.plan_json.as_bytes()) != plan_digest
        {
            return Err(rejected("合并预览已变化，请重新确认"));
        }
        let session = session_on(&tx, token_hash(session_token), true)
            .await?
            .filter(|s| s.user_id == target_id && s.auth_epoch == target.auth_epoch)
            .ok_or_else(|| rejected("会话已失效"))?;
        validate_proof(
            &tx,
            job.source_proof_id.as_deref(),
            &source,
            &session.id,
            id,
        )
        .await?;
        validate_proof(
            &tx,
            job.target_proof_id.as_deref(),
            &target,
            &session.id,
            id,
        )
        .await?;
        let context = AccountMergeContext {
            operation_id: id.into(),
            source_user_id: source.id,
            target_user_id: target_id,
        };
        let plan = merge_plan(&tx, &context, &source, &target).await?;
        if plan != nuono_domain::scalar::parse_json(&job.plan_json)? {
            return Err(rejected("账号数据或插件版本已变化，请重新预览"));
        }
        merge_core(&tx, &context).await?;
        for plugin in crate::portable::registered_plugins(&tx).await? {
            let Some(item) = plan["plugins"].get(&plugin.plugin_id) else {
                continue;
            };
            let participant = account_merge_participant(&plugin.plugin_id)?
                .ok_or_else(|| rejected("插件合并参与者已卸载"))?;
            let port = ParticipantTransaction {
                tx: &tx,
                tables: crate::portable::manifest_tables(&plugin.manifest)?,
                plugin_id: plugin.plugin_id.clone(),
                source: context.source_user_id,
                target: context.target_user_id,
            };
            let retained = retained_plugin_references(&tx, &plugin.manifest, source.id).await?;
            participant.apply(&context, &item["plan"], &port).await?;
            if retained_plugin_references(&tx, &plugin.manifest, source.id).await? != retained {
                return Err(rejected(format!(
                    "插件 {} 修改了声明保留的历史账号归属",
                    plugin.plugin_id
                )));
            }
            for reference in &plugin.manifest.account_references {
                if reference.merge_policy == AccountMergePolicy::FollowAccount
                    && reference_count(&tx, &reference.table, &reference.column, source.id).await?
                        > 0
                {
                    return Err(rejected(format!(
                        "插件 {} 未完成账号数据转移",
                        plugin.plugin_id
                    )));
                }
            }
        }
        merge_plugin_state(&tx, source.id, target.id).await?;
        for participant in registered_user_merge_participants()? {
            participant.merge_in_tx(&tx, source.id, target.id).await?;
        }
        for plugin in crate::portable::registered_plugins(&tx).await? {
            crate::plugin_global_settings::purge_unused_plugin_secrets_on(&tx, &plugin.plugin_id)
                .await?;
        }
        account_state::revoke_sessions_on(&tx, source.id).await?;
        account_state::revoke_sessions_on(&tx, target.id).await?;
        let now = crate::clock::db_now().timestamp_millis();
        for proof_id in [job.source_proof_id, job.target_proof_id]
            .into_iter()
            .flatten()
        {
            challenges::Entity::update_many()
                .col_expr(challenges::Column::State, Expr::value("consumed"))
                .col_expr(challenges::Column::ConsumedAtMs, Expr::value(now))
                .col_expr(
                    challenges::Column::Revision,
                    Expr::col(challenges::Column::Revision).add(1),
                )
                .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
                .filter(challenges::Column::Id.eq(proof_id))
                .exec(&tx)
                .await?;
        }
        account_state::cancel_proofs_on(&tx, source.id).await?;
        account_state::cancel_proofs_on(&tx, target.id).await?;
        tx.execute_raw(Statement::from_sql_and_values(self.backend(),"UPDATE nuono_users SET username=NULL,username_key=NULL,email=NULL,email_key=NULL,email_verified_at_ms=NULL,password_hash=NULL,totp_secret=NULL,totp_enabled=FALSE,totp_recovery_json='[]',totp_last_counter=NULL,display_name='',birthday='',gender='',bio='',use_for_ai=FALSE,role='user',status='merged',merged_into_user_id=$2,auth_epoch=auth_epoch+1,revision=revision+1,updated_at_ms=$3 WHERE id=$1",[source.id.into(),target.id.into(),now.into()])).await?;
        users::orm::Entity::update_many()
            .col_expr(
                users::orm::Column::AuthEpoch,
                Expr::col(users::orm::Column::AuthEpoch).add(1),
            )
            .col_expr(
                users::orm::Column::Revision,
                Expr::col(users::orm::Column::Revision).add(1),
            )
            .col_expr(users::orm::Column::UpdatedAtMs, Expr::value(now))
            .filter(users::orm::Column::Id.eq(target.id))
            .exec(&tx)
            .await?;
        jobs::Entity::update_many()
            .col_expr(jobs::Column::Status, Expr::value("completed"))
            .col_expr(jobs::Column::CompletedAtMs, Expr::value(now))
            .col_expr(jobs::Column::UpdatedAtMs, Expr::value(now))
            .col_expr(
                jobs::Column::Revision,
                Expr::col(jobs::Column::Revision).add(1),
            )
            .filter(jobs::Column::Id.eq(id))
            .exec(&tx)
            .await?;
        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(target.id),
                actor_plugin_id: None,
                action: "account.merge",
                result: "success",
                subject_user_id: Some(source.id),
                group_id: None,
                operation_id: Some(id),
                details: json!({"target_user_id":target.id.to_string(),"plan_digest":plan_digest}),
            },
        )
        .await?;
        let receipt = jobs::Entity::find_by_id(id)
            .one(&tx)
            .await?
            .ok_or_else(|| rejected("合并回执丢失"))?;
        tx.commit().await?;
        self.invalidate_identity_cache_for_user(source.id);
        self.invalidate_identity_cache_for_user(target.id);
        self.invalidate_plugin_control_plane();
        Ok(receipt.into())
    }

    /// 获取统一的账号合并引擎句柄（编排核心参与者、插件合并参与者和外部注册参与者）。
    pub fn account_merge_service(&self) -> AccountMergeService {
        AccountMergeService::new(self.clone())
    }
}
