//! 测试宿主使用的插件订阅端口实现（同时支持真实 SQLite 持久化与纯内存轻量测试桩）。

use std::sync::{Arc, Mutex};

use nuono_plugin::domain::{ConversationRef, IdentityRef, Platform};
use nuono_plugin::{
    CursorMatch as SdkCursorMatch, DeliveryFailureOutcome as SdkDeliveryFailureOutcome,
    DeliveryFailurePolicy, NuonoError, NuonoResult, PluginSubscriptionsPort, RuntimeBotRoute,
    RuntimeMessageTarget, Subscription, SubscriptionQuery, SubscriptionRequest,
    SubscriptionScope as SdkScope, SubscriptionTarget, SubscriptionTargetKind as SdkTargetKind,
    Subscriptions,
};
use nuono_storage::groups::GroupIdentity;
use nuono_storage::plugin_subscriptions::{
    CursorMatch as DbCursorMatch, PluginSubscription as DbSubscription, SubscriptionFilter,
    SubscriptionScope as DbScope, SubscriptionStateChange, SubscriptionTargetKind as DbTargetKind,
    UpsertGroupSubscription, UpsertUserSubscription, UserSubscriptionKeyRef,
};
use serde_json::Value;

pub(crate) fn for_sqlite(db: nuono_storage::Database, plugin_id: &str) -> Subscriptions {
    Subscriptions::from_port(Arc::new(SqliteSubscriptionsPort {
        db,
        plugin_id: plugin_id.to_owned(),
    }))
}

pub(crate) fn for_memory(store: MemorySubscriptions, plugin_id: &str) -> Subscriptions {
    Subscriptions::from_port(Arc::new(MemorySubscriptionsPort {
        store,
        plugin_id: plugin_id.to_owned(),
    }))
}

fn canonical_platform(raw: &str) -> String {
    Platform::parse(raw).as_str().to_ascii_lowercase()
}

fn to_db_target_kind(kind: SdkTargetKind) -> DbTargetKind {
    match kind {
        SdkTargetKind::Group => DbTargetKind::Group,
        SdkTargetKind::Channel => DbTargetKind::Channel,
        SdkTargetKind::Private => DbTargetKind::Private,
        _ => DbTargetKind::Group,
    }
}

fn to_db_scope(scope: SdkScope) -> DbScope {
    match scope {
        SdkScope::Group => DbScope::Group,
        SdkScope::User => DbScope::User,
        _ => DbScope::Group,
    }
}

fn synthesize_test_route(target: &SubscriptionTarget) -> RuntimeMessageTarget {
    let route = RuntimeBotRoute::new(
        target.platform.clone(),
        target
            .preferred_instance_id
            .clone()
            .unwrap_or_else(|| "test".into()),
        target
            .preferred_bot_id
            .clone()
            .unwrap_or_else(|| "10000".into()),
    );
    target.to_runtime_target(route)
}

fn to_sdk_target(row: &DbSubscription) -> NuonoResult<SubscriptionTarget> {
    let kind = SdkTargetKind::parse(&row.target_kind).ok_or_else(|| {
        NuonoError::DatabaseQuery(format!("未知的订阅目标类型: {}", row.target_kind))
    })?;
    let mut target = match kind {
        SdkTargetKind::Private => {
            SubscriptionTarget::private(&row.platform, &row.namespace, &row.native_target_id)
        }
        SdkTargetKind::Group => {
            SubscriptionTarget::group(&row.platform, &row.namespace, &row.native_target_id)
        }
        SdkTargetKind::Channel => SubscriptionTarget::channel(
            &row.platform,
            &row.namespace,
            &row.native_target_id,
            (!row.native_parent_id.is_empty()).then(|| row.native_parent_id.clone()),
        ),
        _ => {
            return Err(NuonoError::DatabaseQuery(format!(
                "不支持的订阅目标类型: {}",
                row.target_kind
            )));
        }
    };
    target.preferred_instance_id = row.preferred_instance_id.clone();
    target.preferred_bot_id = row.preferred_bot_id.clone();
    Ok(target)
}

fn to_sdk_subscription(row: DbSubscription) -> NuonoResult<Subscription> {
    let target = to_sdk_target(&row)?;
    let resolved = Some(synthesize_test_route(&target));
    let data = serde_json::from_str::<Value>(&row.data_json)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    Ok(Subscription::from_parts(
        row.id,
        row.topic,
        row.subject_key,
        row.subject_label,
        row.group_id,
        row.owner_user_id,
        target,
        resolved,
        row.enabled,
        row.pause_reason,
        data,
        row.revision,
        row.delivery_cursor,
        row.last_delivered_at_ms,
        row.consecutive_failures,
        row.last_error,
        row.created_at_ms,
        row.updated_at_ms,
    ))
}

struct SqliteSubscriptionsPort {
    db: nuono_storage::Database,
    plugin_id: String,
}

impl SqliteSubscriptionsPort {
    async fn resolve_or_ensure_group(
        &self,
        target: &SubscriptionTarget,
        conversation: Option<&ConversationRef>,
    ) -> NuonoResult<i64> {
        if let Some(conv) = conversation
            && let Some(identity) = GroupIdentity::from_conversation(conv)?
        {
            return Ok(self.db.ensure_group(&identity, "").await?.id);
        }
        if let Some(existing) = self
            .db
            .find_group_for_subscription_target(
                to_db_target_kind(target.kind),
                &target.platform,
                &target.namespace,
                &target.native_parent_id,
                &target.native_target_id,
            )
            .await?
        {
            return Ok(existing.id);
        }
        let conversation_kind = match target.kind {
            SdkTargetKind::Group => "group:native",
            SdkTargetKind::Channel => "channel:native",
            _ => {
                return Err(NuonoError::Validation("群组订阅目标类型无效".into()));
            }
        };
        let identity = GroupIdentity {
            platform: canonical_platform(&target.platform),
            namespace: target.namespace.trim().to_owned(),
            conversation_kind: conversation_kind.to_owned(),
            native_parent_id: target.native_parent_id.trim().to_owned(),
            native_group_id: target.native_target_id.trim().to_owned(),
        };
        Ok(self.db.ensure_group(&identity, "").await?.id)
    }

    async fn find_group_id(
        &self,
        target: &SubscriptionTarget,
        conversation: Option<&ConversationRef>,
    ) -> NuonoResult<Option<i64>> {
        if let Some(conv) = conversation
            && let Some(group) = self.db.group_for_conversation(conv).await?
        {
            return Ok(Some(group.id));
        }
        Ok(self
            .db
            .find_group_for_subscription_target(
                to_db_target_kind(target.kind),
                &target.platform,
                &target.namespace,
                &target.native_parent_id,
                &target.native_target_id,
            )
            .await?
            .map(|group| group.id))
    }

    async fn owned_row(&self, id: i64) -> NuonoResult<Option<DbSubscription>> {
        let Some(row) = self.db.plugin_subscription_by_id(id).await? else {
            return Ok(None);
        };
        Ok((row.plugin_id == self.plugin_id).then_some(row))
    }

    fn filter(&self, query: SubscriptionQuery, enabled: Option<bool>) -> SubscriptionFilter {
        SubscriptionFilter {
            plugin_id: Some(self.plugin_id.clone()),
            topic: query.topic,
            subject_key: query.subject_key,
            scope: query.scope.map(to_db_scope),
            group_id: query.group_id,
            owner_user_id: query.owner_user_id,
            enabled,
            after_id: query.after_id,
            limit: query.limit,
        }
    }
}

#[async_trait::async_trait]
impl PluginSubscriptionsPort for SqliteSubscriptionsPort {
    async fn subscribe(&self, request: SubscriptionRequest) -> NuonoResult<Subscription> {
        let data_json = serde_json::to_string(&request.data)?;
        let is_user_scoped = request.owner_user_id.is_some() || request.owner_identity.is_some();
        let row = if is_user_scoped {
            let owner_user_id = match (request.owner_user_id, request.owner_identity.as_ref()) {
                (Some(uid), _) => self.db.resolve_canonical_user_id(uid).await?,
                (None, Some(identity)) => {
                    self.db
                        .resolve_or_provision_identity(identity, None)
                        .await?
                        .user_id
                }
                (None, None) => unreachable!(),
            };
            let group_id = if request.target.kind == SdkTargetKind::Private {
                None
            } else {
                Some(
                    self.resolve_or_ensure_group(&request.target, request.conversation.as_ref())
                        .await?,
                )
            };
            self.db
                .upsert_user_subscription(&UpsertUserSubscription {
                    plugin_id: self.plugin_id.clone(),
                    topic: request.topic,
                    subject_key: request.subject_key,
                    subject_label: request.subject_label,
                    owner_user_id,
                    group_id,
                    target_kind: to_db_target_kind(request.target.kind),
                    platform: canonical_platform(&request.target.platform),
                    namespace: request.target.namespace,
                    native_parent_id: request.target.native_parent_id,
                    native_target_id: request.target.native_target_id,
                    preferred_instance_id: request.target.preferred_instance_id,
                    preferred_bot_id: request.target.preferred_bot_id,
                    data_json,
                })
                .await?
        } else {
            if request.target.kind == SdkTargetKind::Private {
                return Err(NuonoError::Validation(
                    "群级共享订阅不支持私聊投递目标".into(),
                ));
            }
            let group_id = self
                .resolve_or_ensure_group(&request.target, request.conversation.as_ref())
                .await?;
            self.db
                .upsert_group_subscription(&UpsertGroupSubscription {
                    plugin_id: self.plugin_id.clone(),
                    topic: request.topic,
                    subject_key: request.subject_key,
                    subject_label: request.subject_label,
                    group_id,
                    target_kind: to_db_target_kind(request.target.kind),
                    platform: canonical_platform(&request.target.platform),
                    namespace: request.target.namespace,
                    native_parent_id: request.target.native_parent_id,
                    native_target_id: request.target.native_target_id,
                    preferred_instance_id: request.target.preferred_instance_id,
                    preferred_bot_id: request.target.preferred_bot_id,
                    data_json,
                })
                .await?
        };
        to_sdk_subscription(row)
    }

    async fn unsubscribe_group(
        &self,
        topic: &str,
        subject_key: &str,
        target: &SubscriptionTarget,
        conversation: Option<&ConversationRef>,
    ) -> NuonoResult<bool> {
        let Some(group_id) = self.find_group_id(target, conversation).await? else {
            return Ok(false);
        };
        self.db
            .delete_group_subscription(&self.plugin_id, topic, subject_key, group_id)
            .await
    }

    async fn unsubscribe_user(
        &self,
        topic: &str,
        subject_key: &str,
        owner_user_id: Option<i64>,
        owner_identity: Option<&IdentityRef>,
        target: &SubscriptionTarget,
    ) -> NuonoResult<bool> {
        let uid = match (owner_user_id, owner_identity) {
            (Some(id), _) => self.db.resolve_canonical_user_id(id).await?,
            (None, Some(identity)) => match self.db.find_identity_user(identity).await? {
                Some(resolved) => resolved.user_id,
                None => return Ok(false),
            },
            (None, None) => {
                return Err(NuonoError::Validation(
                    "取消个人订阅必须提供用户 ID 或平台用户身份".into(),
                ));
            }
        };
        let platform = canonical_platform(&target.platform);
        self.db
            .delete_user_subscription(&UserSubscriptionKeyRef {
                plugin_id: &self.plugin_id,
                topic,
                subject_key,
                owner_user_id: uid,
                target_kind: to_db_target_kind(target.kind),
                platform: &platform,
                namespace: &target.namespace,
                native_parent_id: &target.native_parent_id,
                native_target_id: &target.native_target_id,
            })
            .await
    }

    async fn remove_by_id(&self, id: i64) -> NuonoResult<bool> {
        if self.owned_row(id).await?.is_none() {
            return Ok(false);
        }
        self.db.delete_plugin_subscription_by_id(id).await
    }

    async fn remove_by_subject(
        &self,
        topic: Option<&str>,
        subject_key: &str,
        owner_user_id: Option<i64>,
    ) -> NuonoResult<u64> {
        self.db
            .delete_plugin_subscriptions_by_subject(
                &self.plugin_id,
                topic,
                subject_key,
                owner_user_id,
            )
            .await
    }

    async fn deliverable(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        let rows = self
            .db
            .list_plugin_subscriptions(&self.filter(query, Some(true)))
            .await?;
        rows.into_iter().map(to_sdk_subscription).collect()
    }

    async fn list_all(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        let rows = self
            .db
            .list_plugin_subscriptions(&self.filter(query, None))
            .await?;
        rows.into_iter().map(to_sdk_subscription).collect()
    }

    async fn pause(&self, id: i64, reason: Option<String>) -> NuonoResult<Option<Subscription>> {
        if self.owned_row(id).await?.is_none() {
            return Ok(None);
        }
        self.db
            .set_plugin_subscription_state(id, SubscriptionStateChange::Pause { reason })
            .await?
            .map(to_sdk_subscription)
            .transpose()
    }

    async fn resume(&self, id: i64) -> NuonoResult<Option<Subscription>> {
        if self.owned_row(id).await?.is_none() {
            return Ok(None);
        }
        self.db
            .set_plugin_subscription_state(id, SubscriptionStateChange::Enable)
            .await?
            .map(to_sdk_subscription)
            .transpose()
    }

    async fn mark_delivered(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: SdkCursorMatch,
        next_cursor: Option<String>,
    ) -> NuonoResult<bool> {
        if self.owned_row(id).await?.is_none() {
            return Ok(false);
        }
        let cursor = match &expected_cursor {
            SdkCursorMatch::Any => DbCursorMatch::Any,
            SdkCursorMatch::Unset => DbCursorMatch::Unset,
            SdkCursorMatch::Exact(val) => DbCursorMatch::Exact(val.as_str()),
            _ => DbCursorMatch::Any,
        };
        self.db
            .record_subscription_delivery_success(
                id,
                expected_revision,
                cursor,
                next_cursor.as_deref(),
            )
            .await
    }

    async fn mark_failed(
        &self,
        id: i64,
        expected_revision: i64,
        error_message: String,
        policy: DeliveryFailurePolicy,
    ) -> NuonoResult<SdkDeliveryFailureOutcome> {
        if self.owned_row(id).await?.is_none() {
            return Ok(SdkDeliveryFailureOutcome::new(false, 0, false));
        }
        let out = self
            .db
            .record_subscription_delivery_failure(
                id,
                expected_revision,
                &error_message,
                policy.auto_pause_after,
                policy.pause_reason.as_deref(),
            )
            .await?;
        Ok(SdkDeliveryFailureOutcome::new(
            out.updated,
            out.consecutive_failures,
            out.auto_paused,
        ))
    }
}

#[derive(Debug, Default)]
struct MemorySubscriptionsInner {
    next_id: i64,
    rows: Vec<MemoryRow>,
}

#[derive(Debug, Clone)]
struct MemoryRow {
    plugin_id: String,
    sub: Subscription,
}

/// 纯内存模式测试宿主共享的轻量订阅状态表。
#[derive(Debug, Clone, Default)]
pub(crate) struct MemorySubscriptions(Arc<Mutex<MemorySubscriptionsInner>>);

struct MemorySubscriptionsPort {
    store: MemorySubscriptions,
    plugin_id: String,
}

fn memory_owner_id(
    owner_user_id: Option<i64>,
    owner_identity: Option<&IdentityRef>,
) -> Option<i64> {
    if let Some(uid) = owner_user_id {
        return Some(uid);
    }
    owner_identity.map(|identity| {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        identity.platform().as_str().hash(&mut hasher);
        identity.value().as_str().hash(&mut hasher);
        (hasher.finish() & 0x7FFF_FFFF) as i64 + 1
    })
}

fn memory_group_id(target: &SubscriptionTarget) -> Option<i64> {
    if target.kind == SdkTargetKind::Private {
        return None;
    }
    if let Ok(num) = target.native_target_id.parse::<i64>()
        && num > 0
    {
        return Some(num);
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    canonical_platform(&target.platform).hash(&mut hasher);
    target.namespace.hash(&mut hasher);
    target.native_parent_id.hash(&mut hasher);
    target.native_target_id.hash(&mut hasher);
    Some((hasher.finish() & 0x7FFF_FFFF) as i64 + 1)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[async_trait::async_trait]
impl PluginSubscriptionsPort for MemorySubscriptionsPort {
    async fn subscribe(&self, request: SubscriptionRequest) -> NuonoResult<Subscription> {
        let mut target = request.target;
        target.platform = canonical_platform(&target.platform);
        let owner_user_id = memory_owner_id(request.owner_user_id, request.owner_identity.as_ref());
        let group_id = memory_group_id(&target);
        if owner_user_id.is_none() && group_id.is_none() {
            return Err(NuonoError::Validation(
                "群级共享订阅不支持私聊投递目标".into(),
            ));
        }

        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let now = now_millis();
        let resolved = Some(synthesize_test_route(&target));
        if let Some(existing) = guard.rows.iter_mut().find(|row| {
            row.plugin_id == self.plugin_id
                && row.sub.topic == request.topic
                && row.sub.subject_key == request.subject_key
                && row.sub.owner_user_id == owner_user_id
                && if owner_user_id.is_none() {
                    row.sub.group_id == group_id
                } else {
                    row.sub.target.kind == target.kind
                        && row.sub.target.platform == target.platform
                        && row.sub.target.namespace == target.namespace
                        && row.sub.target.native_parent_id == target.native_parent_id
                        && row.sub.target.native_target_id == target.native_target_id
                }
        }) {
            if !request.subject_label.is_empty() {
                existing.sub.subject_label = request.subject_label;
            }
            existing.sub.target = target;
            existing.sub.resolved_target = resolved;
            existing.sub.enabled = true;
            existing.sub.pause_reason = None;
            existing.sub.data = request.data;
            existing.sub.revision += 1;
            existing.sub.consecutive_failures = 0;
            existing.sub.last_error = None;
            existing.sub.updated_at_ms = now;
            return Ok(existing.sub.clone());
        }

        guard.next_id += 1;
        let id = guard.next_id;
        let sub = Subscription::from_parts(
            id,
            request.topic,
            request.subject_key,
            request.subject_label,
            group_id,
            owner_user_id,
            target,
            resolved,
            true,
            None,
            request.data,
            1,
            None,
            None,
            0,
            None,
            now,
            now,
        );
        guard.rows.push(MemoryRow {
            plugin_id: self.plugin_id.clone(),
            sub: sub.clone(),
        });
        Ok(sub)
    }

    async fn unsubscribe_group(
        &self,
        topic: &str,
        subject_key: &str,
        target: &SubscriptionTarget,
        _conversation: Option<&ConversationRef>,
    ) -> NuonoResult<bool> {
        let group_id = memory_group_id(target);
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.rows.len();
        guard.rows.retain(|row| {
            !(row.plugin_id == self.plugin_id
                && row.sub.topic == topic
                && row.sub.subject_key == subject_key
                && row.sub.owner_user_id.is_none()
                && row.sub.group_id == group_id)
        });
        Ok(guard.rows.len() < before)
    }

    async fn unsubscribe_user(
        &self,
        topic: &str,
        subject_key: &str,
        owner_user_id: Option<i64>,
        owner_identity: Option<&IdentityRef>,
        target: &SubscriptionTarget,
    ) -> NuonoResult<bool> {
        let uid = memory_owner_id(owner_user_id, owner_identity);
        let platform = canonical_platform(&target.platform);
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.rows.len();
        guard.rows.retain(|row| {
            !(row.plugin_id == self.plugin_id
                && row.sub.topic == topic
                && row.sub.subject_key == subject_key
                && row.sub.owner_user_id == uid
                && row.sub.target.kind == target.kind
                && row.sub.target.platform == platform
                && row.sub.target.namespace == target.namespace
                && row.sub.target.native_parent_id == target.native_parent_id
                && row.sub.target.native_target_id == target.native_target_id)
        });
        Ok(guard.rows.len() < before)
    }

    async fn remove_by_id(&self, id: i64) -> NuonoResult<bool> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.rows.len();
        guard
            .rows
            .retain(|row| !(row.plugin_id == self.plugin_id && row.sub.id == id));
        Ok(guard.rows.len() < before)
    }

    async fn remove_by_subject(
        &self,
        topic: Option<&str>,
        subject_key: &str,
        owner_user_id: Option<i64>,
    ) -> NuonoResult<u64> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.rows.len();
        guard.rows.retain(|row| {
            !(row.plugin_id == self.plugin_id
                && row.sub.subject_key == subject_key
                && topic.is_none_or(|t| row.sub.topic == t)
                && owner_user_id.is_none_or(|u| row.sub.owner_user_id == Some(u)))
        });
        Ok((before - guard.rows.len()) as u64)
    }

    async fn deliverable(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        self.filter_rows(query, Some(true))
    }

    async fn list_all(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        self.filter_rows(query, None)
    }

    async fn pause(&self, id: i64, reason: Option<String>) -> NuonoResult<Option<Subscription>> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(row) = guard
            .rows
            .iter_mut()
            .find(|r| r.plugin_id == self.plugin_id && r.sub.id == id)
        else {
            return Ok(None);
        };
        row.sub.enabled = false;
        row.sub.pause_reason = reason;
        row.sub.revision += 1;
        row.sub.updated_at_ms = now_millis();
        Ok(Some(row.sub.clone()))
    }

    async fn resume(&self, id: i64) -> NuonoResult<Option<Subscription>> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(row) = guard
            .rows
            .iter_mut()
            .find(|r| r.plugin_id == self.plugin_id && r.sub.id == id)
        else {
            return Ok(None);
        };
        row.sub.enabled = true;
        row.sub.pause_reason = None;
        row.sub.consecutive_failures = 0;
        row.sub.last_error = None;
        row.sub.revision += 1;
        row.sub.updated_at_ms = now_millis();
        Ok(Some(row.sub.clone()))
    }

    async fn mark_delivered(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: SdkCursorMatch,
        next_cursor: Option<String>,
    ) -> NuonoResult<bool> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(row) = guard
            .rows
            .iter_mut()
            .find(|r| r.plugin_id == self.plugin_id && r.sub.id == id)
        else {
            return Ok(false);
        };
        if !row.sub.enabled || row.sub.revision != expected_revision {
            return Ok(false);
        }
        let cursor_ok = match &expected_cursor {
            SdkCursorMatch::Any => true,
            SdkCursorMatch::Unset => row.sub.delivery_cursor.is_none(),
            SdkCursorMatch::Exact(val) => row.sub.delivery_cursor.as_deref() == Some(val.as_str()),
            _ => true,
        };
        if !cursor_ok {
            return Ok(false);
        }
        if let Some(next) = next_cursor {
            row.sub.delivery_cursor = Some(next);
        }
        row.sub.last_delivered_at_ms = Some(now_millis());
        row.sub.consecutive_failures = 0;
        row.sub.last_error = None;
        Ok(true)
    }

    async fn mark_failed(
        &self,
        id: i64,
        expected_revision: i64,
        error_message: String,
        policy: DeliveryFailurePolicy,
    ) -> NuonoResult<SdkDeliveryFailureOutcome> {
        let mut guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(row) = guard
            .rows
            .iter_mut()
            .find(|r| r.plugin_id == self.plugin_id && r.sub.id == id)
        else {
            return Ok(SdkDeliveryFailureOutcome::new(false, 0, false));
        };
        if !row.sub.enabled || row.sub.revision != expected_revision {
            return Ok(SdkDeliveryFailureOutcome::new(
                false,
                row.sub.consecutive_failures,
                false,
            ));
        }
        row.sub.consecutive_failures += 1;
        row.sub.last_error = Some(error_message);
        let auto_paused = policy.auto_pause_after.is_some_and(|threshold| {
            threshold > 0 && row.sub.consecutive_failures >= i64::from(threshold)
        });
        if auto_paused {
            row.sub.enabled = false;
            row.sub.pause_reason = policy
                .pause_reason
                .or_else(|| Some("连续投递失败自动暂停".into()));
            row.sub.revision += 1;
            row.sub.updated_at_ms = now_millis();
        }
        Ok(SdkDeliveryFailureOutcome::new(
            true,
            row.sub.consecutive_failures,
            auto_paused,
        ))
    }
}

impl MemorySubscriptionsPort {
    fn filter_rows(
        &self,
        query: SubscriptionQuery,
        enabled: Option<bool>,
    ) -> NuonoResult<Vec<Subscription>> {
        let guard = self.store.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows: Vec<Subscription> = guard
            .rows
            .iter()
            .filter(|row| row.plugin_id == self.plugin_id)
            .map(|row| &row.sub)
            .filter(|sub| enabled.is_none_or(|flag| sub.enabled == flag))
            .filter(|sub| query.topic.as_deref().is_none_or(|t| sub.topic == t))
            .filter(|sub| {
                query
                    .subject_key
                    .as_deref()
                    .is_none_or(|k| sub.subject_key == k)
            })
            .filter(|sub| match query.scope {
                Some(SdkScope::Group) => sub.owner_user_id.is_none(),
                Some(SdkScope::User) => sub.owner_user_id.is_some(),
                _ => true,
            })
            .filter(|sub| query.group_id.is_none_or(|g| sub.group_id == Some(g)))
            .filter(|sub| {
                query
                    .owner_user_id
                    .is_none_or(|u| sub.owner_user_id == Some(u))
            })
            .filter(|sub| query.after_id.is_none_or(|after| sub.id > after))
            .cloned()
            .collect();
        rows.sort_by_key(|sub| sub.id);
        if let Some(limit) = query.limit {
            rows.truncate(limit as usize);
        }
        Ok(rows)
    }
}
