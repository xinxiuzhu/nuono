use super::*;
use crate::db::NewUser;
use nuono_domain::{IdentityScheme, Platform};
use sea_orm::{PaginatorTrait, Statement};
use sha2::{Digest, Sha256};

async fn account(db: &Database, username: &str) -> i64 {
    db.create_user(NewUser {
        username: username.into(),
        email: None,
        password: "binding-test-password".into(),
        role: "user".into(),
        status: "active".into(),
        email_verified: false,
    })
    .await
    .unwrap()
    .id
}

async fn issue(
    db: &Database,
    user_id: i64,
    bot: impl Into<Option<BotIdentity>>,
    session: &str,
    expected_sender: Option<IdentityRef>,
) -> Result<PlatformBindingIssued> {
    let user = db.find_user_by_id(user_id).await?.unwrap();
    let key = format!(
        "auth_session_{}",
        hex::encode(Sha256::digest(session.as_bytes()))
    );
    db.create_session_for_verified_user(
        &user,
        &key,
        (crate::clock::db_now() + chrono::Duration::hours(1)).into(),
    )
    .await?;
    db.begin_platform_binding(user_id, bot.into(), session, expected_sender)
        .await
}

fn bot() -> BotIdentity {
    BotIdentity::new(
        "bot-main",
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::Bot,
            IdentityScheme::Native,
            "123456",
            None::<String>,
        )
        .unwrap(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn candidate_requires_original_session_confirmation_and_unbind_keeps_account() {
    let db = crate::test_support::test_db(2).await;
    let user = account(&db, "binding_user").await;
    let issued = issue(&db, user, bot(), "original-session", None)
        .await
        .unwrap();
    let sender = qq_identity("234567").unwrap();
    let code = issued.command.strip_prefix("nuono 绑定 ").unwrap();
    assert!(
        db.observe_platform_binding(code, &bot(), &sender)
            .await
            .unwrap()
    );
    // 分支 B：观测到未入库的新平台身份时，不提前创建废弃占位账号。
    assert_eq!(users::orm::Entity::find().count(db.orm()).await.unwrap(), 1);
    assert_eq!(
        db.account_for_platform_identity(&sender).await.unwrap(),
        None
    );
    assert!(
        db.platform_binding(user, &issued.request.id, "different-session")
            .await
            .is_err()
    );
    let candidate = db
        .platform_binding(user, &issued.request.id, "original-session")
        .await
        .unwrap()
        .candidate
        .unwrap();
    db.confirm_platform_binding(
        user,
        &issued.request.id,
        "original-session",
        candidate.revision.parse().unwrap(),
    )
    .await
    .unwrap();
    // 分支 B 提交后仍只有 1 条正式用户记录，未产生多余占位账号。
    assert_eq!(users::orm::Entity::find().count(db.orm()).await.unwrap(), 1);
    assert_eq!(
        db.account_for_platform_identity(&sender).await.unwrap(),
        Some(user)
    );
    assert!(
        db.confirm_platform_binding(
            user,
            &issued.request.id,
            "original-session",
            candidate.revision.parse().unwrap()
        )
        .await
        .is_err()
    );
    let bound = db.platform_identities(user).await.unwrap().remove(0);
    db.unbind_platform_identity(
        user,
        bound.id.parse().unwrap(),
        bound.revision.parse().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        db.account_for_platform_identity(&sender).await.unwrap(),
        None
    );
    assert_eq!(
        db.find_user_by_id(user).await.unwrap().unwrap().status,
        "active"
    );
    // 未限定机器人时，任意在线机器人（例如另一台 OneBot 实例）收到口令均可认领。
    let open_issued = issue(&db, user, None, "open-session", None).await.unwrap();
    let other_bot = BotIdentity::new(
        "bot-secondary",
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::Bot,
            IdentityScheme::Native,
            "999888",
            None::<String>,
        )
        .unwrap(),
        None,
    )
    .unwrap();
    let open_code = open_issued.command.strip_prefix("nuono 绑定 ").unwrap();
    assert!(
        db.observe_platform_binding(open_code, &other_bot, &sender)
            .await
            .unwrap()
    );
    let open_view = db
        .platform_binding(user, &open_issued.request.id, "open-session")
        .await
        .unwrap();
    assert_eq!(open_view.state, "candidate");
    assert_eq!(
        open_view
            .candidate
            .as_ref()
            .map(|c| c.native_user_id.as_str()),
        Some("234567")
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_sender_wins_but_wrong_bot_does_not_claim_and_other_account_cannot_steal() {
    let db = crate::test_support::test_db(2).await;
    let alice = account(&db, "binding_alice").await;
    let bob = account(&db, "binding_bob").await;
    let issued = issue(&db, alice, bot(), "a-session", None).await.unwrap();
    let sender = qq_identity("234567").unwrap();
    let other = qq_identity("345678").unwrap();
    let mut wrong_bot = bot();
    wrong_bot.instance_id = nuono_domain::NativeId::new("other-bot").unwrap();
    let code = issued.command.strip_prefix("nuono 绑定 ").unwrap();
    assert!(
        !db.observe_platform_binding(code, &wrong_bot, &sender)
            .await
            .unwrap()
    );
    assert!(
        db.observe_platform_binding(code, &bot(), &sender)
            .await
            .unwrap()
    );
    assert!(
        !db.observe_platform_binding(code, &bot(), &other)
            .await
            .unwrap()
    );
    let candidate = db
        .platform_binding(alice, &issued.request.id, "a-session")
        .await
        .unwrap()
        .candidate
        .unwrap();
    db.confirm_platform_binding(
        alice,
        &issued.request.id,
        "a-session",
        candidate.revision.parse().unwrap(),
    )
    .await
    .unwrap();
    // 分支 D：该 QQ 已绑定正式账号 alice，bob 尝试绑定必须被拒绝。
    let steal = issue(&db, bob, bot(), "b-session", None).await.unwrap();
    assert!(
        db.observe_platform_binding(
            steal.command.strip_prefix("nuono 绑定 ").unwrap(),
            &bot(),
            &sender
        )
        .await
        .unwrap()
    );
    assert!(matches!(
        db.platform_binding(bob, &steal.request.id, "b-session")
            .await,
        Err(NuonoError::Conflict(_))
    ));
    let revision = identity_query(&sender)
        .unwrap()
        .one(db.orm())
        .await
        .unwrap()
        .unwrap()
        .revision;
    assert!(
        db.confirm_platform_binding(bob, &steal.request.id, "b-session", revision)
            .await
            .is_err()
    );
    assert_eq!(
        db.account_for_platform_identity(&sender).await.unwrap(),
        Some(alice)
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn shadow_user_blocked_from_web_auth_and_branch_a_promotes_in_place() {
    let db = crate::test_support::test_db(3).await;
    let qq = qq_identity("555666").unwrap();
    // 1. 群内交互懒创建占位账号并产生对话与个人权益。
    let shadow = db
        .resolve_or_provision_identity(&qq, Some("群友小A"))
        .await
        .unwrap();
    let shadow_model = db.find_user_by_id(shadow.user_id).await.unwrap().unwrap();
    assert_eq!(shadow_model.account_kind, users::ACCOUNT_KIND_SHADOW);
    // Web 登录、重置密码、创建会话、TOTP/MFA 操作必须全部拒绝占位用户。
    assert!(
        db.verify_user_password("", "anything-123456")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !db.create_session_for_verified_user(
            &shadow_model,
            &format!("auth_session_{}", hex::encode([7_u8; 32])),
            chrono::Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .unwrap()
    );
    assert!(
        db.issue_password_reset_token(shadow.user_id, "nobody@example.com", 10)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.issue_user_token(shadow.user_id, crate::db::TOKEN_RESET_PASSWORD, 10, None)
            .await
            .is_err()
    );
    assert!(!db.consume_totp_step(shadow.user_id, 1).await.unwrap());
    assert!(
        !db.consume_recovery_code(shadow.user_id, "hash")
            .await
            .unwrap()
    );

    // 为占位账号写入对话与权益数据，验证原地转正后 user_id 保持不变且数据无缝可见。
    let now = crate::clock::db_now().timestamp_millis();
    db.orm()
        .execute_raw(Statement::from_sql_and_values(
            db.backend(),
            "INSERT INTO nuono_conversations (id,platform,scope_type,owner_user_id,native_chat_id,native_thread_id,title,created_at_ms,updated_at_ms) \
             VALUES ('conv-branch-a','onebot','private',$1,'555666','','私聊测试',$2,$2)",
            [shadow.user_id.into(), now.into()],
        ))
        .await
        .unwrap();
    db.upsert_entitlement(&nuono_app::entitlement::EntitlementUpsert {
        subject_type: nuono_app::entitlement::SUBJECT_USER.into(),
        subject_id: shadow.user_id,
        feature_key: "personal.ai_chat".into(),
        source: "trial".into(),
        source_ref: Some("trial-a".into()),
        starts_at_ms: now - 1000,
        expires_at_ms: Some(now + 86_400_000),
        limits_json: "{}".into(),
    })
    .await
    .unwrap();

    // 2. 分支 A：网站未登录发起平台验证注册并原地转正。
    let issued = db.begin_platform_registration(None, None).await.unwrap();
    let code = issued.command.strip_prefix("nuono 绑定 ").unwrap();
    assert!(
        db.observe_platform_binding(code, &bot(), &qq)
            .await
            .unwrap()
    );
    let status = db
        .platform_registration_status(&issued.request.id)
        .await
        .unwrap();
    assert_eq!(status.state, "candidate");
    let promoted = db
        .complete_platform_registration(
            &issued.request.id,
            "promoted_user",
            Some("promoted@example.com"),
            "Promoted-Password-123!",
        )
        .await
        .unwrap();
    // 关键验收：user_id 完全保持原占位账号 ID 不变！
    assert_eq!(promoted.id, shadow.user_id);
    assert_eq!(promoted.account_kind, users::ACCOUNT_KIND_REGISTERED);
    assert_eq!(promoted.username, "promoted_user");
    assert!(
        db.verify_user_password("promoted_user", "Promoted-Password-123!")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        db.account_for_platform_identity(&qq).await.unwrap(),
        Some(shadow.user_id)
    );
    // 原有对话与权益无缝归属同一 user_id。
    assert!(
        db.has_active_entitlement_at(
            nuono_app::entitlement::SUBJECT_USER,
            promoted.id,
            "personal.ai_chat",
            now,
        )
        .await
        .unwrap()
    );
    let conv_owner: i64 = db
        .orm()
        .query_one_raw(Statement::from_string(
            db.backend(),
            "SELECT owner_user_id FROM nuono_conversations WHERE id='conv-branch-a'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "owner_user_id")
        .unwrap();
    assert_eq!(conv_owner, promoted.id);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn branch_c_merges_shadow_into_registered_account_and_evicts_lru_cache() {
    let db = crate::test_support::test_db(3).await;
    // 1. 先有 QQ 在群内交互产生占位账号与数据（对话、权益、user:{id} KV）。
    let qq = qq_identity("777888").unwrap();
    let shadow = db
        .resolve_or_provision_identity(&qq, Some("群友小C"))
        .await
        .unwrap();
    let now = crate::clock::db_now().timestamp_millis();
    db.orm()
        .execute_raw(Statement::from_sql_and_values(
            db.backend(),
            "INSERT INTO nuono_conversations (id,platform,scope_type,owner_user_id,native_chat_id,native_thread_id,title,created_at_ms,updated_at_ms) \
             VALUES ('conv-branch-c','onebot','private',$1,'777888','','占位私聊',$2,$2)",
            [shadow.user_id.into(), now.into()],
        ))
        .await
        .unwrap();
    db.upsert_entitlement(&nuono_app::entitlement::EntitlementUpsert {
        subject_type: nuono_app::entitlement::SUBJECT_USER.into(),
        subject_id: shadow.user_id,
        feature_key: "personal.ai_chat".into(),
        source: "trial".into(),
        source_ref: Some("trial-c".into()),
        starts_at_ms: now - 1000,
        expires_at_ms: Some(now + 3_600_000),
        limits_json: "{}".into(),
    })
    .await
    .unwrap();
    // 同时给插件写入 user:{shadow} KV 检验迁移。
    db.orm()
        .execute_raw(Statement::from_sql_and_values(
            db.backend(),
            "INSERT INTO nuono_plugins (plugin_id,created_at_ms,updated_at_ms) VALUES ('kv_probe',$1,$1)",
            [now.into()],
        ))
        .await
        .unwrap();
    db.orm()
        .execute_raw(Statement::from_sql_and_values(
            db.backend(),
            "INSERT INTO nuono_plugin_kv (plugin_id,collection,scope_key,record_key,generation,value_json,value_version,revision,created_at_ms,updated_at_ms) \
             VALUES ('kv_probe','prefs',$1,'theme','00000000-0000-0000-0000-000000000001','\"dark\"',1,1,$2,$2)",
            [format!("user:{}", shadow.user_id).into(), now.into()],
        ))
        .await
        .unwrap();

    // 2. 用户在网站独立注册并登录，再绑定已有占位数据的 QQ（触发分支 C 自动合并）。
    let target = account(&db, "web_registered_c").await;
    let issued = issue(&db, target, bot(), "branch-c-session", None)
        .await
        .unwrap();
    let code = issued.command.strip_prefix("nuono 绑定 ").unwrap();
    assert!(
        db.observe_platform_binding(code, &bot(), &qq)
            .await
            .unwrap()
    );
    let preview = db
        .platform_binding(target, &issued.request.id, "branch-c-session")
        .await
        .unwrap();
    let rev: i64 = preview.candidate.unwrap().revision.parse().unwrap();
    db.confirm_platform_binding(target, &issued.request.id, "branch-c-session", rev)
        .await
        .unwrap();

    // 3. 验证：源占位账号变为 merged 指向 target；目标 Web 会话保持有效；缓存失效后解析直接返回 target！
    let shadow_after = db.find_user_by_id(shadow.user_id).await.unwrap().unwrap();
    assert_eq!(shadow_after.status, "merged");
    assert!(
        db.authenticate_session("branch-c-session")
            .await
            .unwrap()
            .is_some(),
        "分支 C 合并占位账号不得踢下线已登录正式账号的当前会话"
    );
    let resolved_after = db.resolve_or_provision_identity(&qq, None).await.unwrap();
    assert_eq!(
        resolved_after.user_id, target,
        "提交后必须立即清除 LRU 缓存，再次解析必须指向目标正式账号"
    );
    assert_eq!(
        db.resolve_canonical_user_id(shadow.user_id).await.unwrap(),
        target
    );
    // 对话、权益与 user:{id} KV 均已完整迁移至目标账号。
    let conv_owner: i64 = db
        .orm()
        .query_one_raw(Statement::from_string(
            db.backend(),
            "SELECT owner_user_id FROM nuono_conversations WHERE id='conv-branch-c'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "owner_user_id")
        .unwrap();
    assert_eq!(conv_owner, target);
    assert!(
        db.has_active_entitlement_at(
            nuono_app::entitlement::SUBJECT_USER,
            target,
            "personal.ai_chat",
            now,
        )
        .await
        .unwrap()
    );
    let migrated_kv = db
        .orm()
        .query_one_raw(Statement::from_sql_and_values(
            db.backend(),
            "SELECT value_json FROM nuono_plugin_kv WHERE plugin_id='kv_probe' AND collection='prefs' AND scope_key=$1 AND record_key='theme'",
            [format!("user:{target}").into()],
        ))
        .await
        .unwrap();
    assert!(migrated_kv.is_some());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_opposite_merges_are_deadlock_free_and_single_winner() {
    let db = crate::test_support::test_db(4).await;
    let a = account(&db, "merge_race_a").await;
    let b = account(&db, "merge_race_b").await;
    let svc_a = db.account_merge_service();
    let svc_b = db.account_merge_service();
    let (res_ab, res_ba) = tokio::join!(svc_a.merge(a, b), svc_b.merge(b, a));
    let winners = [res_ab.is_ok(), res_ba.is_ok()]
        .into_iter()
        .filter(|ok| *ok)
        .count();
    assert_eq!(winners, 1, "并发 A<->B 合并应无死锁且仅有一方成功");
    let ua = db.find_user_by_id(a).await.unwrap().unwrap();
    let ub = db.find_user_by_id(b).await.unwrap().unwrap();
    assert!(
        (ua.status == "merged" && ub.status == "active")
            || (ub.status == "merged" && ua.status == "active")
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn password_change_invalidates_pending_proof_and_username_lookup_is_normalized() {
    let db = crate::test_support::test_db(2).await;
    let user = account(&db, "Mixed_Name").await;
    assert_eq!(
        db.find_user_by_username("mixed_name")
            .await
            .unwrap()
            .unwrap()
            .id,
        user
    );
    let issued = issue(&db, user, bot(), "session", None).await.unwrap();
    db.set_user_password(user, "replacement-password")
        .await
        .unwrap();
    assert!(
        db.platform_binding(user, &issued.request.id, "session")
            .await
            .is_err()
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn logged_out_session_cannot_confirm_an_existing_candidate() {
    let db = crate::test_support::test_db(2).await;
    let user = account(&db, "logged_out_binding").await;
    let issued = issue(&db, user, bot(), "logout-session", None)
        .await
        .unwrap();
    let sender = qq_identity("234567").unwrap();
    db.observe_platform_binding(
        issued.command.strip_prefix("nuono 绑定 ").unwrap(),
        &bot(),
        &sender,
    )
    .await
    .unwrap();
    let candidate = db
        .platform_binding(user, &issued.request.id, "logout-session")
        .await
        .unwrap()
        .candidate
        .unwrap();
    db.revoke_session_token("logout-session").await.unwrap();
    assert!(
        db.confirm_platform_binding(
            user,
            &issued.request.id,
            "logout-session",
            candidate.revision.parse().unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(
        db.account_for_platform_identity(&sender).await.unwrap(),
        None
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn cleanup_removes_old_proofs_but_keeps_live_candidates_and_audit() {
    let db = crate::test_support::test_db(2).await;
    let user = account(&db, "cleanup_binding").await;
    let consumed = issue(&db, user, bot(), "consumed-session", None)
        .await
        .unwrap();
    let sender = qq_identity("234567").unwrap();
    db.observe_platform_binding(
        consumed.command.strip_prefix("nuono 绑定 ").unwrap(),
        &bot(),
        &sender,
    )
    .await
    .unwrap();
    let candidate = db
        .platform_binding(user, &consumed.request.id, "consumed-session")
        .await
        .unwrap()
        .candidate
        .unwrap();
    db.confirm_platform_binding(
        user,
        &consumed.request.id,
        "consumed-session",
        candidate.revision.parse().unwrap(),
    )
    .await
    .unwrap();
    let expired = issue(&db, user, bot(), "expired-session", None)
        .await
        .unwrap();
    let old = crate::clock::db_now().timestamp_millis() - 2 * CHALLENGE_RETENTION_MS;
    challenges::Entity::update_many()
        .col_expr(challenges::Column::CreatedAtMs, Expr::value(old))
        .col_expr(
            challenges::Column::ExpiresAtMs,
            Expr::value(old + BINDING_TTL_MS),
        )
        .filter(
            challenges::Column::Id.is_in([consumed.request.id.clone(), expired.request.id.clone()]),
        )
        .exec(db.orm())
        .await
        .unwrap();
    let live = issue(&db, user, bot(), "live-session", None).await.unwrap();
    db.observe_platform_binding(
        live.command.strip_prefix("nuono 绑定 ").unwrap(),
        &bot(),
        &qq_identity("345678").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(db.delete_stale_account_challenges().await.unwrap(), 2);
    assert_eq!(
        db.platform_binding(user, &live.request.id, "live-session")
            .await
            .unwrap()
            .state,
        "candidate"
    );
    let audit = db
        .orm()
        .query_one_raw(Statement::from_string(
            db.backend(),
            "SELECT COUNT(*) AS count FROM nuono_audit_events WHERE action='identity.bound'",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.try_get::<i64>("", "count").unwrap(), 1);
    db.shutdown().await.unwrap();
}

#[test]
fn native_identity_scope_preserves_scheme_namespace_and_leading_zeroes() {
    let a = IdentityRef::new(
        Platform::Other("custom".into()),
        IdentityKind::User,
        IdentityScheme::Native,
        "00123",
        Some("tenant-a"),
    )
    .unwrap();
    let b = IdentityRef::new(
        Platform::Other("custom".into()),
        IdentityKind::User,
        IdentityScheme::Native,
        "00123",
        Some("tenant-b"),
    )
    .unwrap();
    assert_ne!(identity_parts(&a).unwrap(), identity_parts(&b).unwrap());
    assert_eq!(identity_parts(&a).unwrap().3, "00123");
}
