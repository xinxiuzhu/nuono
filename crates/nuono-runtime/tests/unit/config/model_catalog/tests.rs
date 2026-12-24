use super::*;
use crate::{config::NuonoConfig, db::Database, test_support};
use nuono_app::{
    model_catalog::{
        CreateAiModel, CreateAiProvider, ModelCapability, ProviderChange, UpdateAiModel,
        UpdateAiProvider,
    },
    settings::{RuntimeConfigSnapshot, RuntimeSettingsStore, RuntimeSettingsValidator},
};
use sea_orm::{ConnectionTrait, DbBackend};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn patch(settings: Value) -> RuntimeConfigPatch {
    RuntimeConfigPatch {
        settings,
        secrets: vec![],
    }
}

async fn default_provider(db: &Database) -> i64 {
    db.create_ai_provider(CreateAiProvider {
        name: "fixture-provider",
        vendor: "deepseek",
        protocol: "openai_compatible",
        base_url: "https://example.invalid/v1",
        api_key: Some("fixture-secret"),
        extra_headers: None,
    })
    .await
    .unwrap()
    .id
}

fn input<'a>(provider_id: i64, name: &'a str, capability: ModelCapability) -> CreateAiModel<'a> {
    CreateAiModel {
        provider_id,
        name,
        model_id: name,
        capability,
        ..Default::default()
    }
}

async fn manager(db: &Database) -> ConfigManager {
    let manager = ConfigManager::for_test(
        NuonoConfig::default(),
        "/tmp/unused-model-config.toml".into(),
    );
    manager.attach_database(db.clone()).await.unwrap();
    manager
}

async fn settings(db: &Database) -> Value {
    db.get_global_config("runtime.settings.v1")
        .await
        .unwrap()
        .unwrap()
}

static REJECTION_SEQ: AtomicU64 = AtomicU64::new(1);

async fn reject(db: &Database, table: &str, event: &str, condition: &str) -> u64 {
    let id = REJECTION_SEQ.fetch_add(1, Ordering::Relaxed);
    let sql = if db.backend() == DbBackend::Postgres {
        format!(
            "CREATE FUNCTION fail_model_atomic_{id}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF {condition} THEN RAISE EXCEPTION 'injected write failure'; END IF; RETURN NEW; END; $$; CREATE TRIGGER reject_model_atomic_{id} BEFORE {event} ON {table} FOR EACH ROW EXECUTE FUNCTION fail_model_atomic_{id}()"
        )
    } else {
        format!(
            "CREATE TRIGGER reject_model_atomic_{id} BEFORE {event} ON {table} WHEN {condition} BEGIN SELECT RAISE(ABORT, 'injected write failure'); END"
        )
    };
    db.orm().execute_unprepared(&sql).await.unwrap();
    id
}

async fn remove_rejection(db: &Database, table: &str, id: u64) {
    let sql = if db.backend() == DbBackend::Postgres {
        format!(
            "DROP TRIGGER reject_model_atomic_{id} ON {table}; DROP FUNCTION fail_model_atomic_{id}()"
        )
    } else {
        format!("DROP TRIGGER reject_model_atomic_{id}")
    };
    db.orm().execute_unprepared(&sql).await.unwrap();
}

#[tokio::test]
async fn updating_provider_api_key_propagates_to_chat_and_embedding_models_immediately() {
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let chat = db
        .create_ai_model(input(pid, "chat-a", ModelCapability::Chat))
        .await
        .unwrap();
    let embed = db
        .create_ai_model(input(pid, "embed-a", ModelCapability::Embedding))
        .await
        .unwrap();

    db.update_ai_provider(
        pid,
        UpdateAiProvider {
            api_key: Some("rotated-provider-key"),
            base_url: Some("https://rotated.invalid/v1"),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let chat_after = db.get_ai_model(chat.id).await.unwrap().unwrap();
    let embed_after = db.get_ai_model(embed.id).await.unwrap().unwrap();
    assert_eq!(chat_after.api_key.as_deref(), Some("rotated-provider-key"));
    assert_eq!(embed_after.api_key.as_deref(), Some("rotated-provider-key"));
    assert_eq!(chat_after.base_url, "https://rotated.invalid/v1");
    assert_eq!(embed_after.base_url, "https://rotated.invalid/v1");
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn create_disabled_is_a_single_write_and_settings_failure_leaves_no_model() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let manager = manager(&db).await;
    let row = manager
        .change_ai_model(
            ModelChange::Create {
                input: input(pid, "disabled", ModelCapability::Chat),
                enabled: false,
            },
            Default::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!row.enabled);
    let before = manager.snapshot().await;
    reject(
        &db,
        "nuono_global_configs",
        "UPDATE",
        "NEW.key = 'runtime.settings.v1'",
    )
    .await;
    assert!(
        manager
            .change_ai_model(
                ModelChange::Create {
                    input: input(pid, "reject", ModelCapability::Chat),
                    enabled: false
                },
                Default::default()
            )
            .await
            .is_err()
    );
    assert_eq!(db.list_ai_models().await.unwrap().len(), 1);
    assert!(Arc::ptr_eq(&before, &manager.snapshot().await));
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn delete_and_rebind_commit_together_and_failed_settings_write_rolls_back_everything() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let old = db
        .create_ai_model(input(pid, "old", ModelCapability::Chat))
        .await
        .unwrap();
    let new = db
        .create_ai_model(input(pid, "new", ModelCapability::Chat))
        .await
        .unwrap();
    let manager = manager(&db).await;
    manager
        .update_patch(patch(
            json!({"ai":{"chat_model_alias":format!("id:{}",old.id)},"log":{"level":"WARN"}}),
        ))
        .await
        .unwrap();
    let before = settings(&db).await;
    let memory = manager.snapshot().await;
    let rejection = reject(
        &db,
        "nuono_global_configs",
        "UPDATE",
        "NEW.key = 'runtime.settings.v1'",
    )
    .await;
    let rebind = || patch(json!({"ai":{"chat_model_alias":format!("id:{}",new.id)}}));
    assert!(
        manager
            .change_ai_model(ModelChange::Delete { id: old.id }, rebind())
            .await
            .is_err()
    );
    assert_eq!(db.get_ai_model(old.id).await.unwrap().unwrap(), old);
    assert_eq!(settings(&db).await, before);
    assert!(Arc::ptr_eq(&memory, &manager.snapshot().await));
    remove_rejection(&db, "nuono_global_configs", rejection).await;
    manager
        .change_ai_model(ModelChange::Delete { id: old.id }, rebind())
        .await
        .unwrap();
    assert!(db.get_ai_model(old.id).await.unwrap().is_none());
    assert_eq!(
        manager.snapshot().await.ai.chat_model_alias,
        format!("id:{}", new.id)
    );
    assert_eq!(manager.snapshot().await.log.level, "WARN");
    let restarted = self::manager(&db).await;
    assert_eq!(
        restarted.snapshot().await.ai.chat_model_alias,
        manager.snapshot().await.ai.chat_model_alias
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_delete_preserves_settings_secrets_and_memory() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let old = db
        .create_ai_model(input(pid, "old", ModelCapability::Chat))
        .await
        .unwrap();
    let manager = manager(&db).await;
    let before = settings(&db).await;
    let memory = manager.snapshot().await;
    reject(
        &db,
        "nuono_ai_models",
        "DELETE",
        &format!("OLD.id = {}", old.id),
    )
    .await;
    let mut update = patch(json!({"log":{"level":"WARN"}}));
    update
        .secrets
        .push(("ai.api_key".into(), Some("new-secret".into())));
    assert!(
        manager
            .change_ai_model(ModelChange::Delete { id: old.id }, update)
            .await
            .is_err()
    );
    assert_eq!(settings(&db).await, before);
    assert!(
        !db.all_secret_values()
            .await
            .unwrap()
            .contains_key("ai.api_key")
    );
    assert!(Arc::ptr_eq(&memory, &manager.snapshot().await));
    assert!(db.get_ai_model(old.id).await.unwrap().is_some());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn bindings_enforce_capability_and_protect_model_and_provider_mutations() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let chat = db
        .create_ai_model(input(pid, "bound-chat", ModelCapability::Chat))
        .await
        .unwrap();
    let embed = db
        .create_ai_model(input(pid, "bound-embed", ModelCapability::Embedding))
        .await
        .unwrap();
    let manager = manager(&db).await;

    // 能力不匹配的绑定必须拒绝。
    assert!(
        manager
            .update_patch(patch(
                json!({"ai":{"chat_model_alias":format!("id:{}",embed.id)}})
            ))
            .await
            .is_err()
    );
    assert!(
        manager
            .update_patch(patch(json!({"ai":{"embedding_model_id":chat.id}})))
            .await
            .is_err()
    );

    // 同一轻量对话模型可同时用于判断/整理与备用链。
    manager
        .update_patch(patch(json!({
            "ai": {
                "judge_model_alias": format!("id:{}", chat.id),
                "provider_fallback_chain": [format!("id:{}", chat.id)]
            }
        })))
        .await
        .unwrap();
    manager
        .update_patch(patch(json!({
            "ai": {
                "judge_model_alias": "",
                "provider_fallback_chain": []
            }
        })))
        .await
        .unwrap();

    for slot in [
        "chat_model_alias",
        "judge_model_alias",
        "provider_fallback_chain",
        "embedding_model_id",
    ] {
        let target_id = if slot == "embedding_model_id" {
            embed.id
        } else {
            chat.id
        };
        let ai = match slot {
            "provider_fallback_chain" => json!({slot:[format!("id:{target_id}")]}),
            "embedding_model_id" => json!({slot:target_id.to_string()}),
            _ => json!({slot:format!("id:{target_id}")}),
        };
        manager.update_patch(patch(json!({"ai":ai}))).await.unwrap();
        assert!(matches!(
            manager
                .change_ai_model(ModelChange::Delete { id: target_id }, Default::default())
                .await,
            Err(NuonoError::Conflict(_))
        ));
        assert!(matches!(
            manager
                .change_ai_model(
                    ModelChange::Update {
                        id: target_id,
                        patch: UpdateAiModel {
                            enabled: Some(false),
                            ..Default::default()
                        }
                    },
                    Default::default()
                )
                .await,
            Err(NuonoError::Conflict(_))
        ));
        // 停用所属渠道或清空渠道密钥同样会被引用完整性拦截。
        assert!(matches!(
            manager
                .change_ai_provider(
                    ProviderChange::Update {
                        id: pid,
                        patch: UpdateAiProvider {
                            enabled: Some(false),
                            ..Default::default()
                        }
                    },
                    Default::default()
                )
                .await,
            Err(NuonoError::Conflict(_))
        ));
        assert!(matches!(
            manager
                .change_ai_provider(
                    ProviderChange::Update {
                        id: pid,
                        patch: UpdateAiProvider {
                            api_key: Some(""),
                            ..Default::default()
                        }
                    },
                    Default::default()
                )
                .await,
            Err(NuonoError::Conflict(_))
        ));
        let reset = match slot {
            "provider_fallback_chain" => json!({slot:[]}),
            "embedding_model_id" => json!({slot:null}),
            _ => json!({slot:""}),
        };
        manager
            .update_patch(patch(json!({"ai":reset})))
            .await
            .unwrap();
    }
    assert!(db.get_ai_model(chat.id).await.unwrap().unwrap().enabled);
    // 渠道下仍有模型时拒绝删除渠道。
    assert!(matches!(
        manager
            .change_ai_provider(ProviderChange::Delete { id: pid }, Default::default())
            .await,
        Err(NuonoError::Conflict(_))
    ));
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn competing_selection_and_deletion_have_one_winner_and_no_dangling_reference() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let first = manager(&db).await;
    let second = manager(&db).await;
    for _ in 0..8 {
        let model = db
            .create_ai_model(input(pid, "race", ModelCapability::Chat))
            .await
            .unwrap();
        let (selected, deleted) = tokio::join!(
            first.update_patch(patch(
                json!({"ai":{"chat_model_alias":format!("id:{}",model.id)}})
            )),
            second.change_ai_model(ModelChange::Delete { id: model.id }, Default::default()),
        );
        assert_ne!(selected.is_ok(), deleted.is_ok());
        let bound = settings(&db).await["ai"]["chat_model_alias"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            bound == format!("id:{}", model.id),
            db.get_ai_model(model.id).await.unwrap().is_some()
        );
        first
            .update_patch(patch(json!({"ai":{"chat_model_alias":""}})))
            .await
            .unwrap();
    }
    db.shutdown().await.unwrap();
}

struct BlockedValidator(tokio::sync::Notify);
#[async_trait::async_trait]
impl RuntimeSettingsValidator for BlockedValidator {
    async fn validate(&self, _: RuntimeConfigSnapshot) -> Result<Value> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancelled_validation_rolls_back_the_model_and_releases_transaction_locks() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(4).await;
    let pid = default_provider(&db).await;
    let manager = manager(&db).await;
    let model = db
        .create_ai_model(input(pid, "kept", ModelCapability::Chat))
        .await
        .unwrap();
    let before = settings(&db).await;
    let validator = Arc::new(BlockedValidator(tokio::sync::Notify::new()));
    let worker_db = db.clone();
    let worker_validator = validator.clone();
    let task = tokio::spawn(async move {
        RuntimeSettingsStore::change_model(
            &worker_db,
            ModelChange::Delete { id: model.id },
            &patch(json!({"log":{"level":"WARN"}})),
            worker_validator.as_ref(),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), validator.0.notified())
        .await
        .unwrap();
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.update_patch(patch(json!({"log":{"level":"ERROR"}}))),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(db.get_ai_model(model.id).await.unwrap().is_some());
    let mut after = settings(&db).await;
    after["log"]["level"] = before["log"]["level"].clone();
    assert_eq!(after, before);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn secret_failure_after_settings_write_rolls_back_model_settings_and_snapshot() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(3).await;
    let pid = default_provider(&db).await;
    let model = db
        .create_ai_model(input(pid, "keep", ModelCapability::Chat))
        .await
        .unwrap();
    let manager = manager(&db).await;
    let before = settings(&db).await;
    let memory = manager.snapshot().await;
    reject(
        &db,
        "nuono_runtime_secrets",
        "INSERT",
        "NEW.key = 'ai.api_key'",
    )
    .await;
    let mut change = patch(json!({"log":{"level":"WARN"}}));
    change
        .secrets
        .push(("ai.api_key".into(), Some("new-key".into())));
    assert!(
        manager
            .change_ai_model(ModelChange::Delete { id: model.id }, change)
            .await
            .is_err()
    );
    assert_eq!(db.get_ai_model(model.id).await.unwrap().unwrap(), model);
    assert_eq!(settings(&db).await, before);
    assert!(Arc::ptr_eq(&memory, &manager.snapshot().await));
    assert!(
        !db.all_secret_values()
            .await
            .unwrap()
            .contains_key("ai.api_key")
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn effective_fallback_binding_is_checked_even_when_the_stored_tree_omits_it() {
    let _environment_lock = test_support::env_lock().await;
    let db = test_support::test_db(3).await;
    let pid = default_provider(&db).await;
    let row = db
        .create_ai_model(input(pid, "fallback", ModelCapability::Chat))
        .await
        .unwrap();
    db.set_global_config("runtime.settings.v1", json!({"ai":{}}))
        .await
        .unwrap();
    let mut startup = NuonoConfig::default();
    startup.ai.chat_model_alias = format!("id:{}", row.id);
    let manager = ConfigManager::for_test(startup, "/tmp/unused-model-config.toml".into());
    manager.attach_database(db.clone()).await.unwrap();
    assert!(matches!(
        manager
            .change_ai_model(ModelChange::Delete { id: row.id }, Default::default())
            .await,
        Err(NuonoError::Conflict(_))
    ));
    assert!(db.get_ai_model(row.id).await.unwrap().is_some());
    assert!(
        manager
            .update_patch(patch(json!({"ai":{"chat_model_alias":"id:2147483647"}})))
            .await
            .is_err()
    );
    assert_eq!(settings(&db).await, json!({"ai":{}}));
    db.shutdown().await.unwrap();
}
