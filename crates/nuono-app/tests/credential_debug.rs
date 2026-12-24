use nuono_app::{agent::store::ProviderModel, ai::AiConfig};

#[test]
fn debug_redacts_ai_credentials_and_arbitrary_configuration() {
    let config = AiConfig {
        api_key: "secret-key-marker".into(),
        base_url: "https://example.com/v1?token=secret-endpoint-marker".into(),
        system_prompt: Some("private-prompt-marker".into()),
        extra: [("authorization".into(), "secret-extra-marker".into())].into(),
        ..Default::default()
    };
    let debug = format!("{config:?}");
    for secret in [
        "secret-key-marker",
        "secret-endpoint-marker",
        "private-prompt-marker",
        "secret-extra-marker",
    ] {
        assert!(!debug.contains(secret), "Debug exposed {secret}");
    }
    assert!(
        debug.contains(&config.model),
        "safe model metadata remains useful"
    );
}

#[test]
fn debug_redacts_stored_provider_credentials() {
    let model = ProviderModel {
        id: 7,
        provider_id: 1,
        provider_name: "custom".into(),
        vendor: "custom".into(),
        protocol: "openai_compatible".into(),
        reasoning_effort: None,
        supports_vision: true,
        supports_audio: false,
        supports_video: false,
        supports_tools: true,
        max_concurrency: None,
        context_window: None,
        base_url: "https://example.com/v1?token=secret-endpoint-marker".into(),
        api_key: Some("secret-key-marker".into()),
        extra_headers: Default::default(),
        provider_enabled: true,
        name: "test model".into(),
        model_id: "test-model".into(),
        capability: nuono_app::model_catalog::ModelCapability::Chat,
        enabled: true,
        created_at: None,
        updated_at: None,
    };
    let debug = format!("{model:?}");
    assert!(!debug.contains("secret-key-marker"));
    assert!(!debug.contains("secret-endpoint-marker"));
    assert!(debug.contains(&model.model_id));
}

#[test]
fn debug_redacts_vector_store_credentials() {
    let settings = nuono_app::vector_store::VectorStoreSettings {
        provider: nuono_app::vector_store::VectorStoreProvider::Qdrant,
        endpoint: "https://user:pass@demo.cloud.qdrant.io:6333?token=secret-qdrant-query".into(),
        collection: "nuono_memories".into(),
        api_key: Some("secret-qdrant-key-marker".into()),
        timeout_secs: 5,
    };
    let debug = format!("{settings:?}");
    assert!(!debug.contains("secret-qdrant-key-marker"));
    assert!(!debug.contains("secret-qdrant-query"));
    assert!(!debug.contains("user:pass"));
    assert!(debug.contains("nuono_memories"));
}
