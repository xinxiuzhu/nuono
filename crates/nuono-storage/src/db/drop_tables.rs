//! 受控数据表删除与清空：支持站长批量清空或删除非核心数据表，并在同一事务中同步更新插件存储台账与审计日志。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sea_orm::{ActiveValue::Set, ConnectionTrait, DbBackend, EntityTrait, Statement};
use serde::{Deserialize, Serialize};

use super::{
    Database,
    inspection::{identifier, is_droppable_table, qualified_table},
    migrations::migration_transaction,
};
use crate::{
    entity::audit_events,
    error::{NuonoError, Result},
    portable::{DroppedPluginSync, sync_dropped_tables},
};

const MAX_DROP_TABLES: usize = 64;

/// 批量删除非核心数据表的请求载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DropTablesRequest {
    /// 待删除的精确表名列表（至少 1 张，最多 64 张）。
    pub tables: Vec<String>,
    /// 显式风险确认开关，必须为 `true`。
    pub confirm: bool,
}

/// 批量删除数据表的执行回执。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DropTablesResult {
    /// 实际执行删除的表名列表（按外键安全顺序排列）。
    pub dropped_tables: Vec<String>,
    /// 仅移除了部分表、已同步更新存储清单的插件 ID 列表。
    pub updated_plugins: Vec<String>,
    /// 全部业务表均已清空、迁移历史已重置的插件 ID 列表。
    pub reset_plugins: Vec<String>,
}

/// 批量清空非核心数据表记录的请求载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TruncateTablesRequest {
    /// 待清空的精确表名列表（至少 1 张，最多 64 张）。
    pub tables: Vec<String>,
    /// 显式风险确认开关，必须为 `true`。
    pub confirm: bool,
}

/// 批量清空数据表记录的执行回执。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TruncateTablesResult {
    /// 实际已清空记录的表名列表（按外键安全顺序排列）。
    pub truncated_tables: Vec<String>,
    /// 累计删除的记录总数。
    pub deleted_rows: u64,
}

impl Database {
    /// 批量删除非核心数据表，并在同一事务内校验外键依赖、同步插件存储清单与写入审计日志。
    ///
    /// # Errors
    /// 当未确认、表名非法、包含 `nuono_` 核心表、表不存在、存在外部外键引用或事务写入失败时返回错误。
    pub async fn drop_tables(
        &self,
        request: &DropTablesRequest,
        actor: &str,
    ) -> Result<DropTablesResult> {
        if !request.confirm {
            return Err(NuonoError::InvalidInput(
                "删除数据表前必须显式确认风险".into(),
            ));
        }
        if request.tables.is_empty() {
            return Err(NuonoError::InvalidInput(
                "请至少选择一张要删除的数据表".into(),
            ));
        }
        if request.tables.len() > MAX_DROP_TABLES {
            return Err(NuonoError::InvalidInput(format!(
                "单次最多删除 {MAX_DROP_TABLES} 张数据表"
            )));
        }

        let mut drop_set = BTreeSet::new();
        for raw_name in &request.tables {
            let name = raw_name.trim();
            identifier(name)?;
            if !is_droppable_table(name) {
                return Err(NuonoError::PermissionDenied(format!(
                    "数据表 {name} 属于框架核心表，禁止删除"
                )));
            }
            drop_set.insert(name.to_owned());
        }

        let tx = migration_transaction(self.orm()).await?;
        let backend = self.backend();
        if backend == DbBackend::Postgres {
            tx.execute_unprepared("SET LOCAL statement_timeout = '10s'")
                .await?;
            tx.execute_unprepared("SET LOCAL lock_timeout = '3s'")
                .await?;
        }

        let existing = list_tables_on(&tx, backend).await?;
        for name in &drop_set {
            if !existing.contains(name) {
                return Err(NuonoError::NotFound(format!("数据表不存在: {name}")));
            }
        }

        let foreign_keys = load_foreign_key_graph(&tx, backend, &existing).await?;
        check_external_foreign_keys(&foreign_keys, &drop_set, "删除")?;
        let ordered = order_tables_for_drop(&drop_set, &foreign_keys)?;

        for table in &ordered {
            let table_sql = qualified_table(backend, table)?;
            tx.execute_unprepared(&format!("DROP TABLE {table_sql}"))
                .await?;
        }

        let sync: DroppedPluginSync = sync_dropped_tables(&tx, &drop_set).await?;

        let metadata = serde_json::json!({
            "tables": ordered,
            "updated_plugins": sync.updated_plugins,
            "reset_plugins": sync.reset_plugins,
        });
        let now = crate::clock::db_now();
        audit_events::Entity::insert(audit_events::ActiveModel {
            category: Set(crate::audit::CATEGORY_EVENT.to_string()),
            occurred_at_ms: Set(now.timestamp_millis()),
            action: Set("database.tables_dropped".to_string()),
            bot_id: Set(None),
            details_json: Set(metadata.to_string()),
            actor_label: Set(Some(actor.into())),
            result: Set("ok".into()),
            ..Default::default()
        })
        .exec(&tx)
        .await?;

        tx.commit().await?;
        if ordered.iter().any(|table| table == "nuono_filter_rules") {
            self.invalidate_filter_cache().await;
        }
        if !sync.updated_plugins.is_empty()
            || !sync.reset_plugins.is_empty()
            || ordered.iter().any(|table| {
                matches!(
                    table.as_str(),
                    "nuono_plugins"
                        | "nuono_plugin_overrides"
                        | "nuono_plugin_scope_targets"
                        | "nuono_runtime_secrets"
                        | "nuono_global_configs"
                )
            })
        {
            self.invalidate_plugin_control_plane();
        }
        if ordered.iter().any(|table| table == "nuono_global_configs") {
            self.permission_cache.invalidate_banned_users();
            self.locale_cache.invalidate_all();
        }
        if ordered
            .iter()
            .any(|table| matches!(table.as_str(), "nuono_groups" | "nuono_group_bots"))
        {
            self.invalidate_group_cache();
        }
        if ordered
            .iter()
            .any(|table| matches!(table.as_str(), "nuono_users" | "nuono_platform_identities"))
        {
            self.identity_cache.invalidate_all();
            self.permission_cache.invalidate_roles();
        }
        self.bump_history_lookup_epoch();
        self.reset_ai_module_state();

        Ok(DropTablesResult {
            dropped_tables: ordered,
            updated_plugins: sync.updated_plugins,
            reset_plugins: sync.reset_plugins,
        })
    }

    /// 批量清空非核心数据表中的所有记录（保留表结构与迁移历史），并写入审计日志。
    ///
    /// # Errors
    /// 当未确认、表名非法、包含 `nuono_` 核心表、表不存在、存在外部外键引用或事务写入失败时返回错误。
    pub async fn truncate_tables(
        &self,
        request: &TruncateTablesRequest,
        actor: &str,
    ) -> Result<TruncateTablesResult> {
        if !request.confirm {
            return Err(NuonoError::InvalidInput(
                "清空数据表前必须显式确认风险".into(),
            ));
        }
        if request.tables.is_empty() {
            return Err(NuonoError::InvalidInput(
                "请至少选择一张要清空的数据表".into(),
            ));
        }
        if request.tables.len() > MAX_DROP_TABLES {
            return Err(NuonoError::InvalidInput(format!(
                "单次最多清空 {MAX_DROP_TABLES} 张数据表"
            )));
        }

        let mut target_set = BTreeSet::new();
        for raw_name in &request.tables {
            let name = raw_name.trim();
            identifier(name)?;
            if !is_droppable_table(name) {
                return Err(NuonoError::PermissionDenied(format!(
                    "数据表 {name} 属于框架核心表，禁止清空"
                )));
            }
            target_set.insert(name.to_owned());
        }

        let tx = migration_transaction(self.orm()).await?;
        let backend = self.backend();
        if backend == DbBackend::Postgres {
            tx.execute_unprepared("SET LOCAL statement_timeout = '10s'")
                .await?;
            tx.execute_unprepared("SET LOCAL lock_timeout = '3s'")
                .await?;
        }

        let existing = list_tables_on(&tx, backend).await?;
        for name in &target_set {
            if !existing.contains(name) {
                return Err(NuonoError::NotFound(format!("数据表不存在: {name}")));
            }
        }

        let foreign_keys = load_foreign_key_graph(&tx, backend, &existing).await?;
        check_external_foreign_keys(&foreign_keys, &target_set, "清空")?;
        let ordered = order_tables_for_drop(&target_set, &foreign_keys)?;

        let mut deleted_rows = 0u64;
        for table in &ordered {
            let table_sql = qualified_table(backend, table)?;
            let exec_result = tx
                .execute_raw(Statement::from_string(
                    backend,
                    format!("DELETE FROM {table_sql}"),
                ))
                .await?;
            deleted_rows = deleted_rows.saturating_add(exec_result.rows_affected());
        }

        let metadata = serde_json::json!({
            "tables": ordered,
            "deleted_rows": deleted_rows,
        });
        let now = crate::clock::db_now();
        audit_events::Entity::insert(audit_events::ActiveModel {
            category: Set(crate::audit::CATEGORY_EVENT.to_string()),
            occurred_at_ms: Set(now.timestamp_millis()),
            action: Set("database.tables_truncated".to_string()),
            bot_id: Set(None),
            details_json: Set(metadata.to_string()),
            actor_label: Set(Some(actor.into())),
            result: Set("ok".into()),
            ..Default::default()
        })
        .exec(&tx)
        .await?;

        tx.commit().await?;
        if ordered.iter().any(|table| table == "nuono_filter_rules") {
            self.invalidate_filter_cache().await;
        }
        if ordered.iter().any(|table| {
            matches!(
                table.as_str(),
                "nuono_plugins"
                    | "nuono_plugin_overrides"
                    | "nuono_plugin_scope_targets"
                    | "nuono_runtime_secrets"
                    | "nuono_global_configs"
            )
        }) {
            self.invalidate_plugin_control_plane();
        }
        if ordered.iter().any(|table| table == "nuono_global_configs") {
            self.permission_cache.invalidate_banned_users();
            self.locale_cache.invalidate_all();
        }
        if ordered
            .iter()
            .any(|table| matches!(table.as_str(), "nuono_groups" | "nuono_group_bots"))
        {
            self.invalidate_group_cache();
        }
        if ordered
            .iter()
            .any(|table| matches!(table.as_str(), "nuono_users" | "nuono_platform_identities"))
        {
            self.identity_cache.invalidate_all();
            self.permission_cache.invalidate_roles();
        }
        self.bump_history_lookup_epoch();

        Ok(TruncateTablesResult {
            truncated_tables: ordered,
            deleted_rows,
        })
    }
}

async fn list_tables_on<C: ConnectionTrait>(
    conn: &C,
    backend: DbBackend,
) -> Result<BTreeSet<String>> {
    let sql = match backend {
        DbBackend::Sqlite => {
            "SELECT name AS table_name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        }
        DbBackend::Postgres => {
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name"
        }
        _ => return Err(NuonoError::DatabaseQuery("不支持的数据库后端".into())),
    };
    let rows = conn
        .query_all_raw(Statement::from_string(backend, sql))
        .await?;
    let mut tables = BTreeSet::new();
    for row in rows {
        tables.insert(row.try_get::<String>("", "table_name")?);
    }
    Ok(tables)
}

/// 构建「引用表 -> 被引用目标表集合」的外键图（忽略自引用）。
async fn load_foreign_key_graph<C: ConnectionTrait>(
    conn: &C,
    backend: DbBackend,
    tables: &BTreeSet<String>,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut graph = BTreeMap::<String, BTreeSet<String>>::new();
    match backend {
        DbBackend::Sqlite => {
            for table in tables {
                identifier(table)?;
                let rows = conn
                    .query_all_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        format!("PRAGMA foreign_key_list(\"{table}\")"),
                    ))
                    .await?;
                for row in rows {
                    let target = row.try_get::<String>("", "table")?;
                    if target != *table {
                        graph.entry(table.clone()).or_default().insert(target);
                    }
                }
            }
        }
        DbBackend::Postgres => {
            let rows = conn
                .query_all_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT origin.relname AS source, destination.relname AS target \
                     FROM pg_constraint k \
                     JOIN pg_class origin ON origin.oid = k.conrelid \
                     JOIN pg_namespace n ON n.oid = origin.relnamespace \
                     JOIN pg_class destination ON destination.oid = k.confrelid \
                     WHERE k.contype = 'f' AND n.nspname = 'public'",
                ))
                .await?;
            for row in rows {
                let source = row.try_get::<String>("", "source")?;
                let target = row.try_get::<String>("", "target")?;
                if source != target {
                    graph.entry(source).or_default().insert(target);
                }
            }
        }
        _ => return Err(NuonoError::DatabaseQuery("不支持的数据库后端".into())),
    }
    Ok(graph)
}

fn check_external_foreign_keys(
    graph: &BTreeMap<String, BTreeSet<String>>,
    target_set: &BTreeSet<String>,
    action: &str,
) -> Result<()> {
    for (source, targets) in graph {
        if target_set.contains(source) {
            continue;
        }
        for target in targets {
            if target_set.contains(target) {
                return Err(NuonoError::Conflict(format!(
                    "数据表 {source} 通过外键引用了 {target}，请先{action}或一并选择{action} {source}"
                )));
            }
        }
    }
    Ok(())
}

/// 按「先删子表、再删父表」的拓扑顺序排列待删表集合。
fn order_tables_for_drop(
    drop_set: &BTreeSet<String>,
    graph: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Vec<String>> {
    // 若 A 引用 B（A -> B），则必须先删 A 再删 B；因此 B 的入度加一。
    let mut indegree: BTreeMap<String, usize> =
        drop_set.iter().map(|name| (name.clone(), 0)).collect();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for source in drop_set {
        if let Some(targets) = graph.get(source) {
            for target in targets {
                if drop_set.contains(target) {
                    if let Some(count) = indegree.get_mut(target) {
                        *count += 1;
                    }
                    dependents
                        .entry(source.clone())
                        .or_default()
                        .push(target.clone());
                }
            }
        }
    }

    let mut queue: VecDeque<String> = indegree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(name, _)| name.clone())
        .collect();
    let mut ordered = Vec::with_capacity(drop_set.len());

    while let Some(current) = queue.pop_front() {
        ordered.push(current.clone());
        if let Some(targets) = dependents.get(&current) {
            for target in targets {
                if let Some(deg) = indegree.get_mut(target) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(target.clone());
                    }
                }
            }
        }
    }

    if ordered.len() != drop_set.len() {
        return Err(NuonoError::Conflict(
            "待删除的数据表之间存在循环外键依赖，无法按顺序安全删除".into(),
        ));
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portable::{manifest_tables, registered_plugins, registered_schema};
    use nuono_app::plugin_data::PluginMigrationForBackend;
    use nuono_app::plugin_manifest::PluginStorageDeclaration;

    async fn test_db() -> Database {
        let cfg = crate::config::DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
        };
        Database::from_config(&cfg).await.unwrap()
    }

    #[tokio::test]
    async fn rejects_core_tables_and_unconfirmed_requests() {
        let db = test_db().await;
        let err = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["nuono_users".into()],
                    confirm: true,
                },
                "owner",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NuonoError::PermissionDenied(_)));

        let err = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["custom_tmp".into()],
                    confirm: false,
                },
                "owner",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NuonoError::InvalidInput(_)));
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn drops_plugin_tables_in_fk_order_and_syncs_manifest_and_migrations() {
        let db = test_db().await;
        let decl = PluginStorageDeclaration::from_migrations(
            "DemoPlug",
            vec![
                PluginMigrationForBackend {
                    version: 1,
                    description: "创建父表".into(),
                    sqlite_sql: "CREATE TABLE demo_plug_parent (id INTEGER PRIMARY KEY NOT NULL)"
                        .into(),
                    pg_sql: "CREATE TABLE demo_plug_parent (id BIGINT PRIMARY KEY NOT NULL)".into(),
                },
                PluginMigrationForBackend {
                    version: 2,
                    description: "创建子表".into(),
                    sqlite_sql: "CREATE TABLE demo_plug_child (id INTEGER PRIMARY KEY NOT NULL, parent_id INTEGER NOT NULL REFERENCES demo_plug_parent(id))".into(),
                    pg_sql: "CREATE TABLE demo_plug_child (id BIGINT PRIMARY KEY NOT NULL, parent_id BIGINT NOT NULL REFERENCES demo_plug_parent(id))".into(),
                },
            ],
        )
        .unwrap();
        db.register_plugin_storage("DemoPlug", "0.1.0", &decl)
            .await
            .unwrap();

        // 单独删父表应被外部外键拦截
        let fk_err = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["demo_plug_parent".into()],
                    confirm: true,
                },
                "admin",
            )
            .await
            .unwrap_err();
        assert!(matches!(fk_err, NuonoError::Conflict(_)));

        // 先删子表：应同步更新 manifest，并保持结构校验一致
        let partial = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["demo_plug_child".into()],
                    confirm: true,
                },
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(partial.dropped_tables, vec!["demo_plug_child"]);
        assert_eq!(partial.updated_plugins, vec!["DemoPlug"]);
        assert!(partial.reset_plugins.is_empty());

        let plugins = registered_plugins(db.orm()).await.unwrap();
        let demo = plugins.iter().find(|p| p.plugin_id == "DemoPlug").unwrap();
        let remaining = manifest_tables(&demo.manifest).unwrap();
        assert_eq!(remaining, BTreeSet::from(["demo_plug_parent".to_string()]));
        let schema = registered_schema(db.orm()).await.unwrap();
        crate::portable::structure::verify_structure(db.orm(), &schema)
            .await
            .unwrap();

        // 再删父表：插件表已清空，自动重置迁移历史，且可重新按新版本声明注册
        let full = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["demo_plug_parent".into()],
                    confirm: true,
                },
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(full.dropped_tables, vec!["demo_plug_parent"]);
        assert!(full.updated_plugins.is_empty());
        assert_eq!(full.reset_plugins, vec!["DemoPlug"]);

        // 审计日志已记录
        let audit_rows = db
            .orm()
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT action FROM nuono_audit_events WHERE action = 'database.tables_dropped'",
            ))
            .await
            .unwrap();
        assert_eq!(audit_rows.len(), 2);

        // 重置后可重新以全新迁移注册，不会报降级或 checksum 冲突
        let fresh = PluginStorageDeclaration::from_migrations(
            "DemoPlug",
            vec![PluginMigrationForBackend {
                version: 1,
                description: "全新表".into(),
                sqlite_sql: "CREATE TABLE demo_plug_v2 (id INTEGER PRIMARY KEY NOT NULL)".into(),
                pg_sql: "CREATE TABLE demo_plug_v2 (id BIGINT PRIMARY KEY NOT NULL)".into(),
            }],
        )
        .unwrap();
        db.register_plugin_storage("DemoPlug", "0.2.0", &fresh)
            .await
            .unwrap();

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn batch_drop_orders_child_before_parent() {
        let db = test_db().await;
        db.orm()
            .execute_unprepared("CREATE TABLE custom_parent (id INTEGER PRIMARY KEY NOT NULL)")
            .await
            .unwrap();
        db.orm()
            .execute_unprepared(
                "CREATE TABLE custom_child (id INTEGER PRIMARY KEY NOT NULL, parent_id INTEGER NOT NULL REFERENCES custom_parent(id))",
            )
            .await
            .unwrap();

        let result = db
            .drop_tables(
                &DropTablesRequest {
                    tables: vec!["custom_parent".into(), "custom_child".into()],
                    confirm: true,
                },
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(result.dropped_tables, vec!["custom_child", "custom_parent"]);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn truncates_non_core_tables_in_fk_order_and_preserves_schema() {
        let db = test_db().await;
        db.orm()
            .execute_unprepared("CREATE TABLE custom_parent (id INTEGER PRIMARY KEY NOT NULL)")
            .await
            .unwrap();
        db.orm()
            .execute_unprepared(
                "CREATE TABLE custom_child (id INTEGER PRIMARY KEY NOT NULL, parent_id INTEGER NOT NULL REFERENCES custom_parent(id))",
            )
            .await
            .unwrap();
        db.orm()
            .execute_unprepared("INSERT INTO custom_parent (id) VALUES (1)")
            .await
            .unwrap();
        db.orm()
            .execute_unprepared("INSERT INTO custom_child (id, parent_id) VALUES (10, 1)")
            .await
            .unwrap();

        let err = db
            .truncate_tables(
                &TruncateTablesRequest {
                    tables: vec!["nuono_users".into()],
                    confirm: true,
                },
                "owner",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NuonoError::PermissionDenied(_)));

        let result = db
            .truncate_tables(
                &TruncateTablesRequest {
                    tables: vec!["custom_parent".into(), "custom_child".into()],
                    confirm: true,
                },
                "owner",
            )
            .await
            .unwrap();
        assert_eq!(
            result.truncated_tables,
            vec!["custom_child", "custom_parent"]
        );
        assert_eq!(result.deleted_rows, 2);
        assert_eq!(db.get_table_count("custom_parent").await.unwrap(), 0);
        assert_eq!(db.get_table_count("custom_child").await.unwrap(), 0);

        let audit_rows = db
            .orm()
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT action FROM nuono_audit_events WHERE action = 'database.tables_truncated'",
            ))
            .await
            .unwrap();
        assert_eq!(audit_rows.len(), 1);
        db.shutdown().await.unwrap();
    }
}
