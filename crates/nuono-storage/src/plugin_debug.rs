//! 插件键值存储（`nuono_plugin_kv`）的站长查询与清理投影。

use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Statement,
};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::entity::{audit_events, plugin_kv, plugin_overrides, plugins};
use crate::error::{NuonoError, Result};

#[derive(Debug, Clone, Serialize)]
pub struct PluginKvRecord {
    pub plugin_id: String,
    pub collection: String,
    pub scope_key: String,
    pub namespace: String,
    pub key: String,
    pub value: String,
    pub updated_at: Option<String>,
}

/// 新增或更新单条插件键值记录的请求载荷。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpsertPluginKvRequest {
    pub plugin_id: String,
    pub collection: String,
    pub scope_key: String,
    pub key: String,
    /// 合法的 JSON 文本。
    pub value: String,
}

/// 删除单条插件键值记录的请求载荷。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletePluginKvRequest {
    pub plugin_id: String,
    pub collection: String,
    pub scope_key: String,
    pub key: String,
}

/// 按插件清空全部键值记录的请求载荷。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClearPluginKvRequest {
    pub plugin_id: String,
    pub confirm: bool,
}

/// 按插件清空键值记录的执行回执。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ClearPluginKvResult {
    pub plugin_id: String,
    pub deleted_count: u64,
}

pub async fn get_plugin_kv(db: &Database, limit: u64) -> Result<Vec<PluginKvRecord>> {
    let rows = plugin_kv::Entity::find()
        .order_by_desc(plugin_kv::Column::UpdatedAt)
        .limit(limit)
        .all(db.orm())
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let namespace = format!("{}/{}/{}", row.plugin_id, row.collection, row.scope_key);
            PluginKvRecord {
                plugin_id: row.plugin_id,
                collection: row.collection,
                scope_key: row.scope_key,
                namespace,
                key: row.record_key,
                value: row.value_json,
                updated_at: Some(crate::clock::format_wire_ts(row.updated_at)),
            }
        })
        .collect())
}

/// 新增或更新指定的单条插件键值记录（要求 `value` 为合法 JSON），并在同一事务中写入审计日志。
pub async fn upsert_plugin_kv(
    db: &Database,
    request: &UpsertPluginKvRequest,
    actor: &str,
) -> Result<PluginKvRecord> {
    let plugin_id = request.plugin_id.trim();
    let collection = request.collection.trim();
    let scope_key = request.scope_key.trim();
    let key = request.key.trim();
    let value = request.value.trim();
    if plugin_id.is_empty() || collection.is_empty() || scope_key.is_empty() || key.is_empty() {
        return Err(NuonoError::InvalidInput("插件键值标识参数不能为空".into()));
    }
    if value.is_empty() || value.len() > 65_536 {
        return Err(NuonoError::InvalidInput(
            "键值内容不能为空且不能超过 64 KiB".into(),
        ));
    }
    serde_json::from_str::<serde_json::Value>(value)
        .map_err(|_| NuonoError::InvalidInput("键值内容必须是合法的 JSON".into()))?;

    let tx = db.begin_write().await?;
    let now = crate::clock::db_now();
    let now_ms = now.timestamp_millis();
    let generation = uuid::Uuid::new_v4().to_string();
    let sql = "INSERT INTO nuono_plugin_kv \
               (plugin_id, collection, scope_key, record_key, value_json, value_version, revision, created_at_ms, updated_at_ms, generation) \
               VALUES ($1, $2, $3, $4, $5, 1, 1, $6, $6, $7) \
               ON CONFLICT(plugin_id, collection, scope_key, record_key) \
               DO UPDATE SET value_json = excluded.value_json, revision = nuono_plugin_kv.revision + 1, updated_at_ms = excluded.updated_at_ms";
    tx.execute_raw(Statement::from_sql_and_values(
        db.backend(),
        sql,
        [
            plugin_id.into(),
            collection.into(),
            scope_key.into(),
            key.into(),
            value.into(),
            now_ms.into(),
            generation.into(),
        ],
    ))
    .await
    .map_err(|err| match err.sql_err() {
        Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_)) => {
            NuonoError::InvalidInput(format!("插件 {plugin_id} 未注册，请先选择已安装的插件"))
        }
        _ => NuonoError::from(err),
    })?;

    audit_events::Entity::insert(audit_events::ActiveModel {
        category: Set(crate::audit::CATEGORY_EVENT.to_string()),
        occurred_at_ms: Set(now_ms),
        action: Set("database.plugin_kv_upserted".to_string()),
        bot_id: Set(None),
        details_json: Set(serde_json::json!({
            "plugin_id": plugin_id,
            "collection": collection,
            "scope_key": scope_key,
            "key": key,
        })
        .to_string()),
        actor_label: Set(Some(actor.into())),
        result: Set("ok".into()),
        ..Default::default()
    })
    .exec(&tx)
    .await?;

    tx.commit().await?;
    Ok(PluginKvRecord {
        plugin_id: plugin_id.to_owned(),
        collection: collection.to_owned(),
        scope_key: scope_key.to_owned(),
        namespace: format!("{plugin_id}/{collection}/{scope_key}"),
        key: key.to_owned(),
        value: value.to_owned(),
        updated_at: Some(crate::clock::format_wire_ts(now)),
    })
}

/// 删除指定的单条插件键值记录，并在同一事务中写入审计日志。
pub async fn delete_plugin_kv(
    db: &Database,
    request: &DeletePluginKvRequest,
    actor: &str,
) -> Result<()> {
    let plugin_id = request.plugin_id.trim();
    let collection = request.collection.trim();
    let scope_key = request.scope_key.trim();
    let key = request.key.trim();
    if plugin_id.is_empty() || collection.is_empty() || scope_key.is_empty() || key.is_empty() {
        return Err(NuonoError::InvalidInput("插件键值标识参数不能为空".into()));
    }

    let tx = db.begin_write().await?;
    let res = plugin_kv::Entity::delete_many()
        .filter(plugin_kv::Column::PluginId.eq(plugin_id))
        .filter(plugin_kv::Column::Collection.eq(collection))
        .filter(plugin_kv::Column::ScopeKey.eq(scope_key))
        .filter(plugin_kv::Column::RecordKey.eq(key))
        .exec(&tx)
        .await?;
    if res.rows_affected == 0 {
        return Err(NuonoError::NotFound("插件键值记录不存在".into()));
    }

    let now = crate::clock::db_now();
    audit_events::Entity::insert(audit_events::ActiveModel {
        category: Set(crate::audit::CATEGORY_EVENT.to_string()),
        occurred_at_ms: Set(now.timestamp_millis()),
        action: Set("database.plugin_kv_deleted".to_string()),
        bot_id: Set(None),
        details_json: Set(serde_json::json!({
            "plugin_id": plugin_id,
            "collection": collection,
            "scope_key": scope_key,
            "key": key,
        })
        .to_string()),
        actor_label: Set(Some(actor.into())),
        result: Set("ok".into()),
        ..Default::default()
    })
    .exec(&tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// 清空指定插件在 `nuono_plugin_kv` 中的全部键值记录，并写入审计日志。
pub async fn clear_plugin_kv(
    db: &Database,
    request: &ClearPluginKvRequest,
    actor: &str,
) -> Result<ClearPluginKvResult> {
    if !request.confirm {
        return Err(NuonoError::InvalidInput(
            "清空插件键值前必须显式确认风险".into(),
        ));
    }
    let plugin_id = request.plugin_id.trim();
    if plugin_id.is_empty() {
        return Err(NuonoError::InvalidInput("插件 ID 不能为空".into()));
    }

    let tx = db.begin_write().await?;
    let res = plugin_kv::Entity::delete_many()
        .filter(plugin_kv::Column::PluginId.eq(plugin_id))
        .exec(&tx)
        .await?;
    let deleted_count = res.rows_affected;

    let now = crate::clock::db_now();
    audit_events::Entity::insert(audit_events::ActiveModel {
        category: Set(crate::audit::CATEGORY_EVENT.to_string()),
        occurred_at_ms: Set(now.timestamp_millis()),
        action: Set("database.plugin_kv_cleared".to_string()),
        bot_id: Set(None),
        details_json: Set(serde_json::json!({
            "plugin_id": plugin_id,
            "deleted_count": deleted_count,
        })
        .to_string()),
        actor_label: Set(Some(actor.into())),
        result: Set("ok".into()),
        ..Default::default()
    })
    .exec(&tx)
    .await?;

    tx.commit().await?;
    Ok(ClearPluginKvResult {
        plugin_id: plugin_id.to_owned(),
        deleted_count,
    })
}

/// 卸载插件重启生效后执行可选存储清理的回执。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct PurgeUninstalledPluginResult {
    pub plugin_id: String,
    pub config_purged: bool,
    pub overrides_deleted: u64,
    pub secrets_deleted: u64,
    pub kv_deleted: u64,
    pub tables_dropped: Vec<String>,
}

impl Database {
    /// 清理已卸载插件的配置/密钥与/或业务数据（仅应在确认新进程已不再加载该插件后调用）。
    ///
    /// - `purge_config`: 删除群/个人覆盖与该插件归属密钥；若同时保留业务表，则仅将 `nuono_plugins` 配置列复位为默认，
    ///   保留 `table_prefix`/`portable_manifest_json` 以维护跨库备份的表归属台账；若未声明业务表或同时清理数据，则移除整行。
    /// - `purge_data`: 清空 `nuono_plugin_kv`，按外键拓扑顺序删除插件声明的全部专属 SQL 业务表与迁移记录，并同步重置台账。
    pub async fn purge_uninstalled_plugin(
        &self,
        plugin_id: &str,
        purge_config: bool,
        purge_data: bool,
        actor: &str,
    ) -> Result<PurgeUninstalledPluginResult> {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return Err(NuonoError::InvalidInput("插件 ID 不能为空".into()));
        }
        let mut result = PurgeUninstalledPluginResult {
            plugin_id: plugin_id.to_owned(),
            ..Default::default()
        };
        if !purge_config && !purge_data {
            return Ok(result);
        }

        if purge_data {
            // 先查该插件在持久化台账中声明的专属 SQL 业务表，仅对当前仍存在的表执行外键安全删表。
            let declared_tables = if let Some(row) =
                plugins::Entity::find_by_id(plugin_id.to_owned())
                    .one(self.orm())
                    .await?
                && let Some(raw_manifest) = row.portable_manifest_json.as_deref()
            {
                let manifest: nuono_app::plugin_manifest::PortableManifest =
                    crate::portable::parse_document(raw_manifest.as_bytes())?;
                crate::portable::manifest_tables(&manifest)?
            } else {
                std::collections::BTreeSet::new()
            };
            if !declared_tables.is_empty() {
                let existing: std::collections::HashSet<String> = self
                    .inspect_tables()
                    .await?
                    .into_iter()
                    .map(|info| info.name)
                    .collect();
                let to_drop: Vec<String> = declared_tables
                    .into_iter()
                    .filter(|table| existing.contains(table))
                    .collect();
                if !to_drop.is_empty() {
                    let dropped = self
                        .drop_tables(
                            &crate::db::DropTablesRequest {
                                tables: to_drop,
                                confirm: true,
                            },
                            actor,
                        )
                        .await?;
                    result.tables_dropped = dropped.dropped_tables;
                }
            }

            let kv_res = clear_plugin_kv(
                self,
                &ClearPluginKvRequest {
                    plugin_id: plugin_id.to_owned(),
                    confirm: true,
                },
                actor,
            )
            .await?;
            result.kv_deleted = kv_res.deleted_count;

            // 清理插件订阅、残留迁移记录并置空存储清单（若插件此前未建表或已手动删过部分表）。
            let tx = self.begin_write().await?;
            tx.execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "DELETE FROM nuono_plugin_subscriptions WHERE plugin_id = $1",
                [plugin_id.into()],
            ))
            .await?;
            tx.execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "DELETE FROM nuono_plugin_migrations WHERE plugin_id = $1",
                [plugin_id.into()],
            ))
            .await?;
            tx.execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "UPDATE nuono_plugins SET table_prefix = NULL, schema_version = NULL, portable_manifest_json = NULL, installed = $1 WHERE plugin_id = $2",
                [
                    if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
                        sea_orm::Value::from(false)
                    } else {
                        sea_orm::Value::from(0i64)
                    },
                    plugin_id.into(),
                ],
            ))
            .await?;
            tx.commit().await?;
            self.invalidate_plugin_control_plane();
        }

        if purge_config {
            let tx = self.begin_write().await?;
            let overrides_res = plugin_overrides::Entity::delete_many()
                .filter(plugin_overrides::Column::PluginId.eq(plugin_id))
                .exec(&tx)
                .await?;
            result.overrides_deleted = overrides_res.rows_affected;

            crate::entity::plugin_scope_targets::Entity::delete_many()
                .filter(crate::entity::plugin_scope_targets::Column::PluginId.eq(plugin_id))
                .exec(&tx)
                .await?;

            let secrets_res = tx
                .execute_raw(Statement::from_sql_and_values(
                    tx.get_database_backend(),
                    "DELETE FROM nuono_runtime_secrets WHERE owner_plugin_id = $1",
                    [plugin_id.into()],
                ))
                .await?;
            result.secrets_deleted = secrets_res.rows_affected();

            if let Some(row) = plugins::Entity::find_by_id(plugin_id.to_owned())
                .one(&tx)
                .await?
            {
                let has_retained_subscriptions = !purge_data
                    && crate::entity::plugin_subscriptions::Entity::find()
                        .filter(crate::entity::plugin_subscriptions::Column::PluginId.eq(plugin_id))
                        .one(&tx)
                        .await?
                        .is_some();
                let keep_registry_row =
                    (!purge_data && row.table_prefix.is_some()) || has_retained_subscriptions;
                if keep_registry_row {
                    let now_ms = crate::clock::db_now().timestamp_millis();
                    let next_rev = row.revision.saturating_add(1);
                    let mut active: plugins::ActiveModel = row.into();
                    active.enabled = Set(true);
                    active.group_scope = Set("all".to_owned());
                    active.direct_scope = Set("all".to_owned());
                    active.allow_user_overrides = Set(false);
                    active.allow_group_overrides = Set(false);
                    active.slow_threshold_ms = Set(None);
                    active.trigger_policy_json = Set(None);
                    active.service_config_json = Set("{}".to_owned());
                    active.config_json = Set("{}".to_owned());
                    active.revision = Set(next_rev);
                    active.updated_at_ms = Set(now_ms);
                    sea_orm::ActiveModelTrait::update(active, &tx).await?;
                } else {
                    plugins::Entity::delete_by_id(plugin_id.to_owned())
                        .exec(&tx)
                        .await?;
                }
                result.config_purged = true;
            }

            let now = crate::clock::db_now();
            audit_events::Entity::insert(audit_events::ActiveModel {
                category: Set(crate::audit::CATEGORY_EVENT.to_string()),
                occurred_at_ms: Set(now.timestamp_millis()),
                action: Set("plugin.uninstalled_config_purged".to_string()),
                bot_id: Set(None),
                details_json: Set(serde_json::json!({
                    "plugin_id": plugin_id,
                    "overrides_deleted": result.overrides_deleted,
                    "secrets_deleted": result.secrets_deleted,
                    "purge_data": purge_data,
                })
                .to_string()),
                actor_label: Set(Some(actor.into())),
                result: Set("ok".into()),
                ..Default::default()
            })
            .exec(&tx)
            .await?;

            tx.commit().await?;
            self.invalidate_plugin_control_plane();
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::ActiveValue::Set;

    #[tokio::test]
    async fn kv_inspection_limits_rows_in_descending_timestamp_order() {
        let db = crate::test_support::test_db(2).await;
        for (namespace, timestamp, value) in [
            ("old", "2000-01-01T00:00:00Z", r#""plain text""#),
            ("new", "2020-01-01T00:00:00Z", r#"{"value":"新"}"#),
            ("middle", "2010-01-01T00:00:00Z", r#""middle value""#),
        ] {
            db.sync_plugin(namespace, "1", &serde_json::json!({}))
                .await
                .unwrap();
            plugin_kv::Entity::insert(plugin_kv::ActiveModel {
                generation: sea_orm::Set(uuid::Uuid::new_v4().to_string()),
                expires_at_ms: sea_orm::Set(None),
                plugin_id: Set(namespace.into()),
                collection: Set("default".into()),
                scope_key: Set("global".into()),
                record_key: Set("same-key".into()),
                value_json: Set(value.into()),
                value_version: Set(1),
                created_at_ms: Set(chrono::DateTime::parse_from_rfc3339(timestamp)
                    .unwrap()
                    .timestamp_millis()),
                updated_at: Set(crate::clock::store_time(
                    chrono::DateTime::parse_from_rfc3339(timestamp)
                        .unwrap()
                        .with_timezone(&chrono::Utc),
                )),
                ..Default::default()
            })
            .exec(db.orm())
            .await
            .unwrap();
        }
        let latest = get_plugin_kv(&db, 2).await.unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].namespace, "new/default/global");
        assert_eq!(latest[0].key, "same-key");
        assert_eq!(latest[0].value, r#"{"value":"新"}"#);
        assert_eq!(latest[0].updated_at.as_deref(), Some("1577836800000"));
        assert_eq!(latest[1].namespace, "middle/default/global");
        assert_eq!(latest[1].updated_at.as_deref(), Some("1262304000000"));
        assert!(get_plugin_kv(&db, 0).await.unwrap().is_empty());
        let all = get_plugin_kv(&db, 100).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].namespace, "old/default/global");
        assert_eq!(all[2].value, r#""plain text""#);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn kv_inspection_preserves_unix_epoch_timestamp() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("epoch", "1", &serde_json::json!({}))
            .await
            .unwrap();
        plugin_kv::Entity::insert(plugin_kv::ActiveModel {
            generation: sea_orm::Set(uuid::Uuid::new_v4().to_string()),
            expires_at_ms: sea_orm::Set(None),
            plugin_id: Set("epoch".into()),
            collection: Set("default".into()),
            scope_key: Set("global".into()),
            record_key: Set("epoch".into()),
            value_json: Set(serde_json::to_string("value").unwrap()),
            value_version: Set(1),
            created_at_ms: Set(0),
            updated_at: Set(crate::clock::store_time(
                chrono::DateTime::from_timestamp_millis(0).unwrap(),
            )),
            ..Default::default()
        })
        .exec(db.orm())
        .await
        .unwrap();
        assert_eq!(
            get_plugin_kv(&db, 1).await.unwrap()[0]
                .updated_at
                .as_deref(),
            Some("0")
        );
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn kv_delete_and_clear_record_audit_events() {
        let db = crate::test_support::test_db(2).await;
        for plugin in ["alpha", "beta"] {
            db.sync_plugin(plugin, "1", &serde_json::json!({}))
                .await
                .unwrap();
        }
        for (plugin, key, value) in [
            ("alpha", "k1", r#""v1""#),
            ("alpha", "k2", r#""v2""#),
            ("beta", "k1", r#""vb""#),
        ] {
            plugin_kv::Entity::insert(plugin_kv::ActiveModel {
                generation: Set(uuid::Uuid::new_v4().to_string()),
                expires_at_ms: Set(None),
                plugin_id: Set(plugin.into()),
                collection: Set("default".into()),
                scope_key: Set("global".into()),
                record_key: Set(key.into()),
                value_json: Set(value.into()),
                value_version: Set(1),
                created_at_ms: Set(1000),
                updated_at: Set(crate::clock::store_time(
                    chrono::DateTime::from_timestamp_millis(1000).unwrap(),
                )),
                ..Default::default()
            })
            .exec(db.orm())
            .await
            .unwrap();
        }

        delete_plugin_kv(
            &db,
            &DeletePluginKvRequest {
                plugin_id: "alpha".into(),
                collection: "default".into(),
                scope_key: "global".into(),
                key: "k1".into(),
            },
            "owner",
        )
        .await
        .unwrap();

        let remaining = get_plugin_kv(&db, 100).await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .iter()
                .all(|r| !(r.plugin_id == "alpha" && r.key == "k1"))
        );

        let cleared = clear_plugin_kv(
            &db,
            &ClearPluginKvRequest {
                plugin_id: "alpha".into(),
                confirm: true,
            },
            "owner",
        )
        .await
        .unwrap();
        assert_eq!(cleared.deleted_count, 1);

        let after_clear = get_plugin_kv(&db, 100).await.unwrap();
        assert_eq!(after_clear.len(), 1);
        assert_eq!(after_clear[0].plugin_id, "beta");

        let created = upsert_plugin_kv(
            &db,
            &UpsertPluginKvRequest {
                plugin_id: "alpha".into(),
                collection: "default".into(),
                scope_key: "global".into(),
                key: "k3".into(),
                value: r#"{"score":42}"#.into(),
            },
            "owner",
        )
        .await
        .unwrap();
        assert_eq!(created.value, r#"{"score":42}"#);

        let updated = upsert_plugin_kv(
            &db,
            &UpsertPluginKvRequest {
                plugin_id: "alpha".into(),
                collection: "default".into(),
                scope_key: "global".into(),
                key: "k3".into(),
                value: r#"{"score":99}"#.into(),
            },
            "owner",
        )
        .await
        .unwrap();
        assert_eq!(updated.value, r#"{"score":99}"#);

        assert!(
            upsert_plugin_kv(
                &db,
                &UpsertPluginKvRequest {
                    plugin_id: "alpha".into(),
                    collection: "default".into(),
                    scope_key: "global".into(),
                    key: "bad".into(),
                    value: "{broken".into(),
                },
                "owner",
            )
            .await
            .is_err()
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn purge_uninstalled_plugin_separates_config_and_data_cleanly() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("alpha", "1.0.0", &serde_json::json!({"token": "abc"}))
            .await
            .unwrap();
        upsert_plugin_kv(
            &db,
            &UpsertPluginKvRequest {
                plugin_id: "alpha".into(),
                collection: "prefs".into(),
                scope_key: "global".into(),
                key: "score".into(),
                value: "42".into(),
            },
            "owner",
        )
        .await
        .unwrap();
        crate::entity::runtime_secrets::Entity::insert(
            crate::entity::runtime_secrets::ActiveModel {
                key: Set("plugin.alpha.config.api_key".into()),
                value: Set(b"secret-val".to_vec()),
                owner_plugin_id: Set(Some("alpha".into())),
                revision: Set(1),
                created_at_ms: Set(1),
                updated_at: Set(crate::clock::store_time(crate::clock::db_now())),
            },
        )
        .exec(db.orm())
        .await
        .unwrap();

        // 仅清理数据：KV 清空，配置与密钥保留。
        let data_only = db
            .purge_uninstalled_plugin("alpha", false, true, "system:test")
            .await
            .unwrap();
        assert!(!data_only.config_purged);
        assert_eq!(data_only.kv_deleted, 1);
        assert!(get_plugin_kv(&db, 10).await.unwrap().is_empty());
        assert!(
            plugins::Entity::find_by_id("alpha".to_owned())
                .one(db.orm())
                .await
                .unwrap()
                .is_some()
        );

        // 再清理配置：移除 nuono_plugins 行与插件归属密钥。
        let cfg_only = db
            .purge_uninstalled_plugin("alpha", true, false, "system:test")
            .await
            .unwrap();
        assert!(cfg_only.config_purged);
        assert_eq!(cfg_only.secrets_deleted, 1);
        assert!(
            plugins::Entity::find_by_id("alpha".to_owned())
                .one(db.orm())
                .await
                .unwrap()
                .is_none()
        );

        db.shutdown().await.unwrap();
    }
}
