use super::*;
use nuono_app::plugin_data::PluginDataStore;
use nuono_plugin::PluginMigrationForBackend;
use std::sync::Mutex;

#[derive(Clone)]
struct ContractPlugin {
    name: String,
    steps: Arc<Mutex<Vec<(&'static str, PluginActivationReason)>>>,
    declarations: Arc<AtomicUsize>,
    migrations: Vec<PluginMigrationForBackend>,
    fail_enable: bool,
}

struct ContractLifecycle {
    steps: Arc<Mutex<Vec<(&'static str, PluginActivationReason)>>>,
    reason: PluginActivationReason,
    fail_enable: bool,
}

#[async_trait::async_trait]
impl nuono_plugin::MountedLifecycle for ContractLifecycle {
    async fn on_enable(&mut self) -> nuono_plugin::NuonoResult<()> {
        self.steps.lock().unwrap().push(("enable", self.reason));
        if self.fail_enable {
            return Err(nuono_plugin::NuonoError::Internal("enable rejected".into()));
        }
        Ok(())
    }
}

impl ContractPlugin {
    fn new(name: String) -> Self {
        let sql = "CREATE TABLE activation_contract (value TEXT PRIMARY KEY); INSERT INTO activation_contract VALUES ('1')";
        Self {
            name,
            steps: Default::default(),
            declarations: Default::default(),
            migrations: vec![PluginMigrationForBackend {
                version: 1,
                description: "activation contract".into(),
                pg_sql: sql.into(),
                sqlite_sql: "CREATE TABLE activation_contract (value TEXT PRIMARY KEY) STRICT; INSERT INTO activation_contract VALUES ('1')".into(),
            }],
            fail_enable: false,
        }
    }

    fn loaded(&self) -> LoadedPlugin {
        LoadedPlugin::new(self.clone())
    }
}

#[async_trait::async_trait]
impl Plugin for ContractPlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        use nuono_host_ext::PluginDescriptorHostExt;
        use nuono_host_ext::storage_manifest::{
            PluginStorageDeclaration, PluginStorageVersion, PortableManifest,
        };
        self.declarations.fetch_add(1, Ordering::SeqCst);
        let mut manifest = PortableManifest::empty(&self.name);
        manifest.table_prefix = "activation_".into();
        manifest.postgres_schema =
            "CREATE TABLE activation_contract (value TEXT PRIMARY KEY)".into();
        manifest.sqlite_schema =
            "CREATE TABLE activation_contract (value TEXT PRIMARY KEY) STRICT".into();
        let storage = PluginStorageDeclaration {
            manifest,
            versions: self
                .migrations
                .iter()
                .cloned()
                .map(|migration| PluginStorageVersion {
                    version: migration.version,
                    description: migration.description,
                    postgres_sql: migration.pg_sql,
                    sqlite_sql: migration.sqlite_sql,
                })
                .collect(),
        };
        nuono_plugin::PluginDescriptor::new(&self.name, "1.0.0", "activation contract")
            .host_extensions(|ext| ext.storage_declaration(storage))
    }

    async fn mount(
        &self,
        ctx: PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        // 建表语句故意不加 IF NOT EXISTS 或冲突忽略：一旦迁移被重复执行就会直接报错。
        assert_eq!(
            ctx.db()
                .query_json("SELECT value AS data FROM activation_contract", vec![])
                .await?
                .len(),
            1
        );
        let reason = ctx.activation_reason();
        self.steps.lock().unwrap().push(("load", reason));
        Ok(
            nuono_plugin::MountedPlugin::new().with_lifecycle(ContractLifecycle {
                steps: self.steps.clone(),
                reason,
                fail_enable: self.fail_enable,
            }),
        )
    }
}

#[tokio::test]
async fn every_activation_runs_migrations_load_enable_with_an_explicit_reason() {
    let (host, db, name) = host_for_activation_test().await;
    let plugin = ContractPlugin::new(name.clone());
    host.init_with_plugins(vec![plugin.loaded()]).await.unwrap();
    host.toggle(&name, false).await.unwrap();
    host.toggle(&name, true).await.unwrap();
    host.reload_with_candidate(&name, plugin.loaded(), true)
        .await
        .unwrap();
    assert_eq!(
        *plugin.steps.lock().unwrap(),
        vec![
            ("load", PluginActivationReason::Startup),
            ("enable", PluginActivationReason::Startup),
            ("load", PluginActivationReason::Enable),
            ("enable", PluginActivationReason::Enable),
            ("load", PluginActivationReason::Rebuild),
            ("enable", PluginActivationReason::Rebuild),
        ]
    );
    assert_eq!(plugin.declarations.load(Ordering::SeqCst), 3);
    host.toggle(&name, false).await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabled_plugins_register_storage_without_running_lifecycle() {
    let (host, db, name) = host_for_activation_test().await;
    db.sync_plugin(&name, "1.0.0", &serde_json::json!({}))
        .await
        .unwrap();
    db.set_plugin_enabled(&name, false).await.unwrap();
    let plugin = ContractPlugin::new(name.clone());
    host.init_with_plugins(vec![plugin.loaded()]).await.unwrap();
    assert!(plugin.steps.lock().unwrap().is_empty());
    assert_eq!(
        db.query_json("SELECT value AS data FROM activation_contract", vec![])
            .await
            .unwrap()
            .len(),
        1
    );
    host.toggle(&name, true).await.unwrap();
    assert_eq!(plugin.steps.lock().unwrap().len(), 2);
    host.toggle(&name, false).await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_migration_declaration_preserves_a_running_instance_on_rebuild() {
    let (host, db, name) = host_for_activation_test().await;
    let plugin = ContractPlugin::new(name.clone());
    host.init_with_plugins(vec![plugin.loaded()]).await.unwrap();
    let mut invalid = plugin.clone();
    invalid.migrations[0].sqlite_sql.clear();
    assert!(
        host.reload_with_candidate(&name, invalid.loaded(), true)
            .await
            .is_err()
    );
    assert!(db.is_plugin_enabled(&name).await.unwrap());
    assert_eq!(plugin.steps.lock().unwrap().len(), 2);
    host.toggle(&name, false).await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn migration_failure_rolls_back_schema_and_never_calls_lifecycle() {
    let (host, db, name) = host_for_activation_test().await;
    let mut plugin = ContractPlugin::new(name.clone());
    let sql = "INSERT INTO missing_activation_table VALUES ('fail')";
    plugin.migrations.push(PluginMigrationForBackend {
        version: 2,
        description: "failing migration".into(),
        pg_sql: sql.into(),
        sqlite_sql: sql.into(),
    });
    assert!(host.init_with_plugins(vec![plugin.loaded()]).await.is_err());
    assert!(plugin.steps.lock().unwrap().is_empty());
    assert!(
        db.query_json("SELECT value AS data FROM activation_contract", vec![])
            .await
            .is_err()
    );
    let valid = ContractPlugin::new(name.clone());
    host.init_with_plugins(vec![valid.loaded()]).await.unwrap();
    assert_eq!(
        *valid.steps.lock().unwrap(),
        vec![
            ("load", PluginActivationReason::Startup),
            ("enable", PluginActivationReason::Startup)
        ]
    );
    host.toggle(&name, false).await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_enable_failure_is_fail_closed_but_does_not_undo_committed_migrations() {
    let (host, db, name) = host_for_activation_test().await;
    let mut plugin = ContractPlugin::new(name.clone());
    plugin.fail_enable = true;
    host.init_with_plugins(vec![plugin.loaded()]).await.unwrap();
    assert_eq!(plugin.steps.lock().unwrap().len(), 2);
    assert!(!db.is_plugin_enabled(&name).await.unwrap());
    assert!(!host.all_plugins().await.contains(&name));
    assert_eq!(
        db.query_json("SELECT value AS data FROM activation_contract", vec![])
            .await
            .unwrap()
            .len(),
        1
    );
    drop(host);
    db.shutdown().await.unwrap();
}
