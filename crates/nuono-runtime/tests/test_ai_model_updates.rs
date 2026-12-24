//! 验证 PostgreSQL 与 SQLite 下 AI 渠道与模型的创建与增量更新行为是否一致。

use nuono_runtime::db::{
    CreateAiModel, CreateAiProvider, ModelCapability, UpdateAiModel, UpdateAiProvider,
};

#[tokio::test]
async fn provider_and_model_patches_preserve_omitted_fields_and_support_explicit_clears() {
    let db = nuono_runtime::test_support::test_db(2).await;
    let first_provider = db
        .create_ai_provider(CreateAiProvider {
            name: "fixture-provider",
            vendor: "deepseek",
            protocol: "openai_compatible",
            base_url: "https://example.invalid/v1",
            api_key: Some("fixture-key"),
            extra_headers: None,
        })
        .await
        .unwrap();
    let second_provider = db
        .create_ai_provider(CreateAiProvider {
            name: "second-provider",
            vendor: "openai",
            protocol: "responses",
            base_url: "https://example.invalid/v1",
            api_key: None,
            extra_headers: None,
        })
        .await
        .unwrap();
    let first = db
        .create_ai_model(CreateAiModel {
            provider_id: first_provider.id,
            name: "original",
            model_id: "fixture-model",
            capability: ModelCapability::Chat,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(first.enabled);
    let second = db
        .create_ai_model(CreateAiModel {
            provider_id: second_provider.id,
            name: "second",
            model_id: "second-model",
            capability: ModelCapability::Embedding,
            ..Default::default()
        })
        .await
        .unwrap();

    let unchanged = db
        .update_ai_model(first.id, UpdateAiModel::default())
        .await
        .unwrap();
    assert_eq!(unchanged.name, first.name);
    assert_eq!(unchanged.api_key.as_deref(), Some("fixture-key"));
    assert!(unchanged.enabled);

    let edited = db
        .update_ai_model(
            first.id,
            UpdateAiModel {
                name: Some("renamed"),
                enabled: Some(false),
                ..UpdateAiModel::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.name, "renamed");
    assert!(!edited.enabled);
    assert_eq!(edited.provider_name, first.provider_name);
    assert_eq!(edited.protocol, first.protocol);
    assert_eq!(edited.model_id, first.model_id);
    assert_eq!(edited.base_url, first.base_url);

    db.update_ai_provider(
        first_provider.id,
        UpdateAiProvider {
            api_key: Some(""),
            ..UpdateAiProvider::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        db.get_ai_model(first.id).await.unwrap().unwrap().api_key,
        None
    );

    db.update_ai_provider(
        second_provider.id,
        UpdateAiProvider {
            api_key: Some("replacement-key"),
            ..UpdateAiProvider::default()
        },
    )
    .await
    .unwrap();
    let refreshed = db.get_ai_model(second.id).await.unwrap().unwrap();
    assert_eq!(refreshed.api_key.as_deref(), Some("replacement-key"));
    assert_eq!(refreshed.capability, ModelCapability::Embedding);
    db.shutdown().await.unwrap();
}
