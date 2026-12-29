//! 账号合并的凭证校验、挑战证明、SQL 白名单护栏与参与者受限事务封装。

use crate::{
    db::account_state::{challenges, token_hash},
    entity::users,
    error::{NuonoError, Result},
};
use nuono_app::account_merge::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter,
    QueryOrder, Set, Statement, sea_query::Expr,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(super) mod jobs {
    use sea_orm::entity::prelude::*;
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "nuono_account_merge_jobs")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub source_user_id: i64,
        pub target_user_id: i64,
        pub source_proof_id: Option<String>,
        pub target_proof_id: Option<String>,
        pub status: String,
        pub plan_json: String,
        pub failure_code: Option<String>,
        pub completed_at_ms: Option<i64>,
        pub revision: i64,
        pub created_at_ms: i64,
        pub updated_at_ms: i64,
    }
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

/// 源账号与目标账号的密码及两步验证码仅作为临时校验输入，绝不写入合并计划或审计日志。
pub struct MergeCredentials<'a> {
    pub source_username: &'a str,
    pub source_password: &'a str,
    pub source_second_factor: Option<&'a str>,
    pub target_password: &'a str,
    pub target_second_factor: Option<&'a str>,
}
#[derive(Clone, Debug, Serialize)]
pub struct AccountMergeView {
    pub id: String,
    pub source_user_id: String,
    pub target_user_id: String,
    pub status: String,
    pub revision: String,
    pub plan_digest: String,
    pub plan: Value,
    pub completed_at_ms: Option<String>,
}
impl From<jobs::Model> for AccountMergeView {
    fn from(job: jobs::Model) -> Self {
        Self {
            id: job.id,
            source_user_id: job.source_user_id.to_string(),
            target_user_id: job.target_user_id.to_string(),
            status: job.status,
            revision: job.revision.to_string(),
            plan_digest: digest(job.plan_json.as_bytes()),
            plan: serde_json::from_str(&job.plan_json).unwrap_or(Value::Null),
            completed_at_ms: job.completed_at_ms.map(|v| v.to_string()),
        }
    }
}
pub(super) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub(super) fn rejected(message: impl Into<String>) -> NuonoError {
    NuonoError::Conflict(message.into())
}

/// 插件合并参与方受限 SQL 校验：仅允许针对单张已登记表的简单 SELECT 或 DML 语句。
/// 刻意禁止子查询、JOIN、CTE、SQL 注释以及任意 SQL 函数调用。
pub(super) fn allowed_statement(
    statement: &Statement,
    tables: &BTreeSet<String>,
    write: bool,
) -> Result<()> {
    let sql = statement.sql.trim();
    if sql.contains(';')
        || sql.contains('\0')
        || sql.contains('"')
        || sql.contains('`')
        || sql.contains('\'')
        || sql.contains("--")
        || sql.contains("/*")
        || sql.contains('\\')
    {
        return Err(rejected("合并参与者 SQL 必须使用绑定参数与简单登记表语句"));
    }
    let tokens: Vec<_> = sql
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect();
    let upper: Vec<_> = tokens.iter().map(|s| s.to_ascii_uppercase()).collect();
    let first = upper.first().map(String::as_str).unwrap_or("");
    if (!write && first != "SELECT") || (write && !matches!(first, "UPDATE" | "DELETE" | "INSERT"))
    {
        return Err(rejected("合并参与者不允许此 SQL 操作"));
    }
    for prohibited in [
        "WITH",
        "JOIN",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "PRAGMA",
        "ATTACH",
        "DETACH",
        "COPY",
        "CALL",
        "DO",
        "INTO",
        "RETURNING",
        "CONFLICT",
        "CREATE",
        "ALTER",
        "DROP",
        "TRIGGER",
        "VACUUM",
    ] {
        if upper.iter().any(|t| t == prohibited) && !(prohibited == "INTO" && first == "INSERT") {
            return Err(rejected("合并参与者 SQL 超出受限事务能力"));
        }
    }
    if upper.iter().filter(|t| t.as_str() == "SELECT").count() > usize::from(first == "SELECT") {
        return Err(rejected("合并参与者不允许子查询"));
    }
    let at = match first {
        "SELECT" | "DELETE" => upper.iter().position(|s| s == "FROM").map(|i| i + 1),
        "UPDATE" => Some(1),
        "INSERT" => upper.iter().position(|s| s == "INTO").map(|i| i + 1),
        _ => None,
    }
    .ok_or_else(|| rejected("缺少合并表名"))?;
    let table = tokens.get(at).ok_or_else(|| rejected("缺少合并表名"))?;
    if !tables.contains(*table) {
        return Err(rejected("合并参与者只能访问自己登记的表"));
    }
    if upper.iter().filter(|t| t.as_str() == "FROM").count() > 1 || sql.contains('.') {
        return Err(rejected("合并参与者不允许跨表引用"));
    }
    // 拒绝任意 SQL 函数调用（防止调用带副作用的 PostgreSQL 内置函数）。
    static SQL_FUNCTION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("合并 SQL 函数正则应有效")
    });
    for item in SQL_FUNCTION_RE.captures_iter(sql) {
        let name = &item[1];
        if !matches!(
            name.to_ascii_uppercase().as_str(),
            "COUNT" | "IN" | "VALUES"
        ) && !(first == "INSERT" && name == *table)
        {
            return Err(rejected("合并参与者不允许 SQL 函数"));
        }
    }
    // 禁止在 SELECT/DELETE 的 FROM 子句中使用表别名或逗号连接多表，防止绕过单表访问边界。
    if matches!(first, "SELECT" | "DELETE") {
        let after = &upper[at + 1..];
        if after
            .first()
            .is_some_and(|v| !matches!(v.as_str(), "WHERE" | "ORDER" | "LIMIT" | "GROUP"))
        {
            return Err(rejected("合并参与者不允许表别名或多表查询"));
        }
        let from = sql
            .to_ascii_uppercase()
            .find("FROM")
            .ok_or_else(|| rejected("缺少FROM"))?;
        let end = sql[from + 4..].find(',').map(|p| p + from + 4);
        let clause = [" WHERE ", " ORDER ", " GROUP ", " LIMIT "]
            .iter()
            .filter_map(|v| sql.to_ascii_uppercase().find(v))
            .min()
            .unwrap_or(sql.len());
        if end.is_some_and(|v| v < clause) {
            return Err(rejected("合并参与者不允许多表查询"));
        }
    }
    Ok(())
}
pub(crate) struct ParticipantTransaction<'a> {
    pub(crate) tx: &'a DatabaseTransaction,
    pub(crate) tables: BTreeSet<String>,
    pub(crate) plugin_id: String,
    pub(crate) source: i64,
    pub(crate) target: i64,
}
#[async_trait::async_trait]
impl AccountMergeRead for ParticipantTransaction<'_> {
    fn backend(&self) -> sea_orm::DbBackend {
        self.tx.get_database_backend()
    }
    async fn account_state(&self, user_id: i64) -> Result<Vec<MergeStateRecord>> {
        self.require_account(user_id)?;
        let rows = crate::entity::plugin_kv::Entity::find()
            .filter(crate::entity::plugin_kv::Column::PluginId.eq(&self.plugin_id))
            .filter(crate::entity::plugin_kv::Column::ScopeKey.eq(format!("account:{user_id}")))
            .filter(crate::plugin_kv::live(
                crate::clock::db_now().timestamp_millis(),
            ))
            .order_by_asc(crate::entity::plugin_kv::Column::Collection)
            .order_by_asc(crate::entity::plugin_kv::Column::RecordKey)
            .all(self.tx)
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok(MergeStateRecord {
                    collection: row.collection,
                    key: row.record_key,
                    value_version: row.value_version,
                    value: serde_json::from_str(&row.value_json)?,
                })
            })
            .collect()
    }
    async fn query(&self, statement: Statement) -> Result<Vec<sea_orm::QueryResult>> {
        allowed_statement(&statement, &self.tables, false)?;
        Ok(self.tx.query_all_raw(statement).await?)
    }
}
#[async_trait::async_trait]
impl AccountMergeTransaction for ParticipantTransaction<'_> {
    async fn put_account_state(&self, user_id: i64, record: MergeStateRecord) -> Result<()> {
        self.require_account(user_id)?;
        let scope = nuono_app::plugin_data::PluginStateScope::account(user_id)?;
        nuono_app::plugin_data::PluginStateCollection::new(
            &self.plugin_id,
            &record.collection,
            scope,
        )?;
        if record.key.is_empty()
            || record.key.len() > 200
            || record.key.contains('\0')
            || record.value_version <= 0
        {
            return Err(rejected("插件账号状态键或版本无效"));
        }
        let value = serde_json::to_string(&record.value)?;
        nuono_domain::scalar::parse_json(&value)?;
        if value.len() > 65_536 {
            return Err(rejected("插件账号状态值过大"));
        }
        self.tx.execute_raw(Statement::from_sql_and_values(self.backend(),"INSERT INTO nuono_plugin_kv (plugin_id,collection,scope_key,record_key,value_json,value_version,revision,created_at_ms,updated_at_ms,generation) VALUES ($1,$2,$3,$4,$5,$6,1,$7,$7,$8) ON CONFLICT(plugin_id,collection,scope_key,record_key) DO UPDATE SET value_json=excluded.value_json,value_version=excluded.value_version,revision=nuono_plugin_kv.revision+1,updated_at_ms=excluded.updated_at_ms",[self.plugin_id.clone().into(),record.collection.into(),format!("account:{user_id}").into(),record.key.into(),value.into(),record.value_version.into(),crate::clock::db_now().timestamp_millis().into(),uuid::Uuid::new_v4().to_string().into()])).await?;
        Ok(())
    }
    async fn delete_account_state(&self, user_id: i64, collection: &str, key: &str) -> Result<()> {
        self.require_account(user_id)?;
        self.tx.execute_raw(Statement::from_sql_and_values(self.backend(),"DELETE FROM nuono_plugin_kv WHERE plugin_id=$1 AND collection=$2 AND scope_key=$3 AND record_key=$4",[self.plugin_id.clone().into(),collection.into(),format!("account:{user_id}").into(),key.into()])).await?;
        Ok(())
    }
    async fn execute(&self, statement: Statement) -> Result<u64> {
        allowed_statement(&statement, &self.tables, true)?;
        Ok(self.tx.execute_raw(statement).await?.rows_affected())
    }
}

impl ParticipantTransaction<'_> {
    fn require_account(&self, user_id: i64) -> Result<()> {
        if user_id != self.source && user_id != self.target {
            return Err(rejected("合并参与者只能访问本次两个账号的状态"));
        }
        Ok(())
    }
}

pub(super) async fn second_factor(
    tx: &DatabaseTransaction,
    user: &users::orm::Model,
    code: Option<&str>,
) -> Result<()> {
    if !user.totp_enabled {
        return Ok(());
    }
    let code = code
        .filter(|v| !v.is_empty())
        .ok_or_else(|| NuonoError::PermissionDenied("账号合并需要两步验证码或恢复码".into()))?;
    let secret = std::str::from_utf8(user.totp_secret.as_deref().unwrap_or_default())
        .map_err(|_| rejected("两步验证密钥无效"))?;
    if let Some(step) =
        nuono_app::auth::validate_code_counter(secret, code, chrono::Utc::now().timestamp() as u64)
            .filter(|v| user.totp_last_counter.is_none_or(|old| *v > old as u64))
    {
        users::orm::Entity::update_many()
            .col_expr(
                users::orm::Column::TotpLastCounter,
                Expr::value(step as i64),
            )
            .filter(users::orm::Column::Id.eq(user.id))
            .exec(tx)
            .await?;
        return Ok(());
    }
    let hash = nuono_app::auth::recovery_code_hash(code);
    let mut recovery: Vec<String> = serde_json::from_str(&user.totp_recovery_json)?;
    let index = recovery
        .iter()
        .position(|value| value == &hash)
        .ok_or_else(|| NuonoError::PermissionDenied("两步验证码不正确或已使用".into()))?;
    recovery.remove(index);
    users::orm::Entity::update_many()
        .col_expr(
            users::orm::Column::TotpRecoveryJson,
            Expr::value(serde_json::to_string(&recovery)?),
        )
        .filter(users::orm::Column::Id.eq(user.id))
        .exec(tx)
        .await?;
    Ok(())
}
pub(super) async fn proof(
    tx: &DatabaseTransaction,
    user: &users::orm::Model,
    requester: i64,
    session: &str,
    operation: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let now = crate::clock::db_now().timestamp_millis();
    challenges::ActiveModel {
        id: Set(id.clone()),
        purpose: Set("merge_proof".into()),
        requester_user_id: Set(Some(requester)),
        subject_user_id: Set(Some(user.id)),
        subject_auth_epoch: Set(Some(user.auth_epoch)),
        session_id: Set(Some(session.into())),
        token_hash: Set(token_hash(&uuid::Uuid::new_v4().to_string())),
        context_json: Set(json!({"operation_id":operation}).to_string()),
        candidate_identity_id: Set(None),
        state: Set("pending".into()),
        attempts: Set(0),
        expires_at_ms: Set(now + 600_000),
        consumed_at_ms: Set(None),
        revision: Set(1),
        created_at_ms: Set(now),
        updated_at_ms: Set(now),
    }
    .insert(tx)
    .await?;
    Ok(id)
}
pub(super) async fn validate_proof(
    tx: &DatabaseTransaction,
    id: Option<&str>,
    user: &users::orm::Model,
    session: &str,
    operation: &str,
) -> Result<()> {
    let row = challenges::Entity::find_by_id(id.ok_or_else(|| rejected("缺少双账号证明"))?)
        .one(tx)
        .await?
        .ok_or_else(|| rejected("账号证明已清理"))?;
    if row.purpose != "merge_proof"
        || row.state != "pending"
        || row.subject_user_id != Some(user.id)
        || row.subject_auth_epoch != Some(user.auth_epoch)
        || row.session_id.as_deref() != Some(session)
        || row.expires_at_ms <= crate::clock::db_now().timestamp_millis()
        || serde_json::from_str::<Value>(&row.context_json)?["operation_id"].as_str()
            != Some(operation)
    {
        return Err(rejected("账号证明已失效，请重新验证两个账号"));
    }
    Ok(())
}
