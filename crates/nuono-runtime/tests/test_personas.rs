//! 验证人设（Persona）在 PostgreSQL 与 SQLite 后端下的持久化行为。
use nuono_app::persona::{PersonaAssetKind, PersonaBinding, PersonaBindingKey, PersonaInput};
use nuono_runtime::test_support;

const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const SECOND: &str = "22222222-2222-4222-8222-222222222222";
fn input(name: &str) -> PersonaInput {
    PersonaInput {
        name: name.into(),
        system_prompt: format!("{name}的性格"),
        ..Default::default()
    }
}
fn binding(persona: &str) -> PersonaBinding {
    PersonaBinding {
        platform: "onebot".into(),
        bot_id: "1".into(),
        group_id: "2".into(),
        namespace: None,
        persona_id: persona.into(),
    }
}

#[tokio::test]
async fn persona_crud_cas_and_asset_updates_preserve_other_values() {
    let db = test_support::test_db(3).await;
    let first = db.create_ai_persona(FIRST, input("小菲比")).await.unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(db.list_ai_personas().await.unwrap().len(), 1);
    let avatar = format!("{SECOND}.png");
    let updated = db
        .set_persona_asset(
            FIRST,
            PersonaAssetKind::Avatar,
            Some(avatar.clone()),
            first.revision,
        )
        .await
        .unwrap();
    assert_eq!(updated.avatar_filename.as_deref(), Some(avatar.as_str()));
    assert!(
        db.update_ai_persona(FIRST, first.revision, input("陈旧编辑"))
            .await
            .is_err()
    );
    let named = db
        .update_ai_persona(FIRST, updated.revision, input("更新角色"))
        .await
        .unwrap();
    assert_eq!(named.avatar_filename, updated.avatar_filename);
    assert!(
        db.set_persona_asset(
            FIRST,
            PersonaAssetKind::Portrait,
            Some("../outside.png".into()),
            named.revision
        )
        .await
        .is_err()
    );
    assert_eq!(db.get_ai_persona(FIRST).await.unwrap().unwrap(), named);
    assert!(db.delete_ai_persona(FIRST, first.revision).await.is_err());
    db.delete_ai_persona(FIRST, named.revision).await.unwrap();
    assert!(db.get_ai_persona(FIRST).await.unwrap().is_none());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_binding_exact_tuple_disabled_fallback_and_delete_protection() {
    let db = test_support::test_db(3).await;
    db.create_ai_persona(FIRST, input("角色 A")).await.unwrap();
    db.create_ai_persona(SECOND, input("角色 B")).await.unwrap();
    let a = binding(FIRST);
    db.upsert_ai_persona_binding(a.clone()).await.unwrap();
    let mut b = binding(SECOND);
    b.platform = "telegram".into();
    db.upsert_ai_persona_binding(b.clone()).await.unwrap();
    assert_eq!(
        db.resolve_ai_persona(&a.key()).await.unwrap().unwrap().id,
        FIRST
    );
    assert_eq!(
        db.resolve_ai_persona(&b.key()).await.unwrap().unwrap().id,
        SECOND
    );
    assert!(
        db.resolve_ai_persona(&PersonaBindingKey {
            bot_id: "other".into(),
            ..a.key()
        })
        .await
        .unwrap()
        .is_none()
    );
    assert!(db.delete_ai_persona(FIRST, 1).await.is_err());
    let mut disabled = input("角色 A");
    disabled.enabled = false;
    let record = db.update_ai_persona(FIRST, 1, disabled).await.unwrap();
    assert!(db.resolve_ai_persona(&a.key()).await.unwrap().is_none());
    assert_eq!(db.list_ai_persona_bindings().await.unwrap().len(), 2);
    db.remove_ai_persona_binding(&a.key()).await.unwrap();
    db.delete_ai_persona(FIRST, record.revision).await.unwrap();
    assert_eq!(
        db.resolve_ai_persona(&b.key()).await.unwrap().unwrap().id,
        SECOND
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_namespaced_bindings_and_upsert_are_independent() {
    let db = test_support::test_db(3).await;
    db.create_ai_persona(FIRST, input("A")).await.unwrap();
    db.create_ai_persona(SECOND, input("B")).await.unwrap();
    let mut first = binding(FIRST);
    first.platform = "qq_official".into();
    first.bot_id = "app".into();
    first.group_id = "group-openid".into();
    first.namespace = Some("app-a".into());
    let mut second = first.clone();
    second.namespace = Some("app-b".into());
    second.persona_id = SECOND.into();
    db.upsert_ai_persona_binding(first.clone()).await.unwrap();
    db.upsert_ai_persona_binding(second.clone()).await.unwrap();
    first.persona_id = SECOND.into();
    db.upsert_ai_persona_binding(first.clone()).await.unwrap();
    assert_eq!(db.list_ai_persona_bindings().await.unwrap().len(), 2);
    db.remove_ai_persona_binding(&first.key()).await.unwrap();
    assert!(db.resolve_ai_persona(&first.key()).await.unwrap().is_none());
    assert_eq!(
        db.resolve_ai_persona(&second.key())
            .await
            .unwrap()
            .unwrap()
            .id,
        SECOND
    );
    let mut invalid = second;
    invalid.namespace = None;
    assert!(db.upsert_ai_persona_binding(invalid).await.is_err());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_persona_binding_and_deletion_never_leave_a_dangling_binding() {
    let db = test_support::test_db(3).await;
    db.create_ai_persona(FIRST, input("A")).await.unwrap();
    let (deleted, bound) = tokio::join!(
        db.delete_ai_persona(FIRST, 1),
        db.upsert_ai_persona_binding(binding(FIRST))
    );
    assert!(deleted.is_ok() || bound.is_ok());
    let exists = db.get_ai_persona(FIRST).await.unwrap().is_some();
    let bindings = db.list_ai_persona_bindings().await.unwrap();
    if bindings.iter().any(|b| b.persona_id == FIRST) {
        assert!(exists);
        assert!(deleted.is_err());
    }
    if !exists {
        assert!(bindings.is_empty());
        assert!(bound.is_err());
    }
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_unbinding_never_removes_a_reassigned_persona() {
    let db = test_support::test_db(3).await;
    db.create_ai_persona(FIRST, input("A")).await.unwrap();
    db.create_ai_persona(SECOND, input("B")).await.unwrap();
    let first = binding(FIRST);
    let key = first.key();
    db.upsert_ai_persona_binding(first).await.unwrap();
    db.upsert_ai_persona_binding(binding(SECOND)).await.unwrap();
    assert!(db.remove_ai_persona_binding_if(&key, FIRST).await.is_err());
    assert_eq!(
        db.resolve_ai_persona(&key).await.unwrap().unwrap().id,
        SECOND
    );
    db.remove_ai_persona_binding_if(&key, SECOND).await.unwrap();
    assert!(db.resolve_ai_persona(&key).await.unwrap().is_none());
    db.remove_ai_persona_binding_if(&key, SECOND).await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_controls_persist_across_create_update_and_resolve() {
    use nuono_app::persona::{
        PersonaCapabilityTier, PersonaExpressionStyle, PersonaOutputMode, PersonaQuoteReply,
    };

    let db = test_support::test_db(3).await;
    let mut create = input("小菲比");
    create.trigger_keywords = vec![
        " 小菲比 ".into(),
        "Phoebe".into(),
        "phoebe".into(),
        "".into(),
    ];
    create.capability_tier = PersonaCapabilityTier::ChatOnly;
    create.output_mode = PersonaOutputMode::Segmented;
    create.quote_reply = PersonaQuoteReply::Never;
    create.expression_style = PersonaExpressionStyle::Lively;
    create.max_output_tokens = Some(1024);
    create.run_max_tokens = Some(32_000);
    create.quota_day_tokens = Some(50_000);
    create.quota_month_tokens = Some(500_000);
    create.quota_exceeded_reply = Some("  小菲比累啦，休息一会儿再聊～  ".into());
    create.error_reply = Some("  唔，小菲比脑子突然卡壳了一下～  ".into());

    let created = db.create_ai_persona(FIRST, create).await.unwrap();
    assert_eq!(created.trigger_keywords, vec!["小菲比", "Phoebe"]);
    assert_eq!(created.capability_tier, PersonaCapabilityTier::ChatOnly);
    assert_eq!(created.output_mode, PersonaOutputMode::Segmented);
    assert_eq!(created.quote_reply, PersonaQuoteReply::Never);
    assert_eq!(created.expression_style, PersonaExpressionStyle::Lively);
    assert_eq!(created.max_output_tokens, Some(1024));
    assert_eq!(created.run_max_tokens, Some(32_000));
    assert_eq!(created.quota_day_tokens, Some(50_000));
    assert_eq!(created.quota_month_tokens, Some(500_000));
    assert_eq!(
        created.quota_exceeded_reply.as_deref(),
        Some("小菲比累啦，休息一会儿再聊～")
    );
    assert_eq!(
        created.error_reply.as_deref(),
        Some("唔，小菲比脑子突然卡壳了一下～")
    );

    let b = binding(FIRST);
    let key = b.key();
    db.upsert_ai_persona_binding(b).await.unwrap();
    let resolved = db.resolve_ai_persona(&key).await.unwrap().unwrap();
    assert_eq!(resolved.trigger_keywords, vec!["小菲比", "Phoebe"]);
    assert_eq!(resolved.capability_tier, PersonaCapabilityTier::ChatOnly);
    assert_eq!(resolved.output_mode, PersonaOutputMode::Segmented);
    assert_eq!(resolved.quote_reply, PersonaQuoteReply::Never);
    assert_eq!(resolved.expression_style, PersonaExpressionStyle::Lively);

    let mut update = input("小菲比");
    update.trigger_keywords = vec!["菲比".into()];
    update.capability_tier = PersonaCapabilityTier::LowRisk;
    update.output_mode = PersonaOutputMode::Complete;
    update.quote_reply = PersonaQuoteReply::Always;
    update.expression_style = PersonaExpressionStyle::Precise;
    update.max_output_tokens = None;
    update.run_max_tokens = Some(64_000);
    update.quota_day_tokens = None;
    update.quota_month_tokens = Some(200_000);
    update.quota_exceeded_reply = Some("   ".into());
    update.error_reply = Some("   ".into());
    let updated = db.update_ai_persona(FIRST, 1, update).await.unwrap();
    assert_eq!(updated.trigger_keywords, vec!["菲比"]);
    assert_eq!(updated.capability_tier, PersonaCapabilityTier::LowRisk);
    assert_eq!(updated.output_mode, PersonaOutputMode::Complete);
    assert_eq!(updated.quote_reply, PersonaQuoteReply::Always);
    assert_eq!(updated.expression_style, PersonaExpressionStyle::Precise);
    assert_eq!(updated.max_output_tokens, None);
    assert_eq!(updated.run_max_tokens, Some(64_000));
    assert_eq!(updated.quota_day_tokens, None);
    assert_eq!(updated.quota_month_tokens, Some(200_000));
    assert_eq!(updated.quota_exceeded_reply, None);
    assert_eq!(updated.error_reply, None);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_scope_demotes_conflicts_and_default_assistant_seeds_once() {
    use nuono_app::persona::{DEFAULT_ASSISTANT_PERSONA_ID, PersonaScope};

    let db = test_support::test_db(3).await;
    // 首次初始化自动创建一张全局兜底的「默认助手」角色卡，且重复调用幂等。
    assert!(db.seed_default_ai_persona_once().await.unwrap());
    assert!(!db.seed_default_ai_persona_once().await.unwrap());
    let default_card = db
        .get_ai_persona(DEFAULT_ASSISTANT_PERSONA_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_card.scope, PersonaScope::Global);
    assert_eq!(
        db.resolve_default_ai_persona(true)
            .await
            .unwrap()
            .unwrap()
            .id,
        DEFAULT_ASSISTANT_PERSONA_ID
    );
    assert_eq!(
        db.resolve_default_ai_persona(false)
            .await
            .unwrap()
            .unwrap()
            .id,
        DEFAULT_ASSISTANT_PERSONA_ID
    );

    // 新建「全局群聊」角色时，原「全局启用」的默认助手自动平滑收窄为「全局私聊」，互不冲突。
    let mut group_default = input("群聊兜底");
    group_default.scope = PersonaScope::AllGroups;
    db.create_ai_persona(FIRST, group_default).await.unwrap();
    assert_eq!(
        db.resolve_default_ai_persona(true)
            .await
            .unwrap()
            .unwrap()
            .id,
        FIRST
    );
    assert_eq!(
        db.resolve_default_ai_persona(false)
            .await
            .unwrap()
            .unwrap()
            .id,
        DEFAULT_ASSISTANT_PERSONA_ID
    );
    let narrowed = db
        .get_ai_persona(DEFAULT_ASSISTANT_PERSONA_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(narrowed.scope, PersonaScope::AllPrivate);
    assert_eq!(narrowed.revision, 2);

    // 管理员主动删除默认助手后，再次触发初始化也不会死灰复燃。
    db.delete_ai_persona(DEFAULT_ASSISTANT_PERSONA_ID, narrowed.revision)
        .await
        .unwrap();
    assert!(!db.seed_default_ai_persona_once().await.unwrap());
    assert!(
        db.get_ai_persona(DEFAULT_ASSISTANT_PERSONA_ID)
            .await
            .unwrap()
            .is_none()
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_stickers_support_cas_add_remove_and_resolve() {
    use nuono_app::persona::PersonaSticker;

    let db = test_support::test_db(3).await;
    db.create_ai_persona(FIRST, input("小菲比")).await.unwrap();
    // 支持先上传未打标表情包，再手动或 AI 修正标签与语境说明。
    let sticker = PersonaSticker {
        id: SECOND.into(),
        label: String::new(),
        description: String::new(),
        filename: format!("{SECOND}.gif"),
    };
    let added = db.add_persona_sticker(FIRST, sticker, 1).await.unwrap();
    assert_eq!(added.revision, 2);
    assert_eq!(added.stickers.len(), 1);
    assert!(!added.stickers[0].is_tagged());

    let updated = db
        .update_persona_sticker(FIRST, SECOND, " 开心 ", " 竖大拇指点赞 ", 2)
        .await
        .unwrap();
    assert_eq!(updated.revision, 3);
    assert_eq!(updated.stickers[0].label, "开心");
    assert_eq!(updated.stickers[0].description, "竖大拇指点赞");

    // 过期版本必须被 CAS 拒绝。
    assert!(db.remove_persona_sticker(FIRST, SECOND, 2).await.is_err());

    let removed = db.remove_persona_sticker(FIRST, SECOND, 3).await.unwrap();
    assert_eq!(removed.revision, 4);
    assert!(removed.stickers.is_empty());
    db.shutdown().await.unwrap();
}
