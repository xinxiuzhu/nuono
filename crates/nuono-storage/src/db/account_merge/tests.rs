//! 账号合并预检、事务一致性、SQL 护栏与占位合并单元测试。

use super::guard::allowed_statement;
use super::*;
use crate::entity::{account_assistant, plugin_overrides};
use crate::{db::NewUser, test_support::test_db};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
const PASSWORD: &str = "Merge-password-123!";
async fn account(db: &Database, name: &str) -> users::Model {
    db.create_user(NewUser {
        username: name.into(),
        email: Some(format!("{name}@example.com")),
        password: PASSWORD.into(),
        role: "user".into(),
        status: "active".into(),
        email_verified: true,
    })
    .await
    .unwrap()
}
async fn session(db: &Database, user: &users::Model, token: &str) {
    let key = format!("auth_session_{}", hex::encode(token_hash(token)));
    assert!(
        db.create_session_for_verified_user(
            user,
            &key,
            chrono::Utc::now() + chrono::Duration::hours(1)
        )
        .await
        .unwrap()
    );
}
fn credentials(name: &str) -> MergeCredentials<'_> {
    MergeCredentials {
        source_username: name,
        source_password: PASSWORD,
        source_second_factor: None,
        target_password: PASSWORD,
        target_second_factor: None,
    }
}
async fn plugin(db: &Database, id: &str, participant: Option<Arc<dyn AccountMergeParticipant>>) {
    let mut manifest = nuono_app::plugin_manifest::PortableManifest::empty(id);
    manifest.merge_participant_version = participant.as_ref().map(|p| p.version());
    db.register_plugin_storage(
        id,
        "1.0.0",
        &nuono_app::plugin_manifest::PluginStorageDeclaration {
            manifest,
            versions: Vec::new(),
        },
    )
    .await
    .unwrap();
    if let Some(participant) = participant {
        register_account_merge_participant(id, participant).unwrap();
    }
}
async fn patch(db: &Database, plugin: &str, user: i64, value: Value) {
    plugin_overrides::ActiveModel {
        id: Default::default(),
        plugin_id: Set(plugin.into()),
        user_id: Set(Some(user)),
        group_id: Set(None),
        enabled: Set(None),
        config_patch_json: Set(value.to_string()),
        service_patch_json: Set("{}".into()),
        revision: Set(1),
        created_at_ms: Set(1),
        updated_at_ms: Set(1),
    }
    .insert(db.orm())
    .await
    .unwrap();
}
#[tokio::test]
async fn merge_moves_private_data_preserves_forgetting_and_releases_only_source_login() {
    let db = test_db(3).await;
    let source = account(&db, "merge-source").await;
    let target = account(&db, "merge-target").await;
    session(&db, &source, "source-token").await;
    session(&db, &target, "target-token").await;
    plugin(&db, "merge_config", None).await;
    patch(
        &db,
        "merge_config",
        source.id,
        json!({"only_source":1,"same":{"source":true}}),
    )
    .await;
    patch(
        &db,
        "merge_config",
        target.id,
        json!({"same":{"target":true}}),
    )
    .await;
    let card = db.ensure_default_companion_card(source.id).await.unwrap();
    let old_scope = nuono_app::agent::companion_scope_key(source.id, &card.id);
    tx_exec(
        &db,
        "INSERT INTO nuono_account_assistant(user_id,context_epochs_json) VALUES($1,$2) ON CONFLICT(user_id) DO UPDATE SET context_epochs_json=excluded.context_epochs_json",
        vec![source.id.into(), json!({ old_scope: 7 }).to_string().into()],
    )
    .await;
    let preview = db
        .prepare_account_merge(target.id, "target-token", credentials(&source.username))
        .await
        .unwrap();
    assert_eq!(
        preview.plan["configuration_conflicts"][0]["fields"][0],
        "configuration.same"
    );
    let receipt = db
        .confirm_account_merge(
            target.id,
            "target-token",
            &preview.id,
            1,
            &preview.plan_digest,
        )
        .await
        .unwrap();
    assert_eq!(receipt.status, "completed");
    assert!(
        db.authenticate_session("source-token")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.authenticate_session("target-token")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.find_user_by_username(&source.username)
            .await
            .unwrap()
            .is_none()
    );
    let tombstone = users::orm::Entity::find_by_id(source.id)
        .one(db.orm())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tombstone.status, "merged");
    assert_eq!(tombstone.merged_into_user_id, Some(target.id));
    assert!(tombstone.password_hash.is_none());
    let transferred = db.companion_card(target.id, &card.id).await.unwrap();
    assert_eq!(transferred.id, card.id);
    let new_scope = nuono_app::agent::companion_scope_key(target.id, &card.id);
    let assistant = account_assistant::Entity::find_by_id(target.id)
        .one(db.orm())
        .await
        .unwrap()
        .unwrap();
    let epochs: BTreeMap<String, i64> =
        serde_json::from_str(&assistant.context_epochs_json).unwrap();
    assert_eq!(epochs.get(&new_scope), Some(&7));
    let value = plugin_overrides::Entity::find()
        .filter(plugin_overrides::Column::UserId.eq(target.id))
        .one(db.orm())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&value.config_patch_json).unwrap(),
        json!({"only_source":1,"same":{"target":true}})
    );
    let new = account(&db, "merge-source").await;
    assert!(new.id > target.id && new.id != source.id);
    // 合并完成状态是一份持久化幂等回执，重复调用直接返回已完成回执，不会重放合并事务。
    assert_eq!(
        db.confirm_account_merge(
            target.id,
            "expired-token",
            &preview.id,
            1,
            &preview.plan_digest
        )
        .await
        .unwrap()
        .id,
        receipt.id
    );
    db.shutdown().await.unwrap();
}
async fn tx_exec(db: &Database, sql: &str, values: Vec<sea_orm::Value>) {
    db.orm()
        .execute_raw(Statement::from_sql_and_values(db.backend(), sql, values))
        .await
        .unwrap();
}
#[tokio::test]
async fn changed_preview_or_revoked_proof_cannot_merge() {
    let db = test_db(3).await;
    let source = account(&db, "preview-source").await;
    let target = account(&db, "preview-target").await;
    session(&db, &target, "preview-token").await;
    let preview = db
        .prepare_account_merge(target.id, "preview-token", credentials(&source.username))
        .await
        .unwrap();
    db.ensure_default_companion_card(source.id).await.unwrap();
    assert!(
        db.confirm_account_merge(
            target.id,
            "preview-token",
            &preview.id,
            1,
            &preview.plan_digest
        )
        .await
        .is_err()
    );
    assert_eq!(
        db.account_merge_status(target.id, &preview.id)
            .await
            .unwrap()
            .status,
        "failed"
    );
    assert!(
        db.verify_user_password(&source.username, PASSWORD)
            .await
            .unwrap()
            .is_some()
    );
    let preview = db
        .prepare_account_merge(target.id, "preview-token", credentials(&source.username))
        .await
        .unwrap();
    db.revoke_session_token("preview-token").await.unwrap();
    assert!(
        db.confirm_account_merge(
            target.id,
            "preview-token",
            &preview.id,
            1,
            &preview.plan_digest
        )
        .await
        .is_err()
    );
    assert!(
        db.verify_user_password(&source.username, PASSWORD)
            .await
            .unwrap()
            .is_some()
    );
    db.shutdown().await.unwrap();
}
struct Failure;
#[async_trait::async_trait]
impl AccountMergeParticipant for Failure {
    fn version(&self) -> i64 {
        1
    }
    async fn preflight(
        &self,
        context: &AccountMergeContext,
        data: &dyn AccountMergeRead,
    ) -> Result<Value> {
        Ok(json!({"state":data.account_state(context.source_user_id).await?}))
    }
    async fn apply(
        &self,
        context: &AccountMergeContext,
        _: &Value,
        tx: &dyn AccountMergeTransaction,
    ) -> Result<()> {
        tx.put_account_state(
            context.target_user_id,
            MergeStateRecord {
                collection: "data".into(),
                key: "moved".into(),
                value_version: 1,
                value: json!(true),
            },
        )
        .await?;
        Err(rejected("injected plugin failure"))
    }
}
#[tokio::test]
async fn unsupported_or_failing_plugin_blocks_the_entire_merge() {
    let db = test_db(3).await;
    let source = account(&db, "plugin-source").await;
    let target = account(&db, "plugin-target").await;
    session(&db, &target, "plugin-token").await;
    plugin(&db, "merge_failure", Some(Arc::new(Failure))).await;
    tx_exec(&db,"INSERT INTO nuono_plugin_kv(plugin_id,collection,scope_key,record_key,value_json,value_version,created_at_ms,updated_at_ms,generation) VALUES('merge_failure','data',$1,'original','true',1,1,1,'00000000-0000-0000-0000-000000000001')",vec![format!("account:{}",source.id).into()]).await;
    let card = db.ensure_default_companion_card(source.id).await.unwrap();
    let preview = db
        .prepare_account_merge(target.id, "plugin-token", credentials(&source.username))
        .await
        .unwrap();
    assert!(
        db.confirm_account_merge(
            target.id,
            "plugin-token",
            &preview.id,
            1,
            &preview.plan_digest
        )
        .await
        .is_err()
    );
    assert!(db.companion_card(source.id, &card.id).await.is_ok());
    assert!(db.companion_card(target.id, &card.id).await.is_err());
    assert!(
        crate::entity::plugin_kv::Entity::find_by_id((
            "merge_failure".into(),
            "data".into(),
            format!("account:{}", target.id),
            "moved".into()
        ))
        .one(db.orm())
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        db.authenticate_session("plugin-token")
            .await
            .unwrap()
            .is_some()
    );
    unregister_account_merge_participant("merge_failure");
    assert!(
        db.prepare_account_merge(target.id, "plugin-token", credentials(&source.username))
            .await
            .is_err()
    );
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn both_accounts_require_fresh_second_factor_proof() {
    let db = test_db(3).await;
    let source = account(&db, "mfa-source").await;
    let target = account(&db, "mfa-target").await;
    session(&db, &target, "mfa-token").await;
    db.set_totp_secret(source.id, Some("JBSWY3DPEHPK3PXP"))
        .await
        .unwrap();
    db.set_totp_state(
        source.id,
        true,
        Some(&[nuono_app::auth::recovery_code_hash("source-recovery")]),
    )
    .await
    .unwrap();
    assert!(
        db.prepare_account_merge(target.id, "mfa-token", credentials(&source.username))
            .await
            .is_err()
    );
    let mut input = credentials(&source.username);
    input.source_second_factor = Some("source-recovery");
    assert!(
        db.prepare_account_merge(target.id, "mfa-token", input)
            .await
            .is_ok()
    );
    let mut input = credentials(&source.username);
    input.source_second_factor = Some("source-recovery");
    assert!(
        db.prepare_account_merge(target.id, "mfa-token", input)
            .await
            .is_err()
    );
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn merge_preserves_independent_grant_sources_expiry_revocation_and_issuer_history() {
    let db = test_db(3).await;
    let source = account(&db, "grant-source").await;
    let target = account(&db, "grant-target").await;
    db.set_user_role(source.id, nuono_app::auth::Role::Admin)
        .await
        .unwrap();
    session(&db, &target, "grant-merge-token").await;
    let now = crate::clock::db_now().timestamp_millis();
    let group = crate::entity::groups::ActiveModel {
        id: Default::default(),
        platform: Set("qq".into()),
        namespace: Set("fixture".into()),
        conversation_kind: Set("group".into()),
        native_parent_id: Set(String::new()),
        native_group_id: Set("merge-grant-group".into()),
        display_name: Set("Preserved group".into()),
        member_count: Set(None),
        max_member_count: Set(None),
        enabled: Set(true),
        revision: Set(1),
        created_at_ms: Set(now),
        updated_at_ms: Set(now),
    }
    .insert(db.orm())
    .await
    .unwrap();
    let first = db
        .grant_group_configuration(
            source.id,
            &nuono_app::group_authorization::GroupGrantRequest {
                user_id: source.id,
                group_id: group.id,
                plugin_id: None,
                source_key: "first-purchase".into(),
                valid_from_ms: now - 1_000,
                expires_at_ms: Some(now + 86_400_000),
            },
        )
        .await
        .unwrap();
    let second = db
        .grant_group_configuration(
            source.id,
            &nuono_app::group_authorization::GroupGrantRequest {
                user_id: source.id,
                group_id: group.id,
                plugin_id: None,
                source_key: "refunded-purchase".into(),
                valid_from_ms: now - 1_000,
                expires_at_ms: Some(now + 172_800_000),
            },
        )
        .await
        .unwrap();
    db.revoke_group_configuration(source.id, group.id, second.id)
        .await
        .unwrap();
    let before = db.group_configuration_grants(group.id).await.unwrap();
    let preview = db
        .prepare_account_merge(
            target.id,
            "grant-merge-token",
            credentials(&source.username),
        )
        .await
        .unwrap();
    db.confirm_account_merge(
        target.id,
        "grant-merge-token",
        &preview.id,
        1,
        &preview.plan_digest,
    )
    .await
    .unwrap();
    let after = db.group_configuration_grants(group.id).await.unwrap();
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(new.user_id, target.id);
        assert_eq!(new.issuer_user_id, Some(source.id));
        assert_eq!(new.id, old.id);
        assert_eq!(new.source_key, old.source_key);
        assert_eq!(new.valid_from_ms, old.valid_from_ms);
        assert_eq!(new.expires_at_ms, old.expires_at_ms);
        assert_eq!(new.revoked_at_ms, old.revoked_at_ms);
    }
    assert!(
        after
            .iter()
            .any(|grant| grant.id == first.id && grant.revoked_at_ms.is_none())
    );
    assert!(
        db.has_group_configuration_grant(target.id, group.id, None)
            .await
            .unwrap()
    );
    assert_eq!(
        db.find_user_by_id(target.id).await.unwrap().unwrap().role,
        "user"
    );
    assert_eq!(
        crate::entity::groups::Entity::find_by_id(group.id)
            .one(db.orm())
            .await
            .unwrap()
            .unwrap(),
        group
    );
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn unfinished_private_agent_runs_block_merge_and_history_cannot_resume_as_old_account() {
    let db = test_db(3).await;
    let source = account(&db, "run-source").await;
    let target = account(&db, "run-target").await;
    session(&db, &target, "run-merge-token").await;
    let scope = nuono_app::agent::assistant_chat_key(source.id);
    let mut run = nuono_app::agent::store::AgentRunRecord {
        id: "merge-private-run".into(),
        parent_id: None,
        session_id: scope.clone(),
        status: "waiting_approval".into(),
        state_json: "{}".into(),
        approval_id: None,
        revision: 0,
    };
    db.create_agent_run(run.clone()).await.unwrap();
    assert!(
        db.prepare_account_merge(target.id, "run-merge-token", credentials(&source.username))
            .await
            .is_err()
    );
    run.status = "cancelled".into();
    assert!(db.update_agent_run(run.clone(), 0).await.unwrap());
    let preview = db
        .prepare_account_merge(target.id, "run-merge-token", credentials(&source.username))
        .await
        .unwrap();
    db.confirm_account_merge(
        target.id,
        "run-merge-token",
        &preview.id,
        1,
        &preview.plan_digest,
    )
    .await
    .unwrap();
    let retained = db.get_agent_run(&run.id).await.unwrap().unwrap();
    assert_eq!(
        retained.session_id,
        nuono_app::agent::assistant_chat_key(target.id)
    );
    assert_eq!(retained.status, "cancelled");
    run.id = "new-old-account-run".into();
    run.status = "running".into();
    assert!(db.create_agent_run(run.clone()).await.is_err());
    let mut resumed = retained;
    resumed.status = "running".into();
    assert!(db.update_agent_run(resumed, 1).await.is_err());
    run.id = "new-retained-account-run".into();
    run.session_id = nuono_app::agent::assistant_chat_key(target.id);
    db.create_agent_run(run).await.unwrap();
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn merged_private_history_is_readable_and_forgetting_clears_source_checkpoints() {
    use nuono_app::companion_data::{CompanionDeletion, DeletionKind};
    let db = test_db(3).await;
    let source = account(&db, "privacy-source").await;
    let target = account(&db, "privacy-target").await;
    session(&db, &target, "privacy-merge-token").await;
    let card = db.ensure_default_companion_card(source.id).await.unwrap();
    let source_scope = nuono_app::agent::companion_scope_key(source.id, &card.id);
    let history = nuono_app::agent::companion_history_key(&source_scope, 0);
    let memory_record = nuono_app::agent::store::AgentMemoryRecord {
        scope_type: "user".into(),
        scope_key: source_scope.clone(),
        memory_key: "private-memory".into(),
        content: "private memory marker".into(),
        tier: nuono_app::agent::store::MemoryTier::Hot,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    };
    let memory = db.create_agent_memory(memory_record.clone()).await.unwrap();
    db.save_ai_conversation(&history, "user", "private conversation marker")
        .await
        .unwrap();
    db.create_agent_run(nuono_app::agent::store::AgentRunRecord {
        id: "private-history-before-merge".into(),
        parent_id: None,
        session_id: history.clone(),
        status: "completed".into(),
        state_json: json!({"private":"checkpoint marker","original_actor":source.id.to_string()})
            .to_string(),
        approval_id: None,
        revision: 0,
    })
    .await
    .unwrap();
    db.save_agent_tool_receipt(nuono_app::agent::store::AgentToolReceiptRecord {
        context_json: Some(json!({"private":"context marker"}).to_string()),
        session_id: history,
        bot_id: 0,
        platform: nuono_app::agent::ACCOUNT_CHAT_PLATFORM.into(),
        message_type: "private".into(),
        user_id: source.id,
        group_id: None,
        channel_id: None,
        message_id: None,
        tool_name: "fixture".into(),
        risk_level: "low".into(),
        status: "succeeded".into(),
        input_json: Some("{}".into()),
        output_json: Some("{\"private\":\"tool marker\"}".into()),
        error: None,
        elapsed_ms: 1,
    })
    .await
    .unwrap();
    let plan = db
        .prepare_account_merge(
            target.id,
            "privacy-merge-token",
            credentials(&source.username),
        )
        .await
        .unwrap();
    db.confirm_account_merge(
        target.id,
        "privacy-merge-token",
        &plan.id,
        1,
        &plan.plan_digest,
    )
    .await
    .unwrap();
    assert_eq!(
        db.companion_conversations(target.id, &card.id, 20)
            .await
            .unwrap()
            .len(),
        1
    );
    let target_scope = nuono_app::agent::companion_scope_key(target.id, &card.id);
    assert_eq!(
        db.get_agent_memory(memory.id)
            .await
            .unwrap()
            .unwrap()
            .scope_key,
        target_scope
    );
    assert!(db.create_agent_memory(memory_record).await.is_err());
    assert!(
        db.update_agent_memory_in_scopes(
            memory.id,
            &[("user".into(), source_scope.clone())],
            nuono_app::agent::store::AgentMemoryUpdateRecord {
                content: Some("stale write".into()),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(
        db.delete_agent_memory_in_scopes(memory.id, &[("user".into(), source_scope)])
            .await
            .is_err()
    );
    let through = chrono::Utc::now() + chrono::Duration::seconds(1);
    db.apply_companion_deletion(&CompanionDeletion {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: target.id,
        scope_keys: vec![target_scope.clone()],
        through,
        kind: DeletionKind::Forget { memory_ids: vec![] },
    })
    .await
    .unwrap();
    assert!(
        db.get_agent_run("private-history-before-merge")
            .await
            .unwrap()
            .is_none()
    );
    let receipts = db.list_agent_tool_receipts(10).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].user_id, source.id);
    assert!(
        receipts[0].context_json.is_none()
            && receipts[0].input_json.is_none()
            && receipts[0].output_json.is_none()
    );
    db.apply_companion_deletion(&CompanionDeletion {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: target.id,
        scope_keys: vec![target_scope],
        through,
        kind: DeletionKind::All,
    })
    .await
    .unwrap();
    assert!(
        db.companion_conversations(target.id, &card.id, 20)
            .await
            .unwrap()
            .is_empty()
    );
    db.shutdown().await.unwrap();
}
#[test]
fn transaction_port_rejects_cross_table_and_side_effecting_sql() {
    let tables = BTreeSet::from(["example_rows".into()]);
    for sql in [
        "SELECT * FROM nuono_users",
        "SELECT pg_read_file($1) FROM example_rows",
        "SELECT * FROM example_rows, nuono_users",
        "SELECT * FROM example_rows WHERE id IN (SELECT id FROM nuono_users)",
        "SELECT * FROM example_rows; DELETE FROM nuono_users",
        "SELECT * FROM example_rows JOIN nuono_users ON true",
    ] {
        assert!(
            allowed_statement(
                &Statement::from_string(sea_orm::DbBackend::Postgres, sql),
                &tables,
                false
            )
            .is_err(),
            "{sql}"
        );
    }
    assert!(
        allowed_statement(
            &Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT id,user_id FROM example_rows WHERE user_id=$1"
            ),
            &tables,
            false
        )
        .is_ok()
    );
    assert!(
        allowed_statement(
            &Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "UPDATE example_rows SET user_id=$1 WHERE user_id=$2"
            ),
            &tables,
            true
        )
        .is_ok()
    );
}

#[tokio::test]
async fn merge_migrates_and_deduplicates_plugin_subscriptions_end_to_end() {
    use crate::plugin_subscriptions::{
        SubscriptionFilter, SubscriptionStateChange, SubscriptionTargetKind, UpsertUserSubscription,
    };

    let db = test_db(3).await;
    let source = account(&db, "sub-merge-src").await;
    let target = account(&db, "sub-merge-dst").await;
    session(&db, &source, "sub-src-token").await;
    session(&db, &target, "sub-dst-token").await;
    plugin(&db, "sub_plugin", None).await;

    let dst_dup = db
        .upsert_user_subscription(&UpsertUserSubscription {
            plugin_id: "sub_plugin".into(),
            topic: "signin".into(),
            subject_key: "uid-1".into(),
            subject_label: "UID 1".into(),
            owner_user_id: target.id,
            group_id: None,
            target_kind: SubscriptionTargetKind::Private,
            platform: "onebot".into(),
            namespace: String::new(),
            native_parent_id: String::new(),
            native_target_id: "10086".into(),
            preferred_instance_id: None,
            preferred_bot_id: None,
            data_json: "{}".into(),
        })
        .await
        .unwrap();
    db.set_plugin_subscription_state(
        dst_dup.id,
        SubscriptionStateChange::Pause {
            reason: Some("手动暂停".into()),
        },
    )
    .await
    .unwrap();
    db.upsert_user_subscription(&UpsertUserSubscription {
        plugin_id: "sub_plugin".into(),
        topic: "signin".into(),
        subject_key: "uid-1".into(),
        subject_label: "UID 1".into(),
        owner_user_id: source.id,
        group_id: None,
        target_kind: SubscriptionTargetKind::Private,
        platform: "onebot".into(),
        namespace: String::new(),
        native_parent_id: String::new(),
        native_target_id: "10086".into(),
        preferred_instance_id: None,
        preferred_bot_id: None,
        data_json: "{}".into(),
    })
    .await
    .unwrap();
    db.upsert_user_subscription(&UpsertUserSubscription {
        plugin_id: "sub_plugin".into(),
        topic: "stamina".into(),
        subject_key: "uid-2".into(),
        subject_label: "UID 2".into(),
        owner_user_id: source.id,
        group_id: None,
        target_kind: SubscriptionTargetKind::Private,
        platform: "onebot".into(),
        namespace: String::new(),
        native_parent_id: String::new(),
        native_target_id: "10087".into(),
        preferred_instance_id: None,
        preferred_bot_id: None,
        data_json: "{}".into(),
    })
    .await
    .unwrap();

    let preview = db
        .prepare_account_merge(target.id, "sub-dst-token", credentials(&source.username))
        .await
        .unwrap();
    let receipt = db
        .confirm_account_merge(
            target.id,
            "sub-dst-token",
            &preview.id,
            1,
            &preview.plan_digest,
        )
        .await
        .unwrap();
    assert_eq!(receipt.status, "completed");

    let src_left = db
        .list_plugin_subscriptions(&SubscriptionFilter {
            owner_user_id: Some(source.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(src_left.is_empty());

    let dst_rows = db
        .list_plugin_subscriptions(&SubscriptionFilter {
            owner_user_id: Some(target.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(dst_rows.len(), 2);
    let kept_dup = dst_rows.iter().find(|row| row.id == dst_dup.id).unwrap();
    assert!(kept_dup.enabled);
    assert_eq!(kept_dup.pause_reason, None);

    db.shutdown().await.unwrap();
}
