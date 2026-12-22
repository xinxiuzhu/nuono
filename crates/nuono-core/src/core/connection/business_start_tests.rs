use super::*;

#[tokio::test]
async fn prepared_runtime_rejects_events_and_manual_tasks_until_started() {
    let root = std::env::temp_dir().join(format!("nuono-business-start-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = crate::test_support::test_db(2).await;
    let config = Arc::new(
        crate::config::ConfigManager::load(Some(root.join("nuono.toml")))
            .await
            .unwrap(),
    );
    let plugin_config = Arc::new(crate::config::PluginConfigManager::with_database(
        root.join("configs"),
        db.clone(),
    ));
    let manager = ConnectionManager::new_prepared(
        db.clone(),
        Paths::with_root(&root),
        Arc::new(nuono_adapter_fixture::FixtureAdapter),
        config,
        plugin_config,
    )
    .await
    .unwrap();
    assert!(!manager.business_is_running());
    assert!(!manager.event_kernel.business_is_running());
    let event = serde_json::json!({"post_type":"message","message_type":"private","self_id":42,"user_id":7,"raw_message":"hello"});
    let (sender, mut output) = mpsc::channel(2);
    let processed = manager
        .event_kernel
        .process_runtime_post_event(42, &event.to_string(), event.clone(), sender)
        .await
        .unwrap();
    assert!(
        processed.blocked,
        "uninitialized runtime must reject business input"
    );
    assert!(output.try_recv().is_err());
    assert!(matches!(
        manager.scheduler.run_once(999, "before-start").await,
        Err(crate::NuonoError::Conflict(_))
    ));
    manager.start_business().await.unwrap();
    manager.start_business().await.unwrap();
    assert!(manager.business_is_running());
    assert!(manager.event_kernel.business_is_running());
    manager.request_business_shutdown();
    assert!(!manager.business_is_running());
    assert!(manager.start_business().await.is_err());
    manager.plugin_host.shutdown().await.unwrap();
    manager.scheduler.shutdown().await.unwrap();
    db.shutdown().await.unwrap();
}
