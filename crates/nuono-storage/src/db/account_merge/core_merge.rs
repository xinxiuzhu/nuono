//! 核心业务表与插件声明数据的合并预检快照及事务内迁移实现。

use super::{
    guard::{ParticipantTransaction, digest, rejected},
    participants::{
        CoreAssistantNotificationsParticipant, CoreConversationsParticipant,
        CoreEntitlementsParticipant, CorePlatformIdentitiesParticipant, CorePluginKvParticipant,
        reference_count,
    },
};
use crate::{
    entity::{account_assistant, plugin_overrides, users},
    error::Result,
};
use nuono_app::{account_merge::*, plugin_manifest::AccountMergePolicy};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
    Statement,
    sea_query::{Expr, ExprTrait},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn scope_filter(
    column: &str,
    source: i64,
    target: i64,
) -> (String, Vec<sea_orm::Value>) {
    let prefix = format!("account-chat:v1:{}:", "_".repeat(64));
    (
        format!(
            "(\"{column}\" LIKE $1 OR \"{column}\" LIKE $2 OR \"{column}\" LIKE $3 OR \"{column}\" LIKE $4)"
        ),
        vec![
            format!("{prefix}{source}").into(),
            format!("{prefix}{source}:%").into(),
            format!("{prefix}{target}").into(),
            format!("{prefix}{target}:%").into(),
        ],
    )
}
pub(super) fn moved_scope(scope: &str, source: i64, target: i64) -> Option<String> {
    if nuono_app::agent::account_chat_owner(scope) != Some(source) {
        return None;
    }
    let tail = scope.strip_prefix(nuono_app::agent::ACCOUNT_CHAT_PREFIX)?;
    let (namespace, rest) = tail.split_once(':')?;
    let suffix = rest
        .split_once(':')
        .map(|(_, tail)| format!(":{tail}"))
        .unwrap_or_default();
    Some(format!(
        "{}{namespace}:{target}{suffix}",
        nuono_app::agent::ACCOUNT_CHAT_PREFIX
    ))
}
pub(crate) async fn snapshot_declared(
    tx: &DatabaseTransaction,
    schema: &crate::portable::Schema,
    table: &str,
    filter: &str,
    values: Vec<sea_orm::Value>,
) -> Result<Value> {
    let declaration = schema
        .tables
        .get(table)
        .ok_or_else(|| rejected(format!("合并表未登记：{table}")))?;
    let projection = declaration
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            if column.kind == crate::portable::LogicalType::Binary {
                if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
                    format!("encode(\"{}\", 'hex') AS c{index}", column.name)
                } else {
                    format!(
                        "CASE WHEN \"{0}\" IS NULL THEN NULL ELSE hex(\"{0}\") END AS c{index}",
                        column.name
                    )
                }
            } else {
                format!("CAST(\"{}\" AS TEXT) AS c{index}", column.name)
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let rows = tx
        .query_all_raw(Statement::from_sql_and_values(
            tx.get_database_backend(),
            format!("SELECT {projection} FROM \"{table}\" WHERE {filter}"),
            values,
        ))
        .await?;
    let mut cells = Vec::new();
    for row in rows {
        cells.push(
            (0..declaration.columns.len())
                .map(|index| row.try_get::<Option<String>>("", &format!("c{index}")))
                .collect::<std::result::Result<Vec<_>, _>>()?,
        );
    }
    cells.sort();
    Ok(json!({"rows":cells.len().to_string(),"fingerprint":digest(&serde_json::to_vec(&cells)?)}))
}
/// 校验框架内所有指向 `nuono_users` 的外键是否都有显式的归属迁移策略；若新增模块未声明合并策略则默认拒绝（fail-closed）。
pub(super) async fn verify_core_account_coverage(
    tx: &DatabaseTransaction,
    source: i64,
    schema: &crate::portable::Schema,
) -> Result<()> {
    let mut references = Vec::<(String, String)>::new();
    if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
        let rows=tx.query_all_raw(Statement::from_string(tx.get_database_backend(),"SELECT tc.table_name,kcu.column_name FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON tc.constraint_name=kcu.constraint_name AND tc.constraint_schema=kcu.constraint_schema JOIN information_schema.constraint_column_usage ccu ON ccu.constraint_name=tc.constraint_name AND ccu.constraint_schema=tc.constraint_schema WHERE tc.constraint_type='FOREIGN KEY' AND tc.table_schema='public' AND ccu.table_name='nuono_users' ORDER BY tc.table_name,kcu.column_name")).await?;
        for row in rows {
            references.push((
                row.try_get("", "table_name")?,
                row.try_get("", "column_name")?,
            ));
        }
    } else {
        for table in schema.tables.keys() {
            for row in tx
                .query_all_raw(Statement::from_string(
                    tx.get_database_backend(),
                    format!("PRAGMA foreign_key_list(\"{table}\")"),
                ))
                .await?
            {
                if row.try_get::<String>("", "table")? == "nuono_users" {
                    references.push((table.clone(), row.try_get("", "from")?));
                }
            }
        }
    }
    for (table, column) in references {
        if !table.starts_with("nuono_") {
            continue;
        }
        let handled = matches!(
            (table.as_str(), column.as_str()),
            ("nuono_users", "merged_into_user_id")
                | ("nuono_platform_identities", "user_id")
                | ("nuono_plugin_overrides", "user_id")
                | ("nuono_plugin_scope_targets", "user_id")
                | ("nuono_plugin_subscriptions", "owner_user_id")
                | ("nuono_group_authorizations", "user_id" | "issuer_user_id")
                | ("nuono_ai_personas", "owner_user_id")
                | (
                    "nuono_account_assistant" | "nuono_assistant_turns" | "nuono_notifications",
                    "user_id"
                )
                | ("nuono_sessions", "user_id")
                | (
                    "nuono_account_challenges",
                    "requester_user_id" | "subject_user_id"
                )
                | (
                    "nuono_account_merge_jobs",
                    "source_user_id" | "target_user_id"
                )
                | ("nuono_conversations", "owner_user_id")
                | ("nuono_messages", "sender_user_id")
                | ("nuono_ai_runs", "user_id")
                | ("nuono_audit_events", "actor_user_id" | "subject_user_id")
        );
        if !handled && reference_count(tx, &table, &column, source).await? > 0 {
            return Err(rejected(format!(
                "框架模块 {table}.{column} 尚未声明安全的账号合并处理"
            )));
        }
    }
    Ok(())
}

pub(super) async fn merge_plan(
    tx: &DatabaseTransaction,
    context: &AccountMergeContext,
    source: &users::orm::Model,
    target: &users::orm::Model,
) -> Result<Value> {
    if tx.get_database_backend() == sea_orm::DbBackend::Postgres {
        tx.query_all_raw(Statement::from_string(
            tx.get_database_backend(),
            "SELECT plugin_id FROM nuono_plugins ORDER BY plugin_id FOR UPDATE",
        ))
        .await?;
    }
    let ai_installed = crate::db::migrations::is_ai_module_installed(tx).await?;
    let modules = if ai_installed {
        vec!["ai".to_string()]
    } else {
        Vec::new()
    };
    let schema = crate::portable::Schema::framework_with_modules(&modules, vec![])?;
    verify_core_account_coverage(tx, source.id, &schema).await?;
    let mut core = BTreeMap::new();
    core.insert(
        "nuono_users".to_owned(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_users",
            "id IN ($1,$2)",
            vec![source.id.into(), target.id.into()],
        )
        .await?,
    );
    for table in [
        "nuono_platform_identities",
        "nuono_plugin_overrides",
        "nuono_plugin_scope_targets",
        "nuono_group_authorizations",
        "nuono_notifications",
    ] {
        core.insert(
            table.to_owned(),
            snapshot_declared(
                tx,
                &schema,
                table,
                "user_id IN ($1,$2)",
                vec![source.id.into(), target.id.into()],
            )
            .await?,
        );
    }
    core.insert(
        "nuono_plugin_subscriptions".to_owned(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_plugin_subscriptions",
            "owner_user_id IN ($1,$2)",
            vec![source.id.into(), target.id.into()],
        )
        .await?,
    );
    {
        let (scope_sql, mut values) = scope_filter("native_chat_id", source.id, target.id);
        values.push(source.id.into());
        values.push(target.id.into());
        core.insert(
            "nuono_conversations".to_owned(),
            snapshot_declared(
                tx,
                &schema,
                "nuono_conversations",
                &format!("owner_user_id IN ($5,$6) OR {scope_sql}"),
                values,
            )
            .await?,
        );
    }
    core.insert(
        "nuono_messages".to_owned(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_messages",
            "sender_user_id IN ($1,$2)",
            vec![source.id.into(), target.id.into()],
        )
        .await?,
    );
    core.insert(
        "nuono_ai_runs".to_owned(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_ai_runs",
            "user_id IN ($1,$2)",
            vec![source.id.into(), target.id.into()],
        )
        .await?,
    );
    core.insert(
        "nuono_entitlements".to_owned(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_entitlements",
            "subject_type = 'user' AND subject_id IN ($1,$2)",
            vec![source.id.into(), target.id.into()],
        )
        .await?,
    );
    if ai_installed {
        for table in ["nuono_account_assistant", "nuono_assistant_turns"] {
            core.insert(
                table.to_owned(),
                snapshot_declared(
                    tx,
                    &schema,
                    table,
                    "user_id IN ($1,$2)",
                    vec![source.id.into(), target.id.into()],
                )
                .await?,
            );
        }
        core.insert(
            "nuono_ai_personas".to_owned(),
            snapshot_declared(
                tx,
                &schema,
                "nuono_ai_personas",
                "owner_user_id IN ($1,$2)",
                vec![source.id.into(), target.id.into()],
            )
            .await?,
        );
        for (table, column) in [
            ("nuono_agent_memories", "scope_key"),
            ("nuono_agent_memory_graphs", "scope_key"),
            ("nuono_agent_persona_evolutions", "scope_key"),
            ("nuono_companion_memory_sources", "scope_key"),
        ] {
            let (filter, values) = scope_filter(column, source.id, target.id);
            core.insert(
                table.into(),
                snapshot_declared(tx, &schema, table, &filter, values).await?,
            );
        }
        let busy=tx.query_one_raw(Statement::from_sql_and_values(tx.get_database_backend(),"SELECT COUNT(*) AS n FROM nuono_assistant_turns WHERE user_id IN ($1,$2) AND (status='running' OR delivery='pending')",[source.id.into(),target.id.into()])).await?.ok_or_else(||rejected("无法读取正在进行的对话"))?.try_get::<i64>("","n")?;
        if busy > 0 {
            return Err(rejected(
                "请等待两个账号正在进行的对话和消息发送结束后再合并",
            ));
        }
        // 历史记录中的操作者 ID 与检查点内容保持不变，仅将私聊清理作用域（session_id）迁移到目标账号；
        // 任何尚未结束或待审批的可恢复 Agent 任务必须在合并前完成或取消。
        for table in [
            "nuono_ai_context_messages",
            "nuono_agent_runs",
            "nuono_agent_session_summaries",
            "nuono_agent_tool_approvals",
            "nuono_agent_tool_receipts",
        ] {
            let (filter, values) = scope_filter("session_id", source.id, target.id);
            core.insert(
                table.into(),
                snapshot_declared(tx, &schema, table, &filter, values.clone()).await?,
            );
            let active = match table {
                "nuono_agent_runs" => {
                    Some("status IN ('queued','running','waiting_approval','waiting_children')")
                }
                "nuono_agent_tool_approvals" => {
                    Some("status IN ('pending','approved','executing')")
                }
                _ => None,
            };
            if let Some(active) = active {
                let count = tx
                    .query_one_raw(Statement::from_sql_and_values(
                        tx.get_database_backend(),
                        format!("SELECT COUNT(*) AS n FROM {table} WHERE ({filter}) AND {active}"),
                        values,
                    ))
                    .await?
                    .ok_or_else(|| rejected("无法核对私人任务状态"))?
                    .try_get::<i64>("", "n")?;
                if count > 0 {
                    return Err(rejected(
                        "请先完成或取消两个账号尚未结束的私人 Agent 任务及审批",
                    ));
                }
            }
        }
    }
    core.insert(
        "nuono_plugin_kv".into(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_plugin_kv",
            "scope_key IN ($1,$2) AND (expires_at_ms IS NULL OR expires_at_ms>$3)",
            vec![
                format!("account:{}", source.id).into(),
                format!("account:{}", target.id).into(),
                crate::clock::db_now().timestamp_millis().into(),
            ],
        )
        .await?,
    );
    let mut configuration_conflicts = Vec::new();
    for old in plugin_overrides::Entity::find()
        .filter(plugin_overrides::Column::UserId.eq(source.id))
        .all(tx)
        .await?
    {
        if let Some(retained) = plugin_overrides::Entity::find()
            .filter(plugin_overrides::Column::UserId.eq(target.id))
            .filter(plugin_overrides::Column::PluginId.eq(&old.plugin_id))
            .one(tx)
            .await?
        {
            let mut fields = Vec::new();
            for (kind, a, b) in [
                (
                    "configuration",
                    &old.config_patch_json,
                    &retained.config_patch_json,
                ),
                (
                    "services",
                    &old.service_patch_json,
                    &retained.service_patch_json,
                ),
            ] {
                let old: Value = serde_json::from_str(a)?;
                let new: Value = serde_json::from_str(b)?;
                for (key, value) in old
                    .as_object()
                    .ok_or_else(|| rejected("个人配置不是对象"))?
                {
                    if new.get(key).is_some_and(|v| v != value) {
                        fields.push(format!("{kind}.{key}"));
                    }
                }
            }
            if old.enabled.is_some()
                && retained.enabled.is_some()
                && old.enabled != retained.enabled
            {
                fields.push("enabled".into());
            }
            if !fields.is_empty() {
                configuration_conflicts.push(
                    json!({"plugin_id":old.plugin_id,"fields":fields,"resolution":"keep_target"}),
                );
            }
        }
    }
    core.insert(
        "account_avatar".into(),
        snapshot_declared(
            tx,
            &schema,
            "nuono_global_configs",
            "key IN ($1,$2)",
            vec![
                format!("admin_profile:{}", source.id).into(),
                format!("admin_profile:{}", target.id).into(),
            ],
        )
        .await?,
    );
    let mut plugins = serde_json::Map::new();
    for plugin in crate::portable::registered_plugins(tx).await? {
        let mut affected = false;
        for reference in &plugin.manifest.account_references {
            if reference_count(tx, &reference.table, &reference.column, source.id).await? > 0 {
                if reference.merge_policy == AccountMergePolicy::Reject {
                    return Err(rejected(format!(
                        "插件 {} 的 {} 暂不支持账号合并",
                        plugin.plugin_id, reference.table
                    )));
                }
                affected = true;
            }
        }
        let kv = tx
            .query_one_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "SELECT COUNT(*) AS n FROM nuono_plugin_kv WHERE plugin_id=$1 AND scope_key=$2 AND (expires_at_ms IS NULL OR expires_at_ms>$3)",
                [
                    plugin.plugin_id.clone().into(),
                    format!("account:{}", source.id).into(),
                    crate::clock::db_now().timestamp_millis().into(),
                ],
            ))
            .await?
            .ok_or_else(|| rejected("无法读取插件账号状态"))?
            .try_get::<i64>("", "n")?;
        if !affected && kv == 0 {
            continue;
        }
        let participant = account_merge_participant(&plugin.plugin_id)?
            .filter(|_| plugin.installed)
            .ok_or_else(|| {
                rejected(format!(
                    "插件 {} 存有账号数据，须安装支持合并的插件版本",
                    plugin.plugin_id
                ))
            })?;
        if plugin.manifest.merge_participant_version != Some(participant.version()) {
            return Err(rejected(format!(
                "插件 {} 合并实现与登记版本不一致",
                plugin.plugin_id
            )));
        }
        let port = ParticipantTransaction {
            tx,
            tables: crate::portable::manifest_tables(&plugin.manifest)?,
            plugin_id: plugin.plugin_id.clone(),
            source: context.source_user_id,
            target: context.target_user_id,
        };
        let plan = participant.preflight(context, &port).await?;
        nuono_domain::scalar::parse_json(&plan.to_string())?;
        let mut snapshots = BTreeMap::new();
        if !port.tables.is_empty() {
            let schema = crate::portable::Schema::new(vec![crate::portable::Migration {
                name: plugin.plugin_id.clone(),
                postgres_sql: plugin.manifest.postgres_schema.clone(),
                sqlite_sql: plugin.manifest.sqlite_schema.clone(),
            }])?;
            for table in &port.tables {
                let predicates = plugin
                    .manifest
                    .account_references
                    .iter()
                    .filter(|reference| &reference.table == table)
                    .map(|reference| format!("\"{}\" IN ($1,$2)", reference.column))
                    .collect::<Vec<_>>();
                if !predicates.is_empty() {
                    snapshots.insert(
                        table.clone(),
                        snapshot_declared(
                            tx,
                            &schema,
                            table,
                            &predicates.join(" OR "),
                            vec![source.id.into(), target.id.into()],
                        )
                        .await?,
                    );
                }
            }
        }
        plugins.insert(plugin.plugin_id,json!({"storage_version":plugin.version.map(|version|version.to_string()),"participant_version":participant.version().to_string(),"code_version":plugin.code_version,"snapshots":snapshots,"plan":plan}));
    }
    // 没有登记存储声明的插件账号状态不得在预检中被静默忽略。
    let unregistered=tx.query_one_raw(Statement::from_sql_and_values(tx.get_database_backend(),"SELECT COUNT(*) AS n FROM nuono_plugin_kv k WHERE k.scope_key=$1 AND (k.expires_at_ms IS NULL OR k.expires_at_ms>$2) AND NOT EXISTS (SELECT 1 FROM nuono_plugins r WHERE r.plugin_id=k.plugin_id AND r.table_prefix IS NOT NULL)",[format!("account:{}",source.id).into(),crate::clock::db_now().timestamp_millis().into()])).await?.ok_or_else(||rejected("无法核对插件登记"))?.try_get::<i64>("","n")?;
    if unregistered > 0 {
        return Err(rejected("存在未登记的插件账号状态，无法确认合并边界"));
    }
    Ok(
        json!({"format":"1","source_revision":source.revision.to_string(),"target_revision":target.revision.to_string(),"source_auth_epoch":source.auth_epoch.to_string(),"target_auth_epoch":target.auth_epoch.to_string(),"core":core,"plugins":plugins,"configuration_conflicts":configuration_conflicts,"rules":{"profile":"keep_target","roles":"keep_target","personal_configuration":"target_explicit_fields_win","groups":"unchanged","authorizations":"preserve_sources","history":"preserve_tombstones","agent_execution_history":"move_cleanup_scope_keep_actor","sessions":"revoke_both"}}),
    )
}
fn overlay(source: &str, target: &str) -> Result<String> {
    let source = nuono_domain::scalar::parse_json(source)?;
    let target = nuono_domain::scalar::parse_json(target)?;
    let mut combined = source
        .as_object()
        .ok_or_else(|| rejected("个人配置不是对象"))?
        .clone();
    for (key, value) in target
        .as_object()
        .ok_or_else(|| rejected("个人配置不是对象"))?
    {
        combined.insert(key.clone(), value.clone());
    }
    Ok(Value::Object(combined).to_string())
}
pub(super) async fn move_scope_column(
    tx: &DatabaseTransaction,
    table: &str,
    column: &str,
    source: i64,
    target: i64,
) -> Result<()> {
    let (filter, values) = scope_filter(column, source, source);
    let rows = tx
        .query_all_raw(Statement::from_sql_and_values(
            tx.get_database_backend(),
            format!("SELECT DISTINCT \"{column}\" AS scope FROM \"{table}\" WHERE {filter}"),
            values,
        ))
        .await?;
    for row in rows {
        let old: String = row.try_get("", "scope")?;
        if let Some(new) = moved_scope(&old, source, target) {
            tx.execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                format!("UPDATE \"{table}\" SET \"{column}\"=$2 WHERE \"{column}\"=$1"),
                [old.into(), new.into()],
            ))
            .await?;
        }
    }
    Ok(())
}
pub(super) async fn merge_core(
    tx: &DatabaseTransaction,
    context: &AccountMergeContext,
) -> Result<()> {
    let source = context.source_user_id;
    let target = context.target_user_id;
    CorePlatformIdentitiesParticipant
        .merge_in_tx(tx, source, target)
        .await?;
    CoreConversationsParticipant
        .merge_in_tx(tx, source, target)
        .await?;
    CoreEntitlementsParticipant
        .merge_in_tx(tx, source, target)
        .await?;
    CoreAssistantNotificationsParticipant {
        operation_id: context.operation_id.clone(),
    }
    .merge_in_tx(tx, source, target)
    .await?;
    Ok(())
}

pub(super) async fn merge_plugin_overrides(
    tx: &DatabaseTransaction,
    source: i64,
    target: i64,
    now: i64,
) -> Result<u64> {
    let mut moved = 0_u64;
    for patch in plugin_overrides::Entity::find()
        .filter(plugin_overrides::Column::UserId.eq(source))
        .order_by_asc(plugin_overrides::Column::Id)
        .all(tx)
        .await?
    {
        moved += 1;
        if let Some(retained) = plugin_overrides::Entity::find()
            .filter(plugin_overrides::Column::UserId.eq(target))
            .filter(plugin_overrides::Column::PluginId.eq(&patch.plugin_id))
            .one(tx)
            .await?
        {
            plugin_overrides::Entity::update_many()
                .col_expr(
                    plugin_overrides::Column::ConfigPatchJson,
                    Expr::value(overlay(
                        &patch.config_patch_json,
                        &retained.config_patch_json,
                    )?),
                )
                .col_expr(
                    plugin_overrides::Column::ServicePatchJson,
                    Expr::value(overlay(
                        &patch.service_patch_json,
                        &retained.service_patch_json,
                    )?),
                )
                .col_expr(
                    plugin_overrides::Column::Enabled,
                    Expr::value(retained.enabled.or(patch.enabled)),
                )
                .col_expr(
                    plugin_overrides::Column::Revision,
                    Expr::col(plugin_overrides::Column::Revision).add(1),
                )
                .col_expr(plugin_overrides::Column::UpdatedAtMs, Expr::value(now))
                .filter(plugin_overrides::Column::Id.eq(retained.id))
                .exec(tx)
                .await?;
            plugin_overrides::Entity::delete_by_id(patch.id)
                .exec(tx)
                .await?;
        } else {
            plugin_overrides::Entity::update_many()
                .col_expr(plugin_overrides::Column::UserId, Expr::value(target))
                .col_expr(
                    plugin_overrides::Column::Revision,
                    Expr::col(plugin_overrides::Column::Revision).add(1),
                )
                .col_expr(plugin_overrides::Column::UpdatedAtMs, Expr::value(now))
                .filter(plugin_overrides::Column::Id.eq(patch.id))
                .exec(tx)
                .await?;
        }
    }
    Ok(moved)
}

pub(super) async fn merge_assistant_and_notifications(
    tx: &DatabaseTransaction,
    operation_id: &str,
    source: i64,
    target: i64,
) -> Result<u64> {
    let backend = tx.get_database_backend();
    // 核心账号资料保留目标账号的设置；源账号的登录凭据与个人资料在合并时显式清理释放。
    tx.execute_raw(Statement::from_sql_and_values(
        backend,
        "DELETE FROM nuono_global_configs WHERE key=$1",
        [format!("admin_profile:{source}").into()],
    ))
    .await?;
    let mut moved = 0_u64;
    let ai_installed = crate::db::migrations::is_ai_module_installed(tx).await?;
    if ai_installed {
        // 磁盘上的 UUID 资源文件保持原有不可变文件名不动，仅在数据库内变更归属账号。
        // 历史对话轮次保留原 ID，但给源账号的 request_key 加上合并命名空间前缀，防止与目标账号的旧幂等键冲突。
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "UPDATE nuono_assistant_turns SET request_key=$2 || request_key WHERE user_id=$1",
            [source.into(), format!("merged:{operation_id}:").into()],
        ))
        .await?;
        // 两个账号下同名的账号级共享记忆全部保留：目标账号维持原 memory_key，源账号冲突项重命名后并入。
        let (filter, values) = scope_filter("scope_key", source, source);
        let memories = tx
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "SELECT id,scope_key,memory_key,scope_type FROM nuono_agent_memories WHERE {filter}"
                ),
                values,
            ))
            .await?;
        for memory in memories {
            let old: String = memory.try_get("", "scope_key")?;
            if let Some(new) = moved_scope(&old, source, target) {
                let key: String = memory.try_get("", "memory_key")?;
                let kind: String = memory.try_get("", "scope_type")?;
                let collision=tx.query_one_raw(Statement::from_sql_and_values(backend,"SELECT id FROM nuono_agent_memories WHERE scope_key=$1 AND scope_type=$2 AND memory_key=$3",[new.clone().into(),kind.into(),key.into()])).await?.is_some();
                if collision {
                    let id: i64 = memory.try_get("", "id")?;
                    tx.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "UPDATE nuono_agent_memories SET memory_key=$2 WHERE id=$1",
                        [id.into(), format!("merged:{source}:memory:{id}").into()],
                    ))
                    .await?;
                }
            }
        }
        // 记忆图谱与会话滚动摘要均属于可重建的派生缓存，合并时直接清除；底层对话与记忆条目完整迁移。
        let (filter, values) = scope_filter("scope_key", source, target);
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            format!("DELETE FROM nuono_agent_memory_graphs WHERE {filter}"),
            values.clone(),
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            format!("DELETE FROM nuono_agent_persona_evolutions WHERE {filter}"),
            values,
        ))
        .await?;
        let (summary_filter, summary_values) = scope_filter("session_id", source, target);
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            format!("DELETE FROM nuono_agent_session_summaries WHERE {summary_filter}"),
            summary_values,
        ))
        .await?;
        for (table, column) in [
            ("nuono_ai_context_messages", "session_id"),
            ("nuono_assistant_turns", "scope_key"),
            ("nuono_agent_memories", "scope_key"),
            ("nuono_companion_memory_sources", "scope_key"),
            ("nuono_agent_runs", "session_id"),
            ("nuono_agent_tool_approvals", "session_id"),
            ("nuono_agent_tool_receipts", "session_id"),
        ] {
            move_scope_column(tx, table, column, source, target).await?;
        }
        moved += tx
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_ai_personas SET owner_user_id=$2 WHERE owner_user_id=$1",
                [source.into(), target.into()],
            ))
            .await?
            .rows_affected();
        moved += tx
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_assistant_turns SET user_id=$2 WHERE user_id=$1",
                [source.into(), target.into()],
            ))
            .await?
            .rows_affected();
        merge_assistant(tx, source, target).await?;
    }
    moved += tx
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "UPDATE nuono_notifications SET user_id=$2 WHERE user_id=$1",
            [source.into(), target.into()],
        ))
        .await?
        .rows_affected();
    Ok(moved)
}

/// 合并群配置委派授权：同一群、同一授权范围与来源键发生冲突时，保留有效态且到期时间更晚（`NULL` 永久优先）的一条并删除重复项；
/// 不同 `source_key` 的独立历史授权记录全部随目标账号保留。
pub(super) async fn merge_group_authorizations(
    tx: &DatabaseTransaction,
    source: i64,
    target: i64,
    now: i64,
) -> Result<(u64, u64)> {
    let backend = tx.get_database_backend();
    let rows = tx
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT id, group_id, capability, scope_kind, plugin_id, source_key, valid_from_ms, expires_at_ms, revoked_at_ms \
             FROM nuono_group_authorizations WHERE user_id=$1 ORDER BY id ASC",
            [source.into()],
        ))
        .await?;
    let mut migrated = 0_u64;
    let mut deduplicated = 0_u64;
    for row in rows {
        let old_id: i64 = row.try_get("", "id")?;
        let group_id: i64 = row.try_get("", "group_id")?;
        let capability: String = row.try_get("", "capability")?;
        let scope_kind: String = row.try_get("", "scope_kind")?;
        let plugin_id: Option<String> = row.try_get("", "plugin_id")?;
        let source_key: String = row.try_get("", "source_key")?;
        let old_valid_from: i64 = row.try_get("", "valid_from_ms")?;
        let old_expires: Option<i64> = row.try_get("", "expires_at_ms")?;
        let old_revoked: Option<i64> = row.try_get("", "revoked_at_ms")?;

        let existing = if let Some(pid) = &plugin_id {
            tx.query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT id, valid_from_ms, expires_at_ms, revoked_at_ms \
                 FROM nuono_group_authorizations \
                 WHERE user_id=$1 AND group_id=$2 AND capability=$3 AND scope_kind=$4 AND plugin_id=$5 AND source_key=$6 \
                 ORDER BY CASE WHEN revoked_at_ms IS NULL THEN 0 ELSE 1 END, id ASC LIMIT 1",
                [
                    target.into(),
                    group_id.into(),
                    capability.into(),
                    scope_kind.into(),
                    pid.clone().into(),
                    source_key.into(),
                ],
            ))
            .await?
        } else {
            tx.query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT id, valid_from_ms, expires_at_ms, revoked_at_ms \
                 FROM nuono_group_authorizations \
                 WHERE user_id=$1 AND group_id=$2 AND capability=$3 AND scope_kind=$4 AND plugin_id IS NULL AND source_key=$5 \
                 ORDER BY CASE WHEN revoked_at_ms IS NULL THEN 0 ELSE 1 END, id ASC LIMIT 1",
                [
                    target.into(),
                    group_id.into(),
                    capability.into(),
                    scope_kind.into(),
                    source_key.into(),
                ],
            ))
            .await?
        };

        let Some(retained) = existing else {
            tx.execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_group_authorizations SET user_id=$2,revision=revision+1,updated_at_ms=$3 WHERE id=$1",
                [old_id.into(), target.into(), now.into()],
            ))
            .await?;
            migrated += 1;
            continue;
        };

        let retained_id: i64 = retained.try_get("", "id")?;
        let retained_valid_from: i64 = retained.try_get("", "valid_from_ms")?;
        let retained_expires: Option<i64> = retained.try_get("", "expires_at_ms")?;
        let retained_revoked: Option<i64> = retained.try_get("", "revoked_at_ms")?;

        let (winner_valid_from, winner_expires, winner_revoked) =
            match (retained_revoked.is_none(), old_revoked.is_none()) {
                (true, true) => {
                    let starts = std::cmp::min(retained_valid_from, old_valid_from);
                    let expires = match (retained_expires, old_expires) {
                        (None, _) | (_, None) => None,
                        (Some(a), Some(b)) => Some(std::cmp::max(a, b)),
                    };
                    (starts, expires, None)
                }
                (true, false) => (retained_valid_from, retained_expires, None),
                (false, true) => (old_valid_from, old_expires, None),
                (false, false) => (retained_valid_from, retained_expires, retained_revoked),
            };
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "UPDATE nuono_group_authorizations \
             SET valid_from_ms=$2, expires_at_ms=$3, revoked_at_ms=$4, revision=revision+1, updated_at_ms=$5 \
             WHERE id=$1",
            [
                retained_id.into(),
                winner_valid_from.into(),
                winner_expires.into(),
                winner_revoked.into(),
                now.into(),
            ],
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_group_authorizations WHERE id=$1",
            [old_id.into()],
        ))
        .await?;
        deduplicated += 1;
    }
    Ok((migrated, deduplicated))
}

/// 合并个人维度功能权益：同一 `(feature_key, source)` 冲突时保留有效态、较早生效时间及更长（或永久）有效期。
pub(super) async fn merge_user_entitlements(
    tx: &DatabaseTransaction,
    source: i64,
    target: i64,
    now: i64,
) -> Result<(u64, u64)> {
    use crate::entity::entitlements;
    let mut migrated = 0_u64;
    let mut deduplicated = 0_u64;
    let source_rows = entitlements::Entity::find()
        .filter(entitlements::Column::SubjectType.eq("user"))
        .filter(entitlements::Column::SubjectId.eq(source))
        .all(tx)
        .await?;
    for old in source_rows {
        let existing = entitlements::Entity::find()
            .filter(entitlements::Column::SubjectType.eq("user"))
            .filter(entitlements::Column::SubjectId.eq(target))
            .filter(entitlements::Column::FeatureKey.eq(&old.feature_key))
            .filter(entitlements::Column::Source.eq(&old.source))
            .one(tx)
            .await?;
        let Some(retained) = existing else {
            entitlements::Entity::update_many()
                .col_expr(entitlements::Column::SubjectId, Expr::value(target))
                .col_expr(entitlements::Column::UpdatedAtMs, Expr::value(now))
                .filter(entitlements::Column::Id.eq(old.id))
                .exec(tx)
                .await?;
            migrated += 1;
            continue;
        };
        let (status, starts_at_ms, expires_at_ms, source_ref, limits_json) =
            match (retained.status.as_str(), old.status.as_str()) {
                ("active", "active") => {
                    let starts = std::cmp::min(retained.starts_at_ms, old.starts_at_ms);
                    let (expires, ref_winner) = match (retained.expires_at_ms, old.expires_at_ms) {
                        (None, _) => (None, retained.source_ref.or(old.source_ref)),
                        (_, None) => (None, old.source_ref.or(retained.source_ref)),
                        (Some(a), Some(b)) if b > a => {
                            (Some(b), old.source_ref.or(retained.source_ref))
                        }
                        (Some(a), _) => (Some(a), retained.source_ref.or(old.source_ref)),
                    };
                    let limits = merge_entitlement_limits(&retained.limits_json, &old.limits_json)?;
                    ("active".to_owned(), starts, expires, ref_winner, limits)
                }
                ("active", _) => (
                    retained.status,
                    retained.starts_at_ms,
                    retained.expires_at_ms,
                    retained.source_ref,
                    retained.limits_json,
                ),
                (_, "active") => (
                    old.status,
                    old.starts_at_ms,
                    old.expires_at_ms,
                    old.source_ref,
                    old.limits_json,
                ),
                _ => (
                    retained.status,
                    retained.starts_at_ms,
                    retained.expires_at_ms,
                    retained.source_ref,
                    retained.limits_json,
                ),
            };
        entitlements::Entity::update_many()
            .col_expr(entitlements::Column::Status, Expr::value(status))
            .col_expr(entitlements::Column::StartsAtMs, Expr::value(starts_at_ms))
            .col_expr(
                entitlements::Column::ExpiresAtMs,
                Expr::value(expires_at_ms),
            )
            .col_expr(entitlements::Column::SourceRef, Expr::value(source_ref))
            .col_expr(entitlements::Column::LimitsJson, Expr::value(limits_json))
            .col_expr(entitlements::Column::UpdatedAtMs, Expr::value(now))
            .filter(entitlements::Column::Id.eq(retained.id))
            .exec(tx)
            .await?;
        entitlements::Entity::delete_by_id(old.id).exec(tx).await?;
        deduplicated += 1;
    }
    Ok((migrated, deduplicated))
}

fn merge_entitlement_limits(retained_json: &str, old_json: &str) -> Result<String> {
    let mut merged = serde_json::from_str::<serde_json::Map<String, Value>>(retained_json)?;
    let old = serde_json::from_str::<serde_json::Map<String, Value>>(old_json)?;
    for (key, value) in old {
        match merged.get(&key) {
            Some(current) => {
                if let (Some(a), Some(b)) = (current.as_i64(), value.as_i64())
                    && b > a
                {
                    merged.insert(key, value);
                }
            }
            None => {
                merged.insert(key, value);
            }
        }
    }
    Ok(serde_json::to_string(&merged)?)
}
fn merge_context_epochs(
    source_json: &str,
    target_json: &str,
    source: i64,
    target: i64,
) -> Result<String> {
    let mut epochs: BTreeMap<String, i64> = serde_json::from_str(target_json)?;
    let source_epochs: BTreeMap<String, i64> = serde_json::from_str(source_json)?;
    for (scope, epoch) in source_epochs {
        let moved = moved_scope(&scope, source, target).unwrap_or(scope);
        epochs
            .entry(moved)
            .and_modify(|current| *current = std::cmp::max(*current, epoch))
            .or_insert(epoch);
    }
    Ok(serde_json::to_string(&epochs)?)
}
async fn merge_assistant(tx: &DatabaseTransaction, source: i64, target: i64) -> Result<()> {
    let Some(old) = account_assistant::Entity::find_by_id(source)
        .one(tx)
        .await?
    else {
        return Ok(());
    };
    let retained = account_assistant::Entity::find_by_id(target)
        .one(tx)
        .await?;
    if let Some(retained) = retained {
        let day = std::cmp::max(old.usage_day, retained.usage_day);
        let mut requests = BTreeSet::new();
        for record in [&old, &retained] {
            if record.usage_day == day {
                requests.extend(serde_json::from_str::<Vec<String>>(&record.request_ids)?);
            }
        }
        let context_epochs = merge_context_epochs(
            &old.context_epochs_json,
            &retained.context_epochs_json,
            source,
            target,
        )?;
        account_assistant::Entity::update_many()
            .col_expr(
                account_assistant::Column::ActiveCardId,
                Expr::value(retained.active_card_id.or(old.active_card_id)),
            )
            .col_expr(
                account_assistant::Column::GrantUntil,
                Expr::value(std::cmp::max(retained.grant_until, old.grant_until)),
            )
            .col_expr(
                account_assistant::Column::GrantDailyLimit,
                Expr::value(std::cmp::max(
                    retained.grant_daily_limit,
                    old.grant_daily_limit,
                )),
            )
            .col_expr(account_assistant::Column::UsageDay, Expr::value(day))
            .col_expr(
                account_assistant::Column::RequestIds,
                Expr::value(serde_json::to_string(&requests)?),
            )
            .col_expr(
                account_assistant::Column::ContextEpochsJson,
                Expr::value(context_epochs),
            )
            .filter(account_assistant::Column::UserId.eq(target))
            .exec(tx)
            .await?;
        account_assistant::Entity::delete_by_id(source)
            .exec(tx)
            .await?;
    } else {
        let context_epochs = merge_context_epochs(&old.context_epochs_json, "{}", source, target)?;
        account_assistant::Entity::update_many()
            .col_expr(account_assistant::Column::UserId, Expr::value(target))
            .col_expr(
                account_assistant::Column::ContextEpochsJson,
                Expr::value(context_epochs),
            )
            .filter(account_assistant::Column::UserId.eq(source))
            .exec(tx)
            .await?;
    }
    Ok(())
}

pub(super) async fn merge_plugin_state(
    tx: &DatabaseTransaction,
    source: i64,
    target: i64,
) -> Result<()> {
    CorePluginKvParticipant {
        strict_account_conflicts: true,
    }
    .merge_in_tx(tx, source, target)
    .await?;
    Ok(())
}

pub(super) async fn merge_plugin_kv_scope(
    tx: &DatabaseTransaction,
    source_scope: &str,
    target_scope: &str,
    strict_conflicts: bool,
) -> Result<(u64, u64)> {
    use crate::entity::plugin_kv as kv;
    let now_ms = crate::clock::db_now().timestamp_millis();
    // 已过期的临时票据与租约不包含有效的账号状态，合并前直接清理。
    kv::Entity::delete_many()
        .filter(kv::Column::ScopeKey.is_in([source_scope.to_owned(), target_scope.to_owned()]))
        .filter(kv::Column::ExpiresAtMs.lte(now_ms))
        .exec(tx)
        .await?;
    let rows = kv::Entity::find()
        .filter(kv::Column::ScopeKey.eq(source_scope))
        .all(tx)
        .await?;
    let mut migrated = 0_u64;
    let mut deduplicated = 0_u64;
    for row in rows {
        let destination = kv::Entity::find_by_id((
            row.plugin_id.clone(),
            row.collection.clone(),
            target_scope.to_owned(),
            row.record_key.clone(),
        ))
        .one(tx)
        .await?;
        if let Some(existing) = destination {
            let values_differ = existing.expires_at_ms != row.expires_at_ms
                || existing.value_version != row.value_version
                || serde_json::from_str::<Value>(&existing.value_json)?
                    != serde_json::from_str::<Value>(&row.value_json)?;
            if values_differ && strict_conflicts {
                return Err(rejected(format!(
                    "插件 {} 未解决账号状态冲突",
                    row.plugin_id
                )));
            }
            // 同名 record_key：当非严格模式且源记录更新时间严格更新时覆盖目标记录，否则默认保留目标记录。
            if values_differ && row.updated_at > existing.updated_at {
                kv::Entity::update_many()
                    .col_expr(kv::Column::ValueJson, Expr::value(row.value_json))
                    .col_expr(kv::Column::ValueVersion, Expr::value(row.value_version))
                    .col_expr(kv::Column::ExpiresAtMs, Expr::value(row.expires_at_ms))
                    .col_expr(kv::Column::Revision, Expr::col(kv::Column::Revision).add(1))
                    .col_expr(kv::Column::UpdatedAt, Expr::value(row.updated_at))
                    .filter(kv::Column::PluginId.eq(&row.plugin_id))
                    .filter(kv::Column::Collection.eq(&row.collection))
                    .filter(kv::Column::ScopeKey.eq(target_scope))
                    .filter(kv::Column::RecordKey.eq(&row.record_key))
                    .exec(tx)
                    .await?;
            }
            kv::Entity::delete_by_id((
                row.plugin_id,
                row.collection,
                row.scope_key,
                row.record_key,
            ))
            .exec(tx)
            .await?;
            deduplicated += 1;
        } else {
            kv::Entity::update_many()
                .col_expr(kv::Column::ScopeKey, Expr::value(target_scope))
                .col_expr(kv::Column::Revision, Expr::col(kv::Column::Revision).add(1))
                .col_expr(kv::Column::UpdatedAt, Expr::value(crate::clock::db_now()))
                .filter(kv::Column::PluginId.eq(row.plugin_id))
                .filter(kv::Column::Collection.eq(row.collection))
                .filter(kv::Column::RecordKey.eq(row.record_key))
                .filter(kv::Column::ScopeKey.eq(source_scope))
                .exec(tx)
                .await?;
            migrated += 1;
        }
    }
    Ok((migrated, deduplicated))
}
