use nuono_app::plugin_data::{PluginDataStore, PluginStateCollection, PluginStateScope};
use nuono_runtime::service::plugin_debug::get_plugin_kv;

#[tokio::test]
async fn storage_inspection_preserves_namespace_instead_of_inventing_plugin_ownership() {
    let db = nuono_runtime::test_support::test_db(2).await;
    db.sync_plugin("sample_plugin", "1", &serde_json::json!({}))
        .await
        .unwrap();
    let collection =
        PluginStateCollection::new("sample_plugin", "default", PluginStateScope::global()).unwrap();
    db.state_set(&collection, "sample", 1, "{\"count\":1}".into())
        .await
        .unwrap();
    let rows = get_plugin_kv(&db, 200).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].namespace, "sample_plugin/default/global");
    let json = serde_json::to_value(&rows[0]).unwrap();
    assert!(json.get("namespace").is_some());
    assert!(json.get("plugin_name").is_none());
    db.shutdown().await.unwrap();
}
