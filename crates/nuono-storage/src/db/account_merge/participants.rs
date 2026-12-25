//! 统一账号合并引擎与内置核心表参与者实现（支持双正式账号合并与占位账号合并）。

use super::{
    core_merge::{
        merge_assistant_and_notifications, merge_group_authorizations, merge_plugin_kv_scope,
        merge_plugin_overrides, merge_user_entitlements, move_scope_column, snapshot_declared,
    },
    guard::{ParticipantTransaction, digest, jobs, rejected},
};
use crate::{
    db::{
        Database,
        account_state::{self, AuditEvent, append_audit_on},
    },
    entity::users,
    error::Result,
};
use nuono_app::{account_merge::*, plugin_manifest::AccountMergePolicy};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter,
    QuerySelect, Set, Statement,
    sea_query::{Expr, ExprTrait},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// 账号合并执行选项。
#[derive(Clone, Copy, Debug, Default)]
pub struct MergeExecutionOptions {
    /// 是否同时吊销目标账号会话并递增其 `auth_epoch`（双正式账号合并为 `true`，分支 C 占位合并为 `false`）。
    pub revoke_target_sessions: bool,
    /// `account:{source}` 作用域 KV 冲突时是否严格拒绝（双正式账号双端确认合并为 `true`，占位合并自动按更新时间保留较新者）。
    pub strict_account_kv_conflicts: bool,
}

/// 统一合并引擎执行回执。
#[derive(Clone, Debug, Serialize)]
pub struct AccountMergeExecution {
    pub operation_id: String,
    pub source_user_id: i64,
    pub target_user_id: i64,
    pub steps: Vec<MergeStepSummary>,
}

/// 统一账号合并编排引擎：在单事务内按优先级串行调用核心与插件 `UserMergeParticipant`，
/// 并在提交后立即清除源账号与目标账号的身份解析 LRU 缓存。
#[derive(Clone)]
pub struct AccountMergeService {
    db: Database,
    extra_participants: Vec<std::sync::Arc<dyn UserMergeParticipant>>,
}

impl AccountMergeService {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            extra_participants: Vec::new(),
        }
    }

    /// 附加仅对本次引擎实例生效的合并参与者（常用于集成测试或独立宿主装配）。
    pub fn with_participant(
        mut self,
        participant: std::sync::Arc<dyn UserMergeParticipant>,
    ) -> Self {
        self.extra_participants.push(participant);
        self
    }

    /// 在独立写事务中原子合并 `source_user_id` 到 `target_user_id`，并在提交后立即失效 LRU 缓存。
    pub async fn merge(
        &self,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<AccountMergeExecution> {
        let tx = self.db.begin_write().await?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        let execution = execute_unified_merge_on(
            &tx,
            source_user_id,
            target_user_id,
            &operation_id,
            &self.extra_participants,
            None,
        )
        .await?;
        tx.commit().await?;
        self.db
            .invalidate_identity_cache_for_user(execution.source_user_id);
        self.db
            .invalidate_identity_cache_for_user(execution.target_user_id);
        Ok(execution)
    }
}

pub(super) struct CorePlatformIdentitiesParticipant;
#[async_trait::async_trait]
impl UserMergeParticipant for CorePlatformIdentitiesParticipant {
    fn participant_id(&self) -> &'static str {
        "core:platform_identities"
    }
    fn priority(&self) -> i32 {
        10
    }
    async fn merge_in_tx(
        &self,
        tx: &DatabaseTransaction,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<MergeStepSummary> {
        let now = crate::clock::db_now().timestamp_millis();
        let affected = tx
            .execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "UPDATE nuono_platform_identities SET user_id=$2,revision=revision+1,updated_at_ms=$3 WHERE user_id=$1",
                [source_user_id.into(), target_user_id.into(), now.into()],
            ))
            .await?
            .rows_affected();
        Ok(MergeStepSummary {
            participant_id: self.participant_id().to_owned(),
            migrated_rows: affected,
            deduplicated_rows: 0,
            details: json!({}),
        })
    }
}

pub(super) struct CoreConversationsParticipant;
#[async_trait::async_trait]
impl UserMergeParticipant for CoreConversationsParticipant {
    fn participant_id(&self) -> &'static str {
        "core:conversations"
    }
    fn priority(&self) -> i32 {
        20
    }
    async fn merge_in_tx(
        &self,
        tx: &DatabaseTransaction,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<MergeStepSummary> {
        let backend = tx.get_database_backend();
        let now = crate::clock::db_now().timestamp_millis();
        move_scope_column(
            tx,
            "nuono_conversations",
            "native_chat_id",
            source_user_id,
            target_user_id,
        )
        .await?;
        let convs = tx
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_conversations SET owner_user_id=$2, updated_at_ms=$3 WHERE owner_user_id=$1",
                [source_user_id.into(), target_user_id.into(), now.into()],
            ))
            .await?
            .rows_affected();
        // 仅更新归属用户 ID，保留原 sender_identity_id 不可变平台身份快照。
        let msgs = tx
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_messages SET sender_user_id=$2 WHERE sender_user_id=$1",
                [source_user_id.into(), target_user_id.into()],
            ))
            .await?
            .rows_affected();
        let runs = tx
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_ai_runs SET user_id=$2 WHERE user_id=$1",
                [source_user_id.into(), target_user_id.into()],
            ))
            .await?
            .rows_affected();
        Ok(MergeStepSummary {
            participant_id: self.participant_id().to_owned(),
            migrated_rows: convs + msgs + runs,
            deduplicated_rows: 0,
            details: json!({
                "conversations": convs,
                "messages": msgs,
                "ai_runs": runs,
            }),
        })
    }
}

pub(super) struct CoreEntitlementsParticipant;
#[async_trait::async_trait]
impl UserMergeParticipant for CoreEntitlementsParticipant {
    fn participant_id(&self) -> &'static str {
        "core:entitlements"
    }
    fn priority(&self) -> i32 {
        30
    }
    async fn merge_in_tx(
        &self,
        tx: &DatabaseTransaction,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<MergeStepSummary> {
        let now = crate::clock::db_now().timestamp_millis();
        let (ent_moved, ent_dedup) =
            merge_user_entitlements(tx, source_user_id, target_user_id, now).await?;
        let (auth_moved, auth_dedup) =
            merge_group_authorizations(tx, source_user_id, target_user_id, now).await?;
        let ov_moved = merge_plugin_overrides(tx, source_user_id, target_user_id, now).await?;
        let (scope_moved, scope_dedup) =
            crate::Database::merge_plugin_scope_targets_on(tx, source_user_id, target_user_id)
                .await?;
        let (sub_moved, sub_dedup) =
            crate::Database::merge_plugin_subscriptions_on(tx, source_user_id, target_user_id, now)
                .await?;
        Ok(MergeStepSummary {
            participant_id: self.participant_id().to_owned(),
            migrated_rows: ent_moved + auth_moved + ov_moved + scope_moved + sub_moved,
            deduplicated_rows: ent_dedup + auth_dedup + scope_dedup + sub_dedup,
            details: json!({
                "entitlements_migrated": ent_moved,
                "entitlements_deduplicated": ent_dedup,
                "group_authorizations_migrated": auth_moved,
                "group_authorizations_deduplicated": auth_dedup,
                "plugin_overrides_migrated": ov_moved,
                "plugin_scope_targets_migrated": scope_moved,
                "plugin_scope_targets_deduplicated": scope_dedup,
                "plugin_subscriptions_migrated": sub_moved,
                "plugin_subscriptions_deduplicated": sub_dedup,
            }),
        })
    }
}

pub(super) struct CoreAssistantNotificationsParticipant {
    pub(super) operation_id: String,
}
#[async_trait::async_trait]
impl UserMergeParticipant for CoreAssistantNotificationsParticipant {
    fn participant_id(&self) -> &'static str {
        "core:assistant_notifications"
    }
    fn priority(&self) -> i32 {
        40
    }
    async fn merge_in_tx(
        &self,
        tx: &DatabaseTransaction,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<MergeStepSummary> {
        let migrated = merge_assistant_and_notifications(
            tx,
            &self.operation_id,
            source_user_id,
            target_user_id,
        )
        .await?;
        Ok(MergeStepSummary {
            participant_id: self.participant_id().to_owned(),
            migrated_rows: migrated,
            deduplicated_rows: 0,
            details: json!({}),
        })
    }
}

pub(super) struct CorePluginKvParticipant {
    pub(super) strict_account_conflicts: bool,
}
#[async_trait::async_trait]
impl UserMergeParticipant for CorePluginKvParticipant {
    fn participant_id(&self) -> &'static str {
        "core:plugin_kv"
    }
    fn priority(&self) -> i32 {
        50
    }
    async fn merge_in_tx(
        &self,
        tx: &DatabaseTransaction,
        source_user_id: i64,
        target_user_id: i64,
    ) -> Result<MergeStepSummary> {
        let (moved_acc, dedup_acc) = merge_plugin_kv_scope(
            tx,
            &format!("account:{source_user_id}"),
            &format!("account:{target_user_id}"),
            self.strict_account_conflicts,
        )
        .await?;
        let (moved_usr, dedup_usr) = merge_plugin_kv_scope(
            tx,
            &format!("user:{source_user_id}"),
            &format!("user:{target_user_id}"),
            false,
        )
        .await?;
        Ok(MergeStepSummary {
            participant_id: self.participant_id().to_owned(),
            migrated_rows: moved_acc + moved_usr,
            deduplicated_rows: dedup_acc + dedup_usr,
            details: json!({
                "account_scope_migrated": moved_acc,
                "user_scope_migrated": moved_usr,
            }),
        })
    }
}

/// 分支 C 占位账号合并预检：仅当占位账号名下存在插件数据或 KV 时返回需确认的插件合并计划。
pub(crate) async fn shadow_merge_plan_on(
    tx: &DatabaseTransaction,
    shadow_user_id: i64,
    target_user_id: i64,
    operation_id: &str,
) -> Result<Value> {
    if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
        tx.query_all_raw(Statement::from_string(
            tx.get_database_backend(),
            "SELECT plugin_id FROM nuono_plugins ORDER BY plugin_id FOR UPDATE",
        ))
        .await?;
    }
    let context = AccountMergeContext {
        operation_id: operation_id.to_owned(),
        source_user_id: shadow_user_id,
        target_user_id,
    };
    let mut plugins = serde_json::Map::new();
    for plugin in crate::portable::registered_plugins(tx).await? {
        let mut affected = false;
        for reference in &plugin.manifest.account_references {
            if reference_count(tx, &reference.table, &reference.column, shadow_user_id).await? > 0 {
                if reference.merge_policy == AccountMergePolicy::Reject {
                    return Err(rejected(format!(
                        "插件 {} 的 {} 暂不支持账号合并",
                        plugin.plugin_id, reference.table
                    )));
                }
                affected = true;
            }
        }
        let kv = tx
            .query_one_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "SELECT COUNT(*) AS n FROM nuono_plugin_kv WHERE plugin_id=$1 AND scope_key IN ($2,$3) AND (expires_at_ms IS NULL OR expires_at_ms>$4)",
                [
                    plugin.plugin_id.clone().into(),
                    format!("account:{shadow_user_id}").into(),
                    format!("user:{shadow_user_id}").into(),
                    crate::clock::db_now().timestamp_millis().into(),
                ],
            ))
            .await?
            .ok_or_else(|| rejected("无法读取插件账号状态"))?
            .try_get::<i64>("", "n")?;
        if !affected && kv == 0 {
            continue;
        }
        if affected {
            let participant = account_merge_participant(&plugin.plugin_id)?
                .filter(|_| plugin.installed)
                .ok_or_else(|| {
                    rejected(format!(
                        "插件 {} 存有占位账号数据，须安装支持合并的插件版本",
                        plugin.plugin_id
                    ))
                })?;
            if plugin.manifest.merge_participant_version != Some(participant.version()) {
                return Err(rejected(format!(
                    "插件 {} 合并实现与登记版本不一致",
                    plugin.plugin_id
                )));
            }
            let port = ParticipantTransaction {
                tx,
                tables: crate::portable::manifest_tables(&plugin.manifest)?,
                plugin_id: plugin.plugin_id.clone(),
                source: context.source_user_id,
                target: context.target_user_id,
            };
            let plan = participant.preflight(&context, &port).await?;
            nuono_domain::scalar::parse_json(&plan.to_string())?;
            plugins.insert(
                plugin.plugin_id,
                json!({
                    "participant_version": participant.version().to_string(),
                    "plan": plan,
                }),
            );
        }
    }
    Ok(Value::Object(plugins))
}

pub(crate) fn shadow_merge_plan_digest(plan: &Value) -> Result<String> {
    Ok(digest(&serde_json::to_vec(plan)?))
}

/// 分支 C 事务内合并入口：在外部已开启的绑定写事务中将 `shadow` 占位账号原子并入已登录正式账号，
/// 保留目标账号现有 Web 登录会话。调用方须在提交后立即清除两者的身份 LRU 缓存。
pub(crate) async fn merge_shadow_into_user_on(
    tx: &DatabaseTransaction,
    shadow_user_id: i64,
    target_user_id: i64,
    operation_id: &str,
    precomputed_plugin_plan: Option<&Value>,
) -> Result<AccountMergeExecution> {
    execute_unified_merge_on(
        tx,
        shadow_user_id,
        target_user_id,
        operation_id,
        &[],
        precomputed_plugin_plan,
    )
    .await
}

async fn execute_unified_merge_on(
    tx: &DatabaseTransaction,
    raw_source_id: i64,
    raw_target_id: i64,
    operation_id: &str,
    extra_participants: &[std::sync::Arc<dyn UserMergeParticipant>],
    precomputed_plugin_plan: Option<&Value>,
) -> Result<AccountMergeExecution> {
    let source_id =
        crate::identity_resolver::resolve_canonical_user_id_on(tx, raw_source_id).await?;
    let target_id =
        crate::identity_resolver::resolve_canonical_user_id_on(tx, raw_target_id).await?;
    if source_id == target_id {
        return Err(rejected("不能合并同一个账号"));
    }
    // 始终按账号 ID 升序加排他锁，消除 A->B 与 B->A 并发合并死锁。
    let (source, target) = lock_pair(tx, source_id, target_id).await?;
    if source.status != "active" || target.status != "active" {
        return Err(rejected("源账号或目标账号已失效或已合并"));
    }
    if (source.role == "owner" || target.role == "owner")
        && source.account_kind == users::ACCOUNT_KIND_REGISTERED
    {
        return Err(rejected("owner 账号须先单独完成角色转移，再进行账号合并"));
    }
    let now = crate::clock::db_now().timestamp_millis();
    let job_id = if uuid::Uuid::parse_str(operation_id).is_ok() {
        operation_id.to_owned()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let existing_job = jobs::Entity::find_by_id(&job_id).one(tx).await?;
    if existing_job.is_none() {
        jobs::ActiveModel {
            id: Set(job_id.clone()),
            source_user_id: Set(source.id),
            target_user_id: Set(target.id),
            source_proof_id: Set(None),
            target_proof_id: Set(None),
            status: Set("running".into()),
            plan_json: Set("{}".into()),
            failure_code: Set(None),
            completed_at_ms: Set(None),
            revision: Set(1),
            created_at_ms: Set(now),
            updated_at_ms: Set(now),
        }
        .insert(tx)
        .await?;
    }
    let context = AccountMergeContext {
        operation_id: job_id.clone(),
        source_user_id: source.id,
        target_user_id: target.id,
    };
    let plugin_plan = match precomputed_plugin_plan {
        Some(plan) => plan.clone(),
        None => shadow_merge_plan_on(tx, source.id, target.id, &job_id).await?,
    };
    let mut steps = Vec::new();
    // 1. 按固定优先级执行核心子系统合并参与者。
    let core_participants: Vec<Box<dyn UserMergeParticipant>> = vec![
        Box::new(CorePlatformIdentitiesParticipant),
        Box::new(CoreConversationsParticipant),
        Box::new(CoreEntitlementsParticipant),
        Box::new(CoreAssistantNotificationsParticipant {
            operation_id: job_id.clone(),
        }),
    ];
    for participant in core_participants {
        steps.push(participant.merge_in_tx(tx, source.id, target.id).await?);
    }
    // 2. 执行已声明存储清单的插件 AccountMergeParticipant（先于插件 KV 清理，避免插件仍需读取 account:{source} KV）。
    for plugin in crate::portable::registered_plugins(tx).await? {
        let Some(item) = plugin_plan.get(&plugin.plugin_id) else {
            continue;
        };
        let participant = account_merge_participant(&plugin.plugin_id)?
            .ok_or_else(|| rejected("插件合并参与者已卸载"))?;
        let port = ParticipantTransaction {
            tx,
            tables: crate::portable::manifest_tables(&plugin.manifest)?,
            plugin_id: plugin.plugin_id.clone(),
            source: source.id,
            target: target.id,
        };
        let retained = retained_plugin_references(tx, &plugin.manifest, source.id).await?;
        participant.apply(&context, &item["plan"], &port).await?;
        if retained_plugin_references(tx, &plugin.manifest, source.id).await? != retained {
            return Err(rejected(format!(
                "插件 {} 修改了声明保留的历史账号归属",
                plugin.plugin_id
            )));
        }
        for reference in &plugin.manifest.account_references {
            if reference.merge_policy == AccountMergePolicy::FollowAccount
                && reference_count(tx, &reference.table, &reference.column, source.id).await? > 0
            {
                return Err(rejected(format!(
                    "插件 {} 未完成账号数据转移",
                    plugin.plugin_id
                )));
            }
        }
        steps.push(MergeStepSummary {
            participant_id: format!("plugin:{}", plugin.plugin_id),
            migrated_rows: 1,
            deduplicated_rows: 0,
            details: item["plan"].clone(),
        });
    }
    // 3. 迁移核心剩余的插件 KV（兼容 account:{source} 与 user:{source}）。
    steps.push(
        CorePluginKvParticipant {
            strict_account_conflicts: false,
        }
        .merge_in_tx(tx, source.id, target.id)
        .await?,
    );
    // 4. 执行通过 UserMergeParticipant 全局注册或本地挂载的外部参与者（按 priority 升序）。
    let mut external = registered_user_merge_participants()?;
    external.extend(extra_participants.iter().cloned());
    external.sort_by(|a, b| {
        a.priority()
            .cmp(&b.priority())
            .then_with(|| a.participant_id().cmp(b.participant_id()))
    });
    for participant in external {
        steps.push(participant.merge_in_tx(tx, source.id, target.id).await?);
    }
    for plugin in crate::portable::registered_plugins(tx).await? {
        crate::plugin_global_settings::purge_unused_plugin_secrets_on(tx, &plugin.plugin_id)
            .await?;
    }
    // 5. 吊销源账号会话；若源账号为正式账号（非占位账号），同时吊销目标账号会话强制重登。
    account_state::revoke_sessions_on(tx, source.id).await?;
    account_state::cancel_proofs_on(tx, source.id).await?;
    let revoke_target = source.account_kind == users::ACCOUNT_KIND_REGISTERED;
    if revoke_target {
        account_state::revoke_sessions_on(tx, target.id).await?;
        account_state::cancel_proofs_on(tx, target.id).await?;
    }
    let finished = crate::clock::db_now().timestamp_millis();
    // 6. 将源账号置为 merged 墓碑态并释放所有唯一凭据键。
    tx.execute_raw(Statement::from_sql_and_values(
        tx.get_database_backend(),
        "UPDATE nuono_users SET username=NULL,username_key=NULL,email=NULL,email_key=NULL,email_verified_at_ms=NULL,password_hash=NULL,totp_secret=NULL,totp_enabled=FALSE,totp_recovery_json='[]',totp_last_counter=NULL,display_name='',birthday='',gender='',bio='',use_for_ai=FALSE,role='user',status='merged',merged_into_user_id=$2,auth_epoch=auth_epoch+1,revision=revision+1,updated_at_ms=$3 WHERE id=$1",
        [source.id.into(), target.id.into(), finished.into()],
    ))
    .await?;
    let mut target_update = users::orm::Entity::update_many()
        .col_expr(
            users::orm::Column::Revision,
            Expr::col(users::orm::Column::Revision).add(1),
        )
        .col_expr(users::orm::Column::UpdatedAtMs, Expr::value(finished))
        .filter(users::orm::Column::Id.eq(target.id));
    if revoke_target {
        target_update = target_update.col_expr(
            users::orm::Column::AuthEpoch,
            Expr::col(users::orm::Column::AuthEpoch).add(1),
        );
    }
    target_update.exec(tx).await?;
    let summary_json = json!({
        "source_account_kind": source.account_kind,
        "steps": &steps,
    })
    .to_string();
    jobs::Entity::update_many()
        .col_expr(jobs::Column::Status, Expr::value("completed"))
        .col_expr(jobs::Column::PlanJson, Expr::value(summary_json))
        .col_expr(jobs::Column::CompletedAtMs, Expr::value(finished))
        .col_expr(jobs::Column::UpdatedAtMs, Expr::value(finished))
        .col_expr(
            jobs::Column::Revision,
            Expr::col(jobs::Column::Revision).add(1),
        )
        .filter(jobs::Column::Id.eq(&job_id))
        .exec(tx)
        .await?;
    append_audit_on(
        tx,
        AuditEvent {
            actor_user_id: Some(target.id),
            actor_plugin_id: None,
            action: "account.merge",
            result: "success",
            subject_user_id: Some(source.id),
            group_id: None,
            operation_id: Some(&job_id),
            details: json!({
                "target_user_id": target.id.to_string(),
                "source_account_kind": source.account_kind,
                "steps": steps.len(),
            }),
        },
    )
    .await?;
    Ok(AccountMergeExecution {
        operation_id: job_id,
        source_user_id: source.id,
        target_user_id: target.id,
        steps,
    })
}
pub(super) async fn lock_pair(
    tx: &DatabaseTransaction,
    source: i64,
    target: i64,
) -> Result<(users::orm::Model, users::orm::Model)> {
    async fn one(tx: &DatabaseTransaction, id: i64) -> Result<users::orm::Model> {
        let mut query = users::orm::Entity::find_by_id(id);
        if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        query.one(tx).await?.ok_or_else(|| rejected("账号不存在"))
    }
    let low = one(tx, std::cmp::min(source, target)).await?;
    let high = one(tx, std::cmp::max(source, target)).await?;
    Ok(if source < target {
        (low, high)
    } else {
        (high, low)
    })
}

pub(super) async fn reference_count(
    tx: &DatabaseTransaction,
    table: &str,
    column: &str,
    user: i64,
) -> Result<i64> {
    let row = tx
        .query_one_raw(Statement::from_sql_and_values(
            tx.get_database_backend(),
            format!("SELECT COUNT(*) AS n FROM \"{table}\" WHERE \"{column}\"=$1"),
            [user.into()],
        ))
        .await?
        .ok_or_else(|| rejected("无法读取合并计数"))?;
    Ok(row.try_get("", "n")?)
}
pub(super) async fn retained_plugin_references(
    tx: &DatabaseTransaction,
    manifest: &nuono_app::plugin_manifest::PortableManifest,
    source: i64,
) -> Result<BTreeMap<String, Value>> {
    let mut result = BTreeMap::new();
    if !manifest
        .account_references
        .iter()
        .any(|reference| reference.merge_policy == AccountMergePolicy::RetainHistory)
    {
        return Ok(result);
    }
    let schema = crate::portable::Schema::new(vec![crate::portable::Migration {
        name: "account-merge-history".into(),
        postgres_sql: manifest.postgres_schema.clone(),
        sqlite_sql: manifest.sqlite_schema.clone(),
    }])?;
    for reference in manifest
        .account_references
        .iter()
        .filter(|reference| reference.merge_policy == AccountMergePolicy::RetainHistory)
    {
        let mut selected = schema.clone();
        let table = selected
            .tables
            .get_mut(&reference.table)
            .ok_or_else(|| rejected("历史账号引用表未登记"))?;
        table.columns.retain(|column| {
            table.primary_key.contains(&column.name) || column.name == reference.column
        });
        result.insert(
            format!("{}.{}", reference.table, reference.column),
            snapshot_declared(
                tx,
                &selected,
                &reference.table,
                &format!("\"{}\"=$1", reference.column),
                vec![source.into()],
            )
            .await?,
        );
    }
    Ok(result)
}
