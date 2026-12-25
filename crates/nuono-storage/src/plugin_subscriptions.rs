//! 统一插件推送订阅（`nuono_plugin_subscriptions`）的持久化读写、投递游标推进与账号合并。

use std::collections::{HashMap, HashSet};

use nuono_domain::Platform;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, FromQueryResult,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement, sea_query::Expr,
};

use crate::{
    Database,
    db::platform_identities::identities,
    entity::{groups, plugin_overrides, plugin_subscriptions, users},
    error::{NuonoError, Result},
};

pub use crate::entity::plugin_subscriptions::Model as PluginSubscription;

const MAX_PLUGIN_ID_BYTES: usize = 64;
const MAX_TOPIC_BYTES: usize = 128;
const MAX_SUBJECT_BYTES: usize = 256;
const MAX_PLATFORM_BYTES: usize = 64;
const MAX_NAMESPACE_BYTES: usize = 256;
const MAX_TARGET_ID_BYTES: usize = 256;
const MAX_INSTANCE_ID_BYTES: usize = 128;
const MAX_PAUSE_REASON_BYTES: usize = 256;
const MAX_DATA_JSON_BYTES: usize = 65_536;
const MAX_CURSOR_BYTES: usize = 256;
const MAX_ERROR_BYTES: usize = 1024;
const MAX_LIST_LIMIT: u64 = 1000;
const DELIVERY_CONTEXT_BATCH_SIZE: usize = 500;

/// 供宿主在批量筛选可投递订阅时一次性读取的上下文快照（零 N+1 查询）。
#[derive(Debug, Default)]
pub struct SubscriptionDeliveryContext {
    /// 候选规范群 ID 对应的当前启用状态；未出现在表中表示群已被删除。
    pub groups_enabled: HashMap<i64, bool>,
    /// 候选规范群 ID 当前已知在群的 `(canonical_platform, bot_id)` 列表。
    pub group_bots: HashMap<i64, Vec<(String, String)>>,
    /// 在群级覆盖表中显式关闭了该插件的群 ID 集合。
    pub disabled_override_groups: HashSet<i64>,
    /// 在用户覆盖表中显式关闭了该插件的用户 ID 集合。
    pub disabled_override_users: HashSet<i64>,
    /// 当前仍处于 `active` 状态的候选用户 ID 集合。
    pub active_users: HashSet<i64>,
    /// 候选用户当前名下拥有的外部平台身份集合 `(user_id, canonical_platform, namespace, native_user_id)`。
    pub user_identities: HashSet<(i64, String, String, String)>,
}

fn canonical_platform(raw: &str) -> String {
    Platform::parse(raw).as_str().to_ascii_lowercase()
}

/// 订阅投递目标的会话类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionTargetKind {
    Group,
    Channel,
    Private,
}

impl SubscriptionTargetKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Channel => "channel",
            Self::Private => "private",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "group" => Some(Self::Group),
            "channel" => Some(Self::Channel),
            "private" => Some(Self::Private),
            _ => None,
        }
    }
}

/// 订阅归属作用域：群/频道共享订阅或个人归属订阅。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionScope {
    /// 群或频道级共享订阅（`owner_user_id IS NULL`）。
    Group,
    /// 个人归属订阅（`owner_user_id IS NOT NULL`）。
    User,
}

/// 新增或更新群/频道级订阅的请求参数。
#[derive(Debug, Clone)]
pub struct UpsertGroupSubscription {
    pub plugin_id: String,
    pub topic: String,
    pub subject_key: String,
    pub subject_label: String,
    pub group_id: i64,
    pub target_kind: SubscriptionTargetKind,
    pub platform: String,
    pub namespace: String,
    pub native_parent_id: String,
    pub native_target_id: String,
    pub preferred_instance_id: Option<String>,
    pub preferred_bot_id: Option<String>,
    pub data_json: String,
}

/// 新增或更新个人归属订阅的请求参数（可投递至私聊或指定群/频道）。
#[derive(Debug, Clone)]
pub struct UpsertUserSubscription {
    pub plugin_id: String,
    pub topic: String,
    pub subject_key: String,
    pub subject_label: String,
    pub owner_user_id: i64,
    pub group_id: Option<i64>,
    pub target_kind: SubscriptionTargetKind,
    pub platform: String,
    pub namespace: String,
    pub native_parent_id: String,
    pub native_target_id: String,
    pub preferred_instance_id: Option<String>,
    pub preferred_bot_id: Option<String>,
    pub data_json: String,
}

/// 定位单条个人归属订阅的业务主键参数。
#[derive(Debug, Clone, Copy)]
pub struct UserSubscriptionKeyRef<'a> {
    pub plugin_id: &'a str,
    pub topic: &'a str,
    pub subject_key: &'a str,
    pub owner_user_id: i64,
    pub target_kind: SubscriptionTargetKind,
    pub platform: &'a str,
    pub namespace: &'a str,
    pub native_parent_id: &'a str,
    pub native_target_id: &'a str,
}

/// 查询订阅列表的过滤条件。
#[derive(Debug, Clone, Default)]
pub struct SubscriptionFilter {
    pub plugin_id: Option<String>,
    pub topic: Option<String>,
    pub subject_key: Option<String>,
    pub scope: Option<SubscriptionScope>,
    pub group_id: Option<i64>,
    pub owner_user_id: Option<i64>,
    pub enabled: Option<bool>,
    pub after_id: Option<i64>,
    pub limit: Option<u64>,
}

/// 订阅启停状态变更指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionStateChange {
    /// 启用订阅，同时清空暂停原因、连续失败计数与最近错误信息。
    Enable,
    /// 暂停订阅，并可选记录暂停原因。
    Pause { reason: Option<String> },
}

/// 推进投递游标时对旧游标的 CAS 校验条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorMatch<'a> {
    /// 不校验旧游标。
    Any,
    /// 要求当前游标必须为空。
    Unset,
    /// 要求当前游标精确等于指定字符串。
    Exact(&'a str),
}

/// 记录一次投递失败后的状态反馈。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryFailureOutcome {
    /// 是否命中了目标记录的当前版本并完成了状态写入。
    pub updated: bool,
    /// 更新后的连续失败次数（未命中时为 0）。
    pub consecutive_failures: i64,
    /// 本次失败是否触发了自动暂停熔断。
    pub auto_paused: bool,
}

/// 个人订阅唯一键，供账号合并去重使用。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UserSubscriptionKey {
    plugin_id: String,
    topic: String,
    subject_key: String,
    target_kind: String,
    platform: String,
    namespace: String,
    native_parent_id: String,
    native_target_id: String,
}

impl UserSubscriptionKey {
    fn from_row(row: &plugin_subscriptions::Model) -> Self {
        Self {
            plugin_id: row.plugin_id.clone(),
            topic: row.topic.clone(),
            subject_key: row.subject_key.clone(),
            target_kind: row.target_kind.clone(),
            platform: row.platform.clone(),
            namespace: row.namespace.clone(),
            native_parent_id: row.native_parent_id.clone(),
            native_target_id: row.native_target_id.clone(),
        }
    }
}

fn sql_bool(backend: DbBackend, value: bool) -> sea_orm::Value {
    if backend == DbBackend::Postgres {
        value.into()
    } else {
        i64::from(value).into()
    }
}

fn validate_required_text(value: &str, field: &str, max_bytes: usize) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(NuonoError::InvalidInput(format!("{field} 不能为空")));
    }
    if trimmed.contains('\0') {
        return Err(NuonoError::InvalidInput(format!("{field} 不能包含空字节")));
    }
    if trimmed.len() > max_bytes {
        return Err(NuonoError::InvalidInput(format!(
            "{field} 长度不能超过 {max_bytes} 字节"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_empty_text(value: &str, field: &str, max_bytes: usize) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.contains('\0') {
        return Err(NuonoError::InvalidInput(format!("{field} 不能包含空字节")));
    }
    if trimmed.len() > max_bytes {
        return Err(NuonoError::InvalidInput(format!(
            "{field} 长度不能超过 {max_bytes} 字节"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_nullable_text(
    value: Option<&str>,
    field: &str,
    max_bytes: usize,
) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err(NuonoError::InvalidInput(format!("{field} 不能包含空字节")));
    }
    if trimmed.len() > max_bytes {
        return Err(NuonoError::InvalidInput(format!(
            "{field} 长度不能超过 {max_bytes} 字节"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_data_json(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let effective = if trimmed.is_empty() { "{}" } else { trimmed };
    if effective.contains('\0') {
        return Err(NuonoError::InvalidInput("附加数据不能包含空字节".into()));
    }
    if effective.len() > MAX_DATA_JSON_BYTES {
        return Err(NuonoError::InvalidInput(format!(
            "附加数据体积不能超过 {MAX_DATA_JSON_BYTES} 字节"
        )));
    }
    serde_json::from_str::<serde_json::Value>(effective)
        .map_err(|_| NuonoError::InvalidInput("附加数据必须是合法 JSON".into()))?;
    Ok(effective.to_owned())
}

/// 清洗并按 UTF-8 字符边界安全截断文本（用于记录错误摘要与熔断原因）。
fn sanitize_truncated_text(raw: &str, max_bytes: usize) -> String {
    let cleaned = raw.replace('\0', "").trim().to_owned();
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

fn map_fk_error(err: sea_orm::DbErr) -> NuonoError {
    match err.sql_err() {
        Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_)) => {
            NuonoError::InvalidInput("订阅关联的插件、群组或用户不存在".into())
        }
        _ => NuonoError::from(err),
    }
}

impl Database {
    /// 新增或更新一条群/频道级共享订阅（按 `(plugin_id, topic, subject_key, group_id)` 幂等）。
    ///
    /// 重复订阅时会恢复启用状态、清空历史失败与暂停原因并递增 `revision`，同时保留既有投递游标。
    pub async fn upsert_group_subscription(
        &self,
        input: &UpsertGroupSubscription,
    ) -> Result<PluginSubscription> {
        if input.group_id <= 0 {
            return Err(NuonoError::InvalidInput("群 ID 必须为正整数".into()));
        }
        if input.target_kind == SubscriptionTargetKind::Private {
            return Err(NuonoError::InvalidInput(
                "群级订阅目标类型不能为 private".into(),
            ));
        }
        let plugin_id = validate_required_text(&input.plugin_id, "plugin_id", MAX_PLUGIN_ID_BYTES)?;
        let topic = validate_required_text(&input.topic, "topic", MAX_TOPIC_BYTES)?;
        let subject_key =
            validate_optional_empty_text(&input.subject_key, "subject_key", MAX_SUBJECT_BYTES)?;
        let subject_label =
            validate_optional_empty_text(&input.subject_label, "subject_label", MAX_SUBJECT_BYTES)?;
        let platform = canonical_platform(&validate_required_text(
            &input.platform,
            "platform",
            MAX_PLATFORM_BYTES,
        )?);
        let namespace =
            validate_optional_empty_text(&input.namespace, "namespace", MAX_NAMESPACE_BYTES)?;
        let native_parent_id = validate_optional_empty_text(
            &input.native_parent_id,
            "native_parent_id",
            MAX_TARGET_ID_BYTES,
        )?;
        if input.target_kind != SubscriptionTargetKind::Channel && !native_parent_id.is_empty() {
            return Err(NuonoError::InvalidInput(
                "仅 channel 类型允许填写 native_parent_id".into(),
            ));
        }
        let native_target_id = validate_required_text(
            &input.native_target_id,
            "native_target_id",
            MAX_TARGET_ID_BYTES,
        )?;
        let preferred_instance_id = validate_nullable_text(
            input.preferred_instance_id.as_deref(),
            "preferred_instance_id",
            MAX_INSTANCE_ID_BYTES,
        )?;
        let preferred_bot_id = validate_nullable_text(
            input.preferred_bot_id.as_deref(),
            "preferred_bot_id",
            MAX_TARGET_ID_BYTES,
        )?;
        let data_json = validate_data_json(&input.data_json)?;

        let tx = self.begin_write().await?;
        let backend = tx.get_database_backend();
        let now_ms = crate::clock::db_now().timestamp_millis();
        let sql = "\
            INSERT INTO nuono_plugin_subscriptions ( \
                plugin_id, topic, subject_key, subject_label, \
                group_id, owner_user_id, \
                target_kind, platform, namespace, native_parent_id, native_target_id, \
                preferred_instance_id, preferred_bot_id, \
                enabled, pause_reason, data_json, \
                revision, delivery_cursor, last_delivered_at_ms, consecutive_failures, last_error, \
                created_at_ms, updated_at_ms \
            ) VALUES ( \
                $1, $2, $3, $4, \
                $5, NULL, \
                $6, $7, $8, $9, $10, \
                $11, $12, \
                $13, NULL, $14, \
                1, NULL, NULL, 0, NULL, \
                $15, $15 \
            ) \
            ON CONFLICT (plugin_id, topic, subject_key, group_id) WHERE owner_user_id IS NULL \
            DO UPDATE SET \
                subject_label = CASE WHEN excluded.subject_label <> '' THEN excluded.subject_label ELSE nuono_plugin_subscriptions.subject_label END, \
                target_kind = excluded.target_kind, \
                platform = excluded.platform, \
                namespace = excluded.namespace, \
                native_parent_id = excluded.native_parent_id, \
                native_target_id = excluded.native_target_id, \
                preferred_instance_id = CASE WHEN excluded.preferred_instance_id IS NOT NULL OR excluded.preferred_bot_id IS NOT NULL THEN excluded.preferred_instance_id ELSE nuono_plugin_subscriptions.preferred_instance_id END, \
                preferred_bot_id = CASE WHEN excluded.preferred_instance_id IS NOT NULL OR excluded.preferred_bot_id IS NOT NULL THEN excluded.preferred_bot_id ELSE nuono_plugin_subscriptions.preferred_bot_id END, \
                enabled = excluded.enabled, \
                pause_reason = NULL, \
                data_json = excluded.data_json, \
                revision = nuono_plugin_subscriptions.revision + 1, \
                consecutive_failures = 0, \
                last_error = NULL, \
                updated_at_ms = excluded.updated_at_ms \
            RETURNING *";
        let row = tx
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                sql,
                [
                    plugin_id.into(),
                    topic.into(),
                    subject_key.into(),
                    subject_label.into(),
                    input.group_id.into(),
                    input.target_kind.as_str().into(),
                    platform.into(),
                    namespace.into(),
                    native_parent_id.into(),
                    native_target_id.into(),
                    preferred_instance_id.into(),
                    preferred_bot_id.into(),
                    sql_bool(backend, true),
                    data_json.into(),
                    now_ms.into(),
                ],
            ))
            .await
            .map_err(map_fk_error)?
            .ok_or_else(|| NuonoError::DatabaseQuery("写入群订阅后未返回记录".into()))?;
        let model = plugin_subscriptions::Model::from_query_result(&row, "")?;
        tx.commit().await?;
        Ok(model)
    }

    /// 新增或更新一条个人归属订阅（按插件、主题、对象键、用户与目标身份幂等）。
    ///
    /// 投递目标为私聊时 `group_id` 必须为 `None`；投递目标为群聊或频道时 `group_id` 必须为规范群 ID。
    pub async fn upsert_user_subscription(
        &self,
        input: &UpsertUserSubscription,
    ) -> Result<PluginSubscription> {
        if input.owner_user_id <= 0 {
            return Err(NuonoError::InvalidInput("用户 ID 必须为正整数".into()));
        }
        match (input.target_kind, input.group_id) {
            (SubscriptionTargetKind::Private, None) => {}
            (SubscriptionTargetKind::Private, Some(_)) => {
                return Err(NuonoError::InvalidInput("私聊订阅不能关联 group_id".into()));
            }
            (SubscriptionTargetKind::Group | SubscriptionTargetKind::Channel, Some(gid))
                if gid > 0 => {}
            (SubscriptionTargetKind::Group | SubscriptionTargetKind::Channel, _) => {
                return Err(NuonoError::InvalidInput(
                    "群或频道投递目标必须提供正整数 group_id".into(),
                ));
            }
        }
        let plugin_id = validate_required_text(&input.plugin_id, "plugin_id", MAX_PLUGIN_ID_BYTES)?;
        let topic = validate_required_text(&input.topic, "topic", MAX_TOPIC_BYTES)?;
        let subject_key =
            validate_optional_empty_text(&input.subject_key, "subject_key", MAX_SUBJECT_BYTES)?;
        let subject_label =
            validate_optional_empty_text(&input.subject_label, "subject_label", MAX_SUBJECT_BYTES)?;
        let platform = canonical_platform(&validate_required_text(
            &input.platform,
            "platform",
            MAX_PLATFORM_BYTES,
        )?);
        let namespace =
            validate_optional_empty_text(&input.namespace, "namespace", MAX_NAMESPACE_BYTES)?;
        let native_parent_id = validate_optional_empty_text(
            &input.native_parent_id,
            "native_parent_id",
            MAX_TARGET_ID_BYTES,
        )?;
        if input.target_kind != SubscriptionTargetKind::Channel && !native_parent_id.is_empty() {
            return Err(NuonoError::InvalidInput(
                "仅 channel 类型允许填写 native_parent_id".into(),
            ));
        }
        let native_target_id = validate_required_text(
            &input.native_target_id,
            "native_target_id",
            MAX_TARGET_ID_BYTES,
        )?;
        let preferred_instance_id = validate_nullable_text(
            input.preferred_instance_id.as_deref(),
            "preferred_instance_id",
            MAX_INSTANCE_ID_BYTES,
        )?;
        let preferred_bot_id = validate_nullable_text(
            input.preferred_bot_id.as_deref(),
            "preferred_bot_id",
            MAX_TARGET_ID_BYTES,
        )?;
        let data_json = validate_data_json(&input.data_json)?;

        let tx = self.begin_write().await?;
        let backend = tx.get_database_backend();
        let now_ms = crate::clock::db_now().timestamp_millis();
        let sql = "\
            INSERT INTO nuono_plugin_subscriptions ( \
                plugin_id, topic, subject_key, subject_label, \
                group_id, owner_user_id, \
                target_kind, platform, namespace, native_parent_id, native_target_id, \
                preferred_instance_id, preferred_bot_id, \
                enabled, pause_reason, data_json, \
                revision, delivery_cursor, last_delivered_at_ms, consecutive_failures, last_error, \
                created_at_ms, updated_at_ms \
            ) VALUES ( \
                $1, $2, $3, $4, \
                $5, $6, \
                $7, $8, $9, $10, $11, \
                $12, $13, \
                $14, NULL, $15, \
                1, NULL, NULL, 0, NULL, \
                $16, $16 \
            ) \
            ON CONFLICT (plugin_id, topic, subject_key, owner_user_id, target_kind, platform, namespace, native_parent_id, native_target_id) WHERE owner_user_id IS NOT NULL \
            DO UPDATE SET \
                subject_label = CASE WHEN excluded.subject_label <> '' THEN excluded.subject_label ELSE nuono_plugin_subscriptions.subject_label END, \
                group_id = excluded.group_id, \
                preferred_instance_id = CASE WHEN excluded.preferred_instance_id IS NOT NULL OR excluded.preferred_bot_id IS NOT NULL THEN excluded.preferred_instance_id ELSE nuono_plugin_subscriptions.preferred_instance_id END, \
                preferred_bot_id = CASE WHEN excluded.preferred_instance_id IS NOT NULL OR excluded.preferred_bot_id IS NOT NULL THEN excluded.preferred_bot_id ELSE nuono_plugin_subscriptions.preferred_bot_id END, \
                enabled = excluded.enabled, \
                pause_reason = NULL, \
                data_json = excluded.data_json, \
                revision = nuono_plugin_subscriptions.revision + 1, \
                consecutive_failures = 0, \
                last_error = NULL, \
                updated_at_ms = excluded.updated_at_ms \
            RETURNING *";
        let row = tx
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                sql,
                [
                    plugin_id.into(),
                    topic.into(),
                    subject_key.into(),
                    subject_label.into(),
                    input.group_id.into(),
                    input.owner_user_id.into(),
                    input.target_kind.as_str().into(),
                    platform.into(),
                    namespace.into(),
                    native_parent_id.into(),
                    native_target_id.into(),
                    preferred_instance_id.into(),
                    preferred_bot_id.into(),
                    sql_bool(backend, true),
                    data_json.into(),
                    now_ms.into(),
                ],
            ))
            .await
            .map_err(map_fk_error)?
            .ok_or_else(|| NuonoError::DatabaseQuery("写入个人订阅后未返回记录".into()))?;
        let model = plugin_subscriptions::Model::from_query_result(&row, "")?;
        tx.commit().await?;
        Ok(model)
    }

    /// 按主键查询单条插件订阅。
    pub async fn plugin_subscription_by_id(&self, id: i64) -> Result<Option<PluginSubscription>> {
        if id <= 0 {
            return Ok(None);
        }
        Ok(plugin_subscriptions::Entity::find_by_id(id)
            .one(self.orm())
            .await?)
    }

    /// 按条件筛选插件订阅列表，按 `id` 升序排列并支持游标分页。
    pub async fn list_plugin_subscriptions(
        &self,
        filter: &SubscriptionFilter,
    ) -> Result<Vec<PluginSubscription>> {
        let mut query = plugin_subscriptions::Entity::find();
        if let Some(plugin_id) = filter.plugin_id.as_deref() {
            query = query.filter(plugin_subscriptions::Column::PluginId.eq(plugin_id));
        }
        if let Some(topic) = filter.topic.as_deref() {
            query = query.filter(plugin_subscriptions::Column::Topic.eq(topic));
        }
        if let Some(subject_key) = filter.subject_key.as_deref() {
            query = query.filter(plugin_subscriptions::Column::SubjectKey.eq(subject_key));
        }
        if let Some(scope) = filter.scope {
            query = match scope {
                SubscriptionScope::Group => {
                    query.filter(plugin_subscriptions::Column::OwnerUserId.is_null())
                }
                SubscriptionScope::User => {
                    query.filter(plugin_subscriptions::Column::OwnerUserId.is_not_null())
                }
            };
        }
        if let Some(group_id) = filter.group_id {
            query = query.filter(plugin_subscriptions::Column::GroupId.eq(group_id));
        }
        if let Some(owner_user_id) = filter.owner_user_id {
            query = query.filter(plugin_subscriptions::Column::OwnerUserId.eq(owner_user_id));
        }
        if let Some(enabled) = filter.enabled {
            query = query.filter(plugin_subscriptions::Column::Enabled.eq(enabled));
        }
        if let Some(after_id) = filter.after_id {
            query = query.filter(plugin_subscriptions::Column::Id.gt(after_id));
        }
        query = query.order_by_asc(plugin_subscriptions::Column::Id);
        if let Some(limit) = filter.limit {
            query = query.limit(limit.clamp(1, MAX_LIST_LIMIT));
        }
        Ok(query.all(self.orm()).await?)
    }

    /// 切换指定订阅的启用或暂停状态，并递增 `revision`。
    pub async fn set_plugin_subscription_state(
        &self,
        id: i64,
        change: SubscriptionStateChange,
    ) -> Result<Option<PluginSubscription>> {
        if id <= 0 {
            return Ok(None);
        }
        let tx = self.begin_write().await?;
        let Some(existing) = plugin_subscriptions::Entity::find_by_id(id)
            .one(&tx)
            .await?
        else {
            return Ok(None);
        };
        let now_ms = crate::clock::db_now().timestamp_millis();
        let next_revision = existing.revision.saturating_add(1);
        let mut active: plugin_subscriptions::ActiveModel = existing.into();
        match change {
            SubscriptionStateChange::Enable => {
                active.enabled = Set(true);
                active.pause_reason = Set(None);
                active.consecutive_failures = Set(0);
                active.last_error = Set(None);
            }
            SubscriptionStateChange::Pause { reason } => {
                let clean_reason = reason
                    .as_deref()
                    .map(|text| sanitize_truncated_text(text, MAX_PAUSE_REASON_BYTES))
                    .filter(|text| !text.is_empty());
                active.enabled = Set(false);
                active.pause_reason = Set(clean_reason);
            }
        }
        active.revision = Set(next_revision);
        active.updated_at_ms = Set(now_ms);
        let updated = active.update(&tx).await?;
        tx.commit().await?;
        Ok(Some(updated))
    }

    /// 按主键删除单条插件订阅。
    pub async fn delete_plugin_subscription_by_id(&self, id: i64) -> Result<bool> {
        if id <= 0 {
            return Ok(false);
        }
        let tx = self.begin_write().await?;
        let affected = plugin_subscriptions::Entity::delete_by_id(id)
            .exec(&tx)
            .await?
            .rows_affected;
        tx.commit().await?;
        Ok(affected > 0)
    }

    /// 按群级业务键取消订阅。
    pub async fn delete_group_subscription(
        &self,
        plugin_id: &str,
        topic: &str,
        subject_key: &str,
        group_id: i64,
    ) -> Result<bool> {
        if group_id <= 0 {
            return Ok(false);
        }
        let tx = self.begin_write().await?;
        let affected = plugin_subscriptions::Entity::delete_many()
            .filter(plugin_subscriptions::Column::PluginId.eq(plugin_id.trim()))
            .filter(plugin_subscriptions::Column::Topic.eq(topic.trim()))
            .filter(plugin_subscriptions::Column::SubjectKey.eq(subject_key.trim()))
            .filter(plugin_subscriptions::Column::GroupId.eq(group_id))
            .filter(plugin_subscriptions::Column::OwnerUserId.is_null())
            .exec(&tx)
            .await?
            .rows_affected;
        tx.commit().await?;
        Ok(affected > 0)
    }

    /// 按个人归属业务键取消订阅。
    pub async fn delete_user_subscription(&self, key: &UserSubscriptionKeyRef<'_>) -> Result<bool> {
        if key.owner_user_id <= 0 {
            return Ok(false);
        }
        let tx = self.begin_write().await?;
        let affected = plugin_subscriptions::Entity::delete_many()
            .filter(plugin_subscriptions::Column::PluginId.eq(key.plugin_id.trim()))
            .filter(plugin_subscriptions::Column::Topic.eq(key.topic.trim()))
            .filter(plugin_subscriptions::Column::SubjectKey.eq(key.subject_key.trim()))
            .filter(plugin_subscriptions::Column::OwnerUserId.eq(key.owner_user_id))
            .filter(plugin_subscriptions::Column::TargetKind.eq(key.target_kind.as_str()))
            .filter(plugin_subscriptions::Column::Platform.eq(canonical_platform(key.platform)))
            .filter(plugin_subscriptions::Column::Namespace.eq(key.namespace.trim()))
            .filter(plugin_subscriptions::Column::NativeParentId.eq(key.native_parent_id.trim()))
            .filter(plugin_subscriptions::Column::NativeTargetId.eq(key.native_target_id.trim()))
            .exec(&tx)
            .await?
            .rows_affected;
        tx.commit().await?;
        Ok(affected > 0)
    }

    /// 按订阅对象键批量删除某插件下的相关订阅（例如解绑游戏 UID 时级联清理其全部提醒）。
    pub async fn delete_plugin_subscriptions_by_subject(
        &self,
        plugin_id: &str,
        topic: Option<&str>,
        subject_key: &str,
        owner_user_id: Option<i64>,
    ) -> Result<u64> {
        let tx = self.begin_write().await?;
        let mut delete = plugin_subscriptions::Entity::delete_many()
            .filter(plugin_subscriptions::Column::PluginId.eq(plugin_id.trim()))
            .filter(plugin_subscriptions::Column::SubjectKey.eq(subject_key.trim()));
        if let Some(topic) = topic {
            delete = delete.filter(plugin_subscriptions::Column::Topic.eq(topic.trim()));
        }
        if let Some(user_id) = owner_user_id {
            delete = delete.filter(plugin_subscriptions::Column::OwnerUserId.eq(user_id));
        }
        let affected = delete.exec(&tx).await?.rows_affected;
        tx.commit().await?;
        Ok(affected)
    }

    /// 原子记录一次投递成功并按 CAS 条件推进游标。
    ///
    /// 仅当记录仍处于启用状态、`revision` 与 `expected_cursor` 全部匹配时才写入；
    /// 不会修改 `revision` 与 `updated_at_ms`，确保投递回执与配置变更版本隔离。
    pub async fn record_subscription_delivery_success(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: CursorMatch<'_>,
        next_cursor: Option<&str>,
    ) -> Result<bool> {
        if id <= 0 || expected_revision <= 0 {
            return Ok(false);
        }
        let next_cursor = match next_cursor {
            Some(raw) => Some(validate_optional_empty_text(
                raw,
                "delivery_cursor",
                MAX_CURSOR_BYTES,
            )?),
            None => None,
        };
        let tx = self.begin_write().await?;
        let now_ms = crate::clock::db_now().timestamp_millis();
        let mut update = plugin_subscriptions::Entity::update_many()
            .col_expr(
                plugin_subscriptions::Column::LastDeliveredAtMs,
                Expr::value(Some(now_ms)),
            )
            .col_expr(
                plugin_subscriptions::Column::ConsecutiveFailures,
                Expr::value(0_i64),
            )
            .col_expr(
                plugin_subscriptions::Column::LastError,
                Expr::value(Option::<String>::None),
            )
            .filter(plugin_subscriptions::Column::Id.eq(id))
            .filter(plugin_subscriptions::Column::Revision.eq(expected_revision))
            .filter(plugin_subscriptions::Column::Enabled.eq(true));
        if let Some(cursor) = next_cursor {
            update = update.col_expr(
                plugin_subscriptions::Column::DeliveryCursor,
                Expr::value(Some(cursor)),
            );
        }
        update = match expected_cursor {
            CursorMatch::Any => update,
            CursorMatch::Unset => {
                update.filter(plugin_subscriptions::Column::DeliveryCursor.is_null())
            }
            CursorMatch::Exact(prev) => {
                update.filter(plugin_subscriptions::Column::DeliveryCursor.eq(prev))
            }
        };
        let affected = update.exec(&tx).await?.rows_affected;
        tx.commit().await?;
        Ok(affected > 0)
    }

    /// 记录一次投递失败；当连续失败达到阈值时自动暂停订阅并写入熔断原因。
    pub async fn record_subscription_delivery_failure(
        &self,
        id: i64,
        expected_revision: i64,
        error_message: &str,
        auto_pause_threshold: Option<u32>,
        pause_reason: Option<&str>,
    ) -> Result<DeliveryFailureOutcome> {
        if id <= 0 || expected_revision <= 0 {
            return Ok(DeliveryFailureOutcome {
                updated: false,
                consecutive_failures: 0,
                auto_paused: false,
            });
        }
        let clean_error = sanitize_truncated_text(error_message, MAX_ERROR_BYTES);
        let tx = self.begin_write().await?;
        let Some(existing) = plugin_subscriptions::Entity::find_by_id(id)
            .one(&tx)
            .await?
        else {
            return Ok(DeliveryFailureOutcome {
                updated: false,
                consecutive_failures: 0,
                auto_paused: false,
            });
        };
        if !existing.enabled || existing.revision != expected_revision {
            return Ok(DeliveryFailureOutcome {
                updated: false,
                consecutive_failures: existing.consecutive_failures,
                auto_paused: false,
            });
        }
        let next_failures = existing.consecutive_failures.saturating_add(1);
        let should_pause = auto_pause_threshold
            .is_some_and(|threshold| threshold > 0 && next_failures >= i64::from(threshold));
        let now_ms = crate::clock::db_now().timestamp_millis();
        let next_revision = existing.revision.saturating_add(1);
        let mut active: plugin_subscriptions::ActiveModel = existing.into();
        active.consecutive_failures = Set(next_failures);
        active.last_error = Set((!clean_error.is_empty()).then_some(clean_error));
        if should_pause {
            let reason = pause_reason
                .map(|text| sanitize_truncated_text(text, MAX_PAUSE_REASON_BYTES))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "连续投递失败自动暂停".to_owned());
            active.enabled = Set(false);
            active.pause_reason = Set(Some(reason));
            active.revision = Set(next_revision);
            active.updated_at_ms = Set(now_ms);
        }
        active.update(&tx).await?;
        tx.commit().await?;
        Ok(DeliveryFailureOutcome {
            updated: true,
            consecutive_failures: next_failures,
            auto_paused: should_pause,
        })
    }

    /// 当某个 Bot 实例被移除时，清空订阅行上失效的首选实例引用，使其后续按规范目标重新路由。
    pub async fn clear_subscription_preferred_instance(&self, instance_id: &str) -> Result<u64> {
        let trimmed = instance_id.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let tx = self.begin_write().await?;
        let affected = plugin_subscriptions::Entity::update_many()
            .col_expr(
                plugin_subscriptions::Column::PreferredInstanceId,
                Expr::value(Option::<String>::None),
            )
            .filter(plugin_subscriptions::Column::PreferredInstanceId.eq(trimmed))
            .exec(&tx)
            .await?
            .rows_affected;
        tx.commit().await?;
        Ok(affected)
    }

    /// 供账号合并事务迁移并去重 `nuono_plugin_subscriptions` 中的个人归属订阅。
    ///
    /// 若源账号与目标账号存在相同唯一键的个人订阅：优先保留目标账号记录；
    /// 当目标记录处于暂停状态而源记录仍启用时，恢复目标记录为启用状态并递增版本。
    pub(crate) async fn merge_plugin_subscriptions_on<C: ConnectionTrait>(
        tx: &C,
        source_user_id: i64,
        target_user_id: i64,
        now_ms: i64,
    ) -> Result<(u64, u64)> {
        let source_rows = plugin_subscriptions::Entity::find()
            .filter(plugin_subscriptions::Column::OwnerUserId.eq(source_user_id))
            .order_by_asc(plugin_subscriptions::Column::Id)
            .all(tx)
            .await?;
        if source_rows.is_empty() {
            return Ok((0, 0));
        }
        let target_rows = plugin_subscriptions::Entity::find()
            .filter(plugin_subscriptions::Column::OwnerUserId.eq(target_user_id))
            .order_by_asc(plugin_subscriptions::Column::Id)
            .all(tx)
            .await?;
        let mut target_by_key: HashMap<UserSubscriptionKey, plugin_subscriptions::Model> =
            target_rows
                .into_iter()
                .map(|row| (UserSubscriptionKey::from_row(&row), row))
                .collect();

        let mut moved = 0_u64;
        let mut deduped = 0_u64;
        for row in source_rows {
            let key = UserSubscriptionKey::from_row(&row);
            if let Some(existing) = target_by_key.get_mut(&key) {
                if !existing.enabled && row.enabled {
                    let next_rev = existing.revision.saturating_add(1);
                    let mut active: plugin_subscriptions::ActiveModel = existing.clone().into();
                    active.enabled = Set(true);
                    active.pause_reason = Set(None);
                    active.consecutive_failures = Set(0);
                    active.last_error = Set(None);
                    active.revision = Set(next_rev);
                    active.updated_at_ms = Set(now_ms);
                    *existing = active.update(tx).await?;
                }
                plugin_subscriptions::Entity::delete_by_id(row.id)
                    .exec(tx)
                    .await?;
                deduped += 1;
            } else {
                let next_rev = row.revision.saturating_add(1);
                let mut active: plugin_subscriptions::ActiveModel = row.into();
                active.owner_user_id = Set(Some(target_user_id));
                active.revision = Set(next_rev);
                active.updated_at_ms = Set(now_ms);
                let migrated = active.update(tx).await?;
                target_by_key.insert(key, migrated);
                moved += 1;
            }
        }
        Ok((moved, deduped))
    }

    /// 批量加载候选群组、在群机器人、插件覆盖关闭项、活跃账号及平台身份归属，供宿主门控投递判定使用。
    pub async fn subscription_delivery_context(
        &self,
        plugin_id: &str,
        group_ids: &[i64],
        user_ids: &[i64],
    ) -> Result<SubscriptionDeliveryContext> {
        let mut ctx = SubscriptionDeliveryContext::default();
        let unique_groups: Vec<i64> = {
            let mut ids: Vec<i64> = group_ids.iter().copied().filter(|&id| id > 0).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        let unique_users: Vec<i64> = {
            let mut ids: Vec<i64> = user_ids.iter().copied().filter(|&id| id > 0).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };

        for chunk in unique_groups.chunks(DELIVERY_CONTEXT_BATCH_SIZE) {
            let group_rows = groups::Entity::find()
                .filter(groups::Column::Id.is_in(chunk.iter().copied()))
                .all(self.orm())
                .await?;
            for row in group_rows {
                ctx.groups_enabled.insert(row.id, row.enabled);
            }

            let override_rows = plugin_overrides::Entity::find()
                .filter(plugin_overrides::Column::PluginId.eq(plugin_id))
                .filter(plugin_overrides::Column::GroupId.is_in(chunk.iter().copied()))
                .filter(plugin_overrides::Column::Enabled.eq(false))
                .all(self.orm())
                .await?;
            for row in override_rows {
                if let Some(group_id) = row.group_id {
                    ctx.disabled_override_groups.insert(group_id);
                }
            }

            let placeholders = (1..=chunk.len())
                .map(|idx| format!("${idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT group_id, platform, bot_id FROM nuono_group_bots \
                 WHERE group_id IN ({placeholders}) \
                 ORDER BY group_id, platform, bot_id"
            );
            let values: Vec<sea_orm::Value> = chunk.iter().copied().map(Into::into).collect();
            let bot_rows = self
                .orm()
                .query_all_raw(Statement::from_sql_and_values(self.backend(), sql, values))
                .await?;
            for row in bot_rows {
                let group_id: i64 = row.try_get("", "group_id")?;
                let platform: String = row.try_get("", "platform")?;
                let bot_id: String = row.try_get("", "bot_id")?;
                ctx.group_bots
                    .entry(group_id)
                    .or_default()
                    .push((canonical_platform(&platform), bot_id));
            }
        }

        for chunk in unique_users.chunks(DELIVERY_CONTEXT_BATCH_SIZE) {
            let user_rows = users::orm::Entity::find()
                .filter(users::orm::Column::Id.is_in(chunk.iter().copied()))
                .filter(users::orm::Column::Status.eq("active"))
                .all(self.orm())
                .await?;
            for row in user_rows {
                ctx.active_users.insert(row.id);
            }

            let override_rows = plugin_overrides::Entity::find()
                .filter(plugin_overrides::Column::PluginId.eq(plugin_id))
                .filter(plugin_overrides::Column::UserId.is_in(chunk.iter().copied()))
                .filter(plugin_overrides::Column::Enabled.eq(false))
                .all(self.orm())
                .await?;
            for row in override_rows {
                if let Some(user_id) = row.user_id {
                    ctx.disabled_override_users.insert(user_id);
                }
            }

            let identity_rows = identities::Entity::find()
                .filter(identities::Column::UserId.is_in(chunk.iter().copied()))
                .all(self.orm())
                .await?;
            for row in identity_rows {
                ctx.user_identities.insert((
                    row.user_id,
                    canonical_platform(&row.platform),
                    row.namespace,
                    row.native_user_id,
                ));
            }
        }

        Ok(ctx)
    }

    /// 在缺少完整 `ConversationRef` 时，按订阅目标字段反查对应的规范群/频道记录。
    pub async fn find_group_for_subscription_target(
        &self,
        target_kind: SubscriptionTargetKind,
        platform: &str,
        namespace: &str,
        native_parent_id: &str,
        native_target_id: &str,
    ) -> Result<Option<crate::groups::Group>> {
        if target_kind == SubscriptionTargetKind::Private {
            return Ok(None);
        }
        let kind_prefix = match target_kind {
            SubscriptionTargetKind::Group => "group:",
            SubscriptionTargetKind::Channel => "channel:",
            SubscriptionTargetKind::Private => return Ok(None),
        };
        let platform = canonical_platform(platform);
        let namespace = namespace.trim();
        let native_target_id = native_target_id.trim();
        let native_parent_id = native_parent_id.trim();
        if native_target_id.is_empty() {
            return Ok(None);
        }
        let candidates = groups::Entity::find()
            .filter(groups::Column::Platform.eq(&platform))
            .filter(groups::Column::Namespace.eq(namespace))
            .filter(groups::Column::NativeGroupId.eq(native_target_id))
            .filter(groups::Column::ConversationKind.starts_with(kind_prefix))
            .order_by_asc(groups::Column::Id)
            .all(self.orm())
            .await?;
        if candidates.is_empty() {
            return Ok(None);
        }
        if target_kind == SubscriptionTargetKind::Channel
            && !native_parent_id.is_empty()
            && let Some(exact) = candidates.iter().find(|row| {
                row.native_parent_id == native_parent_id
                    || extract_parent_value(&row.native_parent_id).as_deref()
                        == Some(native_parent_id)
            })
        {
            return Ok(Some(exact.clone()));
        }
        Ok(candidates.into_iter().next())
    }
}

/// 从 `nuono_groups.native_parent_id` 存储的 `[1, IdentityRef]` JSON 中提取原生父级 ID 值。
fn extract_parent_value(raw: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
    parsed
        .as_array()?
        .get(1)?
        .get("value")?
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::GroupIdentity;

    async fn seed_plugin(db: &Database, plugin_id: &str) {
        let now = crate::clock::db_now().timestamp_millis();
        let backend = db.backend();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO nuono_plugins (plugin_id, plugin_role, enabled, allow_user_overrides, allow_group_overrides, config_json, service_config_json, config_version, installed, revision, created_at_ms, updated_at_ms) \
                 VALUES ($1, 'feature', $2, $3, $4, '{}', '{}', 1, $5, 1, $6, $6)",
                [
                    plugin_id.into(),
                    sql_bool(backend, true),
                    sql_bool(backend, false),
                    sql_bool(backend, true),
                    sql_bool(backend, true),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
    }

    async fn seed_user(db: &Database, username: &str) -> i64 {
        db.create_user(crate::db::NewUser {
            username: username.into(),
            email: Some(format!("{username}@example.test")),
            password: "Pass123456!".into(),
            role: crate::db::ROLE_USER.into(),
            status: crate::db::STATUS_ACTIVE.into(),
            email_verified: true,
        })
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn group_upsert_deduplicates_across_bots_and_supports_multi_subject() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "today_fun").await;
        seed_plugin(&db, "link_show").await;
        let group = db
            .ensure_group(&GroupIdentity::onebot("10001"), "测试群")
            .await
            .unwrap();

        let first = db
            .upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "today_fun".into(),
                topic: "group-daily".into(),
                subject_key: String::new(),
                subject_label: "今日群聊日报".into(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "OneBot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "10001".into(),
                preferred_instance_id: Some("inst-a".into()),
                preferred_bot_id: Some("bot-a".into()),
                data_json: r#"{"hour":22}"#.into(),
            })
            .await
            .unwrap();
        assert_eq!(first.revision, 1);
        assert_eq!(first.platform, "onebot");
        assert!(first.enabled);

        // 先推进一次游标并暂停，再通过另一台 Bot 重复订阅：必须原位更新、不产生重复行、保留游标并恢复启用。
        assert!(
            db.record_subscription_delivery_success(
                first.id,
                first.revision,
                CursorMatch::Unset,
                Some("2026-12-24"),
            )
            .await
            .unwrap()
        );
        let paused = db
            .set_plugin_subscription_state(
                first.id,
                SubscriptionStateChange::Pause {
                    reason: Some("手动暂停".into()),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.pause_reason.as_deref(), Some("手动暂停"));
        assert_eq!(paused.revision, 2);

        let updated = db
            .upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "today_fun".into(),
                topic: "group-daily".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "10001".into(),
                preferred_instance_id: Some("inst-b".into()),
                preferred_bot_id: Some("bot-b".into()),
                data_json: r#"{"hour":23}"#.into(),
            })
            .await
            .unwrap();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.revision, 3);
        assert!(updated.enabled);
        assert_eq!(updated.pause_reason, None);
        assert_eq!(updated.subject_label, "今日群聊日报");
        assert_eq!(updated.preferred_instance_id.as_deref(), Some("inst-b"));
        assert_eq!(updated.preferred_bot_id.as_deref(), Some("bot-b"));
        assert_eq!(updated.delivery_cursor.as_deref(), Some("2026-12-24"));
        assert_eq!(updated.data_json, r#"{"hour":23}"#);

        // 后台无路由覆盖时应保留既有首选 Bot 路由。
        let dashboard_refresh = db
            .upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "today_fun".into(),
                topic: "group-daily".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "10001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: r#"{"hour":23}"#.into(),
            })
            .await
            .unwrap();
        assert_eq!(
            dashboard_refresh.preferred_instance_id.as_deref(),
            Some("inst-b")
        );
        assert_eq!(dashboard_refresh.preferred_bot_id.as_deref(), Some("bot-b"));

        // 同一群内同一主题的不同 subject_key 应并存。
        for (room_id, label) in [("22637261", "主播甲"), ("22637262", "主播乙")] {
            db.upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "link_show".into(),
                topic: "bilibili-live".into(),
                subject_key: room_id.into(),
                subject_label: label.into(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "10001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: serde_json::json!({ "room_id": room_id }).to_string(),
            })
            .await
            .unwrap();
        }
        let rooms = db
            .list_plugin_subscriptions(&SubscriptionFilter {
                plugin_id: Some("link_show".into()),
                topic: Some("bilibili-live".into()),
                group_id: Some(group.id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].subject_key, "22637261");
        assert_eq!(rooms[1].subject_key, "22637262");

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delivery_cas_and_failure_circuit_breaker_enforce_invariants() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "wuwann").await;
        let user_id = seed_user(&db, "player_a").await;

        let sub = db
            .upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "wuwann".into(),
                topic: "signin".into(),
                subject_key: "asia:100001".into(),
                subject_label: "UID 100001".into(),
                owner_user_id: user_id,
                group_id: None,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "90001".into(),
                preferred_instance_id: Some("inst-1".into()),
                preferred_bot_id: Some("bot-1".into()),
                data_json: "{}".into(),
            })
            .await
            .unwrap();

        // 游标与 revision 严格 CAS 校验。
        assert!(
            !db.record_subscription_delivery_success(
                sub.id,
                sub.revision + 1,
                CursorMatch::Unset,
                Some("2026-12-24"),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.record_subscription_delivery_success(
                sub.id,
                sub.revision,
                CursorMatch::Exact("2026-12-23"),
                Some("2026-12-24"),
            )
            .await
            .unwrap()
        );
        assert!(
            db.record_subscription_delivery_success(
                sub.id,
                sub.revision,
                CursorMatch::Unset,
                Some("2026-12-24"),
            )
            .await
            .unwrap()
        );
        // 重复使用旧游标 Unset 必须被拒。
        assert!(
            !db.record_subscription_delivery_success(
                sub.id,
                sub.revision,
                CursorMatch::Unset,
                Some("2026-12-25"),
            )
            .await
            .unwrap()
        );
        let after_ok = db.plugin_subscription_by_id(sub.id).await.unwrap().unwrap();
        assert_eq!(after_ok.revision, sub.revision);
        assert_eq!(after_ok.updated_at_ms, sub.updated_at_ms);
        assert_eq!(after_ok.delivery_cursor.as_deref(), Some("2026-12-24"));
        assert!(after_ok.last_delivered_at_ms.is_some());

        // 连续失败 2 次触发自动熔断。
        let fail1 = db
            .record_subscription_delivery_failure(
                sub.id,
                sub.revision,
                "目标 Bot 离线",
                Some(2),
                Some("连续投递失败自动暂停"),
            )
            .await
            .unwrap();
        assert!(fail1.updated);
        assert_eq!(fail1.consecutive_failures, 1);
        assert!(!fail1.auto_paused);

        let fail2 = db
            .record_subscription_delivery_failure(
                sub.id,
                sub.revision,
                "账号被对方拉黑",
                Some(2),
                Some("连续投递失败自动暂停"),
            )
            .await
            .unwrap();
        assert!(fail2.updated);
        assert_eq!(fail2.consecutive_failures, 2);
        assert!(fail2.auto_paused);

        let tripped = db.plugin_subscription_by_id(sub.id).await.unwrap().unwrap();
        assert!(!tripped.enabled);
        assert_eq!(
            tripped.pause_reason.as_deref(),
            Some("连续投递失败自动暂停")
        );
        assert_eq!(tripped.last_error.as_deref(), Some("账号被对方拉黑"));
        assert_eq!(tripped.revision, sub.revision + 1);

        // 重新启用应清空失败计数与暂停原因。
        let resumed = db
            .set_plugin_subscription_state(sub.id, SubscriptionStateChange::Enable)
            .await
            .unwrap()
            .unwrap();
        assert!(resumed.enabled);
        assert_eq!(resumed.pause_reason, None);
        assert_eq!(resumed.consecutive_failures, 0);
        assert_eq!(resumed.last_error, None);

        // 按 subject 批量清理。
        let deleted = db
            .delete_plugin_subscriptions_by_subject("wuwann", None, "asia:100001", Some(user_id))
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(
            db.plugin_subscription_by_id(sub.id)
                .await
                .unwrap()
                .is_none()
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn group_delete_and_account_merge_maintain_subscription_integrity() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "wuwann").await;
        let source_id = seed_user(&db, "merge_src").await;
        let target_id = seed_user(&db, "merge_dst").await;
        let group = db
            .ensure_group(&GroupIdentity::onebot("20001"), "清理测试群")
            .await
            .unwrap();

        // 群订阅 + 个人投递到群的订阅，删除群时必须一并清理且不触发外键冲突。
        let group_sub = db
            .upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "wuwann".into(),
                topic: "announcement".into(),
                subject_key: String::new(),
                subject_label: "鸣潮公告".into(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "20001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .unwrap();
        let user_in_group = db
            .upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "wuwann".into(),
                topic: "stamina".into(),
                subject_key: "asia:200001".into(),
                subject_label: "UID 200001".into(),
                owner_user_id: source_id,
                group_id: Some(group.id),
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "20001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .unwrap();
        let deleted_group = db.delete_group(group.id).await.unwrap();
        assert_eq!(deleted_group.id, group.id);
        assert!(
            db.plugin_subscription_by_id(group_sub.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.plugin_subscription_by_id(user_in_group.id)
                .await
                .unwrap()
                .is_none()
        );

        // 账号合并：同键冲突去重（源启用覆盖目标暂停）+ 独有订阅迁移。
        let dst_dup = db
            .upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "wuwann".into(),
                topic: "signin".into(),
                subject_key: "asia:shared".into(),
                subject_label: "共享 UID".into(),
                owner_user_id: target_id,
                group_id: None,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "88888".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .unwrap();
        db.set_plugin_subscription_state(
            dst_dup.id,
            SubscriptionStateChange::Pause {
                reason: Some("旧暂停".into()),
            },
        )
        .await
        .unwrap();
        db.upsert_user_subscription(&UpsertUserSubscription {
            plugin_id: "wuwann".into(),
            topic: "signin".into(),
            subject_key: "asia:shared".into(),
            subject_label: "共享 UID".into(),
            owner_user_id: source_id,
            group_id: None,
            target_kind: SubscriptionTargetKind::Private,
            platform: "onebot".into(),
            namespace: String::new(),
            native_parent_id: String::new(),
            native_target_id: "88888".into(),
            preferred_instance_id: None,
            preferred_bot_id: None,
            data_json: "{}".into(),
        })
        .await
        .unwrap();
        let src_only = db
            .upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "wuwann".into(),
                topic: "role".into(),
                subject_key: "asia:unique".into(),
                subject_label: "独有 UID".into(),
                owner_user_id: source_id,
                group_id: None,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "77777".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .unwrap();

        let tx = db.begin_write().await.unwrap();
        let (moved, deduped) = Database::merge_plugin_subscriptions_on(
            &tx,
            source_id,
            target_id,
            crate::clock::db_now().timestamp_millis(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((moved, deduped), (1, 1));

        let remaining_src = db
            .list_plugin_subscriptions(&SubscriptionFilter {
                owner_user_id: Some(source_id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(remaining_src.is_empty());

        let target_rows = db
            .list_plugin_subscriptions(&SubscriptionFilter {
                owner_user_id: Some(target_id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(target_rows.len(), 2);
        let merged_dup = target_rows.iter().find(|r| r.id == dst_dup.id).unwrap();
        assert!(merged_dup.enabled);
        assert_eq!(merged_dup.pause_reason, None);
        let migrated = target_rows.iter().find(|r| r.id == src_only.id).unwrap();
        assert_eq!(migrated.owner_user_id, Some(target_id));

        // 删除关联 Bot 实例后，preferred_instance_id 应自动清空且不删除订阅本身。
        let inst = crate::bot_instance_store::create(
            &db,
            nuono_app::bot_instances::NewBotInstance {
                name: "清理测试实例".into(),
                platform: "onebot".into(),
                namespace: String::new(),
                adapter_type: "onebot_ws".into(),
                native_bot_id: Some("bot-clean".into()),
                enabled: true,
                config: serde_json::json!({}),
                secrets: serde_json::json!({}),
                runtime_status: nuono_app::bot_instances::RUNTIME_STATUS_OFFLINE.into(),
            },
        )
        .await
        .unwrap();
        let routed_sub = db
            .upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "wuwann".into(),
                topic: "master".into(),
                subject_key: String::new(),
                subject_label: "主人通知".into(),
                owner_user_id: target_id,
                group_id: None,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "99999".into(),
                preferred_instance_id: Some(inst.id.clone()),
                preferred_bot_id: Some("bot-clean".into()),
                data_json: "{}".into(),
            })
            .await
            .unwrap();
        assert!(
            crate::bot_instance_store::delete(&db, &inst.id)
                .await
                .unwrap()
        );
        let after_inst_delete = db
            .plugin_subscription_by_id(routed_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_inst_delete.preferred_instance_id, None);
        assert_eq!(
            after_inst_delete.preferred_bot_id.as_deref(),
            Some("bot-clean")
        );
        assert!(
            db.delete_user_subscription(&UserSubscriptionKeyRef {
                plugin_id: "wuwann",
                topic: "master",
                subject_key: "",
                owner_user_id: target_id,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot",
                namespace: "",
                native_parent_id: "",
                native_target_id: "99999",
            })
            .await
            .unwrap()
        );

        // 卸载清理数据测试：purge_config=true, purge_data=false 应保留骨架行不报外键错误；purge_data=true 清光订阅。
        let cfg_only = db
            .purge_uninstalled_plugin("wuwann", true, false, "admin")
            .await
            .unwrap();
        assert!(cfg_only.config_purged);
        assert_eq!(
            db.list_plugin_subscriptions(&SubscriptionFilter {
                plugin_id: Some("wuwann".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .len(),
            2
        );
        db.purge_uninstalled_plugin("wuwann", true, true, "admin")
            .await
            .unwrap();
        assert!(
            db.list_plugin_subscriptions(&SubscriptionFilter {
                plugin_id: Some("wuwann".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .is_empty()
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_subscription_shapes() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "demo").await;
        let group = db
            .ensure_group(&GroupIdentity::onebot("30001"), "校验群")
            .await
            .unwrap();
        let user_id = seed_user(&db, "validator").await;

        // 群订阅不允许 private 目标。
        assert!(
            db.upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "demo".into(),
                topic: "news".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "30001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .is_err()
        );

        // 私聊订阅不允许带 group_id。
        assert!(
            db.upsert_user_subscription(&UpsertUserSubscription {
                plugin_id: "demo".into(),
                topic: "news".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                owner_user_id: user_id,
                group_id: Some(group.id),
                target_kind: SubscriptionTargetKind::Private,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "10086".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .is_err()
        );

        // 非 channel 不允许带 native_parent_id。
        assert!(
            db.upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "demo".into(),
                topic: "news".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "discord".into(),
                namespace: String::new(),
                native_parent_id: "guild-1".into(),
                native_target_id: "chan-1".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".into(),
            })
            .await
            .is_err()
        );

        // 非法 JSON 被拒。
        assert!(
            db.upsert_group_subscription(&UpsertGroupSubscription {
                plugin_id: "demo".into(),
                topic: "news".into(),
                subject_key: String::new(),
                subject_label: String::new(),
                group_id: group.id,
                target_kind: SubscriptionTargetKind::Group,
                platform: "onebot".into(),
                namespace: String::new(),
                native_parent_id: String::new(),
                native_target_id: "30001".into(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{invalid".into(),
            })
            .await
            .is_err()
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delivery_context_batches_groups_overrides_users_and_identities() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "demo").await;
        let enabled_group = db
            .ensure_group(&GroupIdentity::onebot("40001"), "开启群")
            .await
            .unwrap();
        let disabled_group = db
            .ensure_group(&GroupIdentity::onebot("40002"), "关闭群")
            .await
            .unwrap();
        let now = crate::clock::db_now().timestamp_millis();
        let backend = db.backend();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_groups SET enabled = $1 WHERE id = $2",
                [sql_bool(backend, false), disabled_group.id.into()],
            ))
            .await
            .unwrap();
        db.record_group_bot(enabled_group.id, "onebot", "bot-1")
            .await
            .unwrap();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO nuono_plugin_overrides (plugin_id, user_id, group_id, enabled, service_patch_json, config_patch_json, revision, created_at_ms, updated_at_ms) \
                 VALUES ('demo', NULL, $1, $2, '{}', '{}', 1, $3, $3)",
                [
                    enabled_group.id.into(),
                    sql_bool(backend, false),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
        let active_uid = seed_user(&db, "ctx_active").await;
        let resolved = db
            .resolve_or_provision_identity(
                &nuono_domain::IdentityRef::new(
                    Platform::OneBot,
                    nuono_domain::IdentityKind::User,
                    nuono_domain::IdentityScheme::Native,
                    "777001",
                    None::<String>,
                )
                .unwrap(),
                Some("影子用户"),
            )
            .await
            .unwrap();

        let ctx = db
            .subscription_delivery_context(
                "demo",
                &[enabled_group.id, disabled_group.id, 999_999],
                &[active_uid, resolved.user_id, 999_999],
            )
            .await
            .unwrap();
        assert_eq!(ctx.groups_enabled.get(&enabled_group.id), Some(&true));
        assert_eq!(ctx.groups_enabled.get(&disabled_group.id), Some(&false));
        assert!(!ctx.groups_enabled.contains_key(&999_999));
        assert_eq!(
            ctx.group_bots.get(&enabled_group.id),
            Some(&vec![("onebot".to_owned(), "bot-1".to_owned())])
        );
        assert!(ctx.disabled_override_groups.contains(&enabled_group.id));
        assert!(ctx.active_users.contains(&active_uid));
        assert!(ctx.active_users.contains(&resolved.user_id));
        assert!(ctx.user_identities.contains(&(
            resolved.user_id,
            "onebot".to_owned(),
            String::new(),
            "777001".to_owned()
        )));

        let found = db
            .find_group_for_subscription_target(
                SubscriptionTargetKind::Group,
                "OneBot",
                "",
                "",
                "40001",
            )
            .await
            .unwrap();
        assert_eq!(found.map(|g| g.id), Some(enabled_group.id));

        db.shutdown().await.unwrap();
    }
}
