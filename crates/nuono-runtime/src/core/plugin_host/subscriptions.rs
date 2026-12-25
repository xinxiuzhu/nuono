//! 宿主治理的插件订阅端口实现（策略门控、跨平台身份校验与在线 Bot 动态路由解析）。

use std::collections::HashMap;
use std::sync::Arc;

use nuono_domain::{ConversationRef, IdentityRef, Platform};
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

use crate::core::RuntimeActionRouter;
use crate::db::Database;

/// 为指定插件构造受宿主治理与隔离约束的订阅能力句柄。
pub(super) fn for_plugin(
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
    plugin_id: &str,
) -> Subscriptions {
    Subscriptions::from_port(Arc::new(HostSubscriptions {
        db,
        action_router,
        plugin_id: plugin_id.to_owned(),
    }))
}

struct HostSubscriptions {
    db: Database,
    action_router: Arc<RuntimeActionRouter>,
    plugin_id: String,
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

fn to_sdk_subscription(
    row: DbSubscription,
    resolved_target: Option<RuntimeMessageTarget>,
) -> NuonoResult<Subscription> {
    let target = to_sdk_target(&row)?;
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
        resolved_target,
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

/// 结合当前在线连接列表与群内 Bot 归属表，按四级优先级为订阅解析可用的在线投递目标。
///
/// 1. 精确命中 `preferred_instance_id` + `preferred_bot_id`；
/// 2. 命中 `preferred_bot_id`（实例重建/重命名后平滑迁移）或唯一匹配的 `preferred_instance_id`；
/// 3. 命中 `nuono_group_bots` 中登记在目标群内的任一在线 Bot；
/// 4. 该平台当前仅存在唯一一台在线 Bot 时直接兜底使用；多台在线且无匹配时保守返回 `None`。
pub(crate) fn resolve_delivery_route(
    row: &DbSubscription,
    connected_routes: &[RuntimeBotRoute],
    group_bots: Option<&[(String, String)]>,
) -> Option<RuntimeMessageTarget> {
    let sub_platform = canonical_platform(&row.platform);
    let platform_routes: Vec<&RuntimeBotRoute> = connected_routes
        .iter()
        .filter(|route| canonical_platform(&route.platform) == sub_platform)
        .collect();
    if platform_routes.is_empty() {
        return None;
    }

    let chosen = select_route(row, &sub_platform, &platform_routes, group_bots)?;
    let target = to_sdk_target(row).ok()?;
    Some(target.to_runtime_target(chosen.clone()))
}

fn select_route<'a>(
    row: &DbSubscription,
    sub_platform: &str,
    platform_routes: &[&'a RuntimeBotRoute],
    group_bots: Option<&[(String, String)]>,
) -> Option<&'a RuntimeBotRoute> {
    if let (Some(inst), Some(bot_id)) = (
        row.preferred_instance_id.as_deref(),
        row.preferred_bot_id.as_deref(),
    ) && let Some(exact) = platform_routes
        .iter()
        .copied()
        .find(|route| route.instance_id == inst && route.bot_self_id == bot_id)
    {
        return Some(exact);
    }

    if let Some(bot_id) = row.preferred_bot_id.as_deref()
        && let Some(by_bot) = platform_routes
            .iter()
            .copied()
            .find(|route| route.bot_self_id == bot_id)
    {
        return Some(by_bot);
    }

    if let Some(inst) = row.preferred_instance_id.as_deref() {
        let mut by_inst = platform_routes
            .iter()
            .copied()
            .filter(|route| route.instance_id == inst);
        if let Some(first) = by_inst.next()
            && by_inst.next().is_none()
        {
            return Some(first);
        }
    }

    if row.group_id.is_some()
        && let Some(bots) = group_bots
        && let Some(in_group) = platform_routes.iter().copied().find(|route| {
            bots.iter()
                .any(|(platform, bot_id)| platform == sub_platform && bot_id == &route.bot_self_id)
        })
    {
        return Some(in_group);
    }

    if platform_routes.len() == 1 {
        return Some(platform_routes[0]);
    }

    None
}

impl HostSubscriptions {
    async fn resolve_or_ensure_group(
        &self,
        target: &SubscriptionTarget,
        conversation: Option<&ConversationRef>,
    ) -> NuonoResult<i64> {
        if let Some(conv) = conversation
            && let Some(identity) = GroupIdentity::from_conversation(conv)?
        {
            let group = self.db.ensure_group(&identity, "").await?;
            return Ok(group.id);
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
            SdkTargetKind::Private => {
                return Err(NuonoError::Validation("私聊目标无法映射到规范群组".into()));
            }
            _ => {
                return Err(NuonoError::Validation("不支持的群组订阅目标类型".into()));
            }
        };
        let identity = GroupIdentity {
            platform: canonical_platform(&target.platform),
            namespace: target.namespace.trim().to_owned(),
            conversation_kind: conversation_kind.to_owned(),
            native_parent_id: target.native_parent_id.trim().to_owned(),
            native_group_id: target.native_target_id.trim().to_owned(),
        };
        let group = self.db.ensure_group(&identity, "").await?;
        Ok(group.id)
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
        let found = self
            .db
            .find_group_for_subscription_target(
                to_db_target_kind(target.kind),
                &target.platform,
                &target.namespace,
                &target.native_parent_id,
                &target.native_target_id,
            )
            .await?;
        Ok(found.map(|group| group.id))
    }

    async fn resolve_owned_row(&self, id: i64) -> NuonoResult<Option<DbSubscription>> {
        let Some(row) = self.db.plugin_subscription_by_id(id).await? else {
            return Ok(None);
        };
        if row.plugin_id != self.plugin_id {
            return Ok(None);
        }
        Ok(Some(row))
    }

    async fn hydrate_single(&self, row: DbSubscription) -> NuonoResult<Subscription> {
        let connected = self.action_router.connected_routes();
        let group_bots = if let Some(group_id) = row.group_id {
            let ctx = self
                .db
                .subscription_delivery_context(&self.plugin_id, &[group_id], &[])
                .await?;
            ctx.group_bots.get(&group_id).cloned()
        } else {
            None
        };
        let resolved = resolve_delivery_route(&row, &connected, group_bots.as_deref());
        to_sdk_subscription(row, resolved)
    }

    fn build_filter(&self, query: SubscriptionQuery, enabled: Option<bool>) -> SubscriptionFilter {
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
impl PluginSubscriptionsPort for HostSubscriptions {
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

        // 顺手补录在群机器人归属，便于多 Bot 环境下立即具备故障转移路由信息。
        if let (Some(group_id), Some(bot_id)) = (row.group_id, row.preferred_bot_id.as_deref()) {
            let _ = self
                .db
                .record_group_bot(group_id, &row.platform, bot_id)
                .await;
        }

        self.hydrate_single(row).await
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
        if self.resolve_owned_row(id).await?.is_none() {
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
        let owner_user_id = match owner_user_id {
            Some(uid) => Some(self.db.resolve_canonical_user_id(uid).await?),
            None => None,
        };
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
        let policy = match self.db.plugin_policy(&self.plugin_id).await {
            Ok(policy) => policy,
            Err(NuonoError::PluginNotFound(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        if !policy.enabled {
            return Ok(Vec::new());
        }
        let is_service = policy.plugin_role == nuono_app::plugin_role::PluginRole::Service.as_str();
        let scope = self.db.plugin_access_scope(&self.plugin_id).await?;

        let filter = self.build_filter(query, Some(true));
        let rows = self.db.list_plugin_subscriptions(&filter).await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let group_ids: Vec<i64> = rows.iter().filter_map(|row| row.group_id).collect();
        let user_ids: Vec<i64> = rows.iter().filter_map(|row| row.owner_user_id).collect();
        let ctx = self
            .db
            .subscription_delivery_context(&self.plugin_id, &group_ids, &user_ids)
            .await?;
        let connected_routes = self.action_router.connected_routes();
        let mut entitlement_cache: HashMap<i64, bool> = HashMap::new();
        let mut deliverable = Vec::with_capacity(rows.len());

        for row in rows {
            if let Some(group_id) = row.group_id {
                if ctx.groups_enabled.get(&group_id) != Some(&true) {
                    continue;
                }
                if !is_service {
                    if !scope.allows_group(group_id) {
                        continue;
                    }
                    if policy.allow_group_overrides
                        && ctx.disabled_override_groups.contains(&group_id)
                    {
                        continue;
                    }
                    let active = match entitlement_cache.get(&group_id).copied() {
                        Some(cached) => cached,
                        None => {
                            let val = nuono_app::entitlement::is_group_active(group_id).await;
                            entitlement_cache.insert(group_id, val);
                            val
                        }
                    };
                    if !active {
                        continue;
                    }
                }
            }

            if let Some(user_id) = row.owner_user_id {
                if !ctx.active_users.contains(&user_id) {
                    continue;
                }
                let is_private = row.target_kind == DbTargetKind::Private.as_str();
                if !is_service {
                    if is_private && !scope.allows_direct(Some(user_id)) {
                        continue;
                    }
                    if policy.allow_user_overrides && ctx.disabled_override_users.contains(&user_id)
                    {
                        continue;
                    }
                }
                // 防私聊换绑越权泄密：仅当目标外部平台账号仍归属于该订阅主体账号时才允许投递。
                if is_private
                    && !ctx.user_identities.contains(&(
                        user_id,
                        canonical_platform(&row.platform),
                        row.namespace.clone(),
                        row.native_target_id.clone(),
                    ))
                {
                    continue;
                }
            }

            let group_bots = row
                .group_id
                .and_then(|group_id| ctx.group_bots.get(&group_id).map(Vec::as_slice));
            let Some(resolved) = resolve_delivery_route(&row, &connected_routes, group_bots) else {
                continue;
            };
            deliverable.push(to_sdk_subscription(row, Some(resolved))?);
        }

        Ok(deliverable)
    }

    async fn list_all(&self, query: SubscriptionQuery) -> NuonoResult<Vec<Subscription>> {
        let filter = self.build_filter(query, None);
        let rows = self.db.list_plugin_subscriptions(&filter).await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let group_ids: Vec<i64> = rows.iter().filter_map(|row| row.group_id).collect();
        let ctx = self
            .db
            .subscription_delivery_context(&self.plugin_id, &group_ids, &[])
            .await?;
        let connected_routes = self.action_router.connected_routes();
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let group_bots = row
                .group_id
                .and_then(|group_id| ctx.group_bots.get(&group_id).map(Vec::as_slice));
            let resolved = resolve_delivery_route(&row, &connected_routes, group_bots);
            out.push(to_sdk_subscription(row, resolved)?);
        }
        Ok(out)
    }

    async fn pause(&self, id: i64, reason: Option<String>) -> NuonoResult<Option<Subscription>> {
        if self.resolve_owned_row(id).await?.is_none() {
            return Ok(None);
        }
        let Some(updated) = self
            .db
            .set_plugin_subscription_state(id, SubscriptionStateChange::Pause { reason })
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(self.hydrate_single(updated).await?))
    }

    async fn resume(&self, id: i64) -> NuonoResult<Option<Subscription>> {
        if self.resolve_owned_row(id).await?.is_none() {
            return Ok(None);
        }
        let Some(updated) = self
            .db
            .set_plugin_subscription_state(id, SubscriptionStateChange::Enable)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(self.hydrate_single(updated).await?))
    }

    async fn mark_delivered(
        &self,
        id: i64,
        expected_revision: i64,
        expected_cursor: SdkCursorMatch,
        next_cursor: Option<String>,
    ) -> NuonoResult<bool> {
        if self.resolve_owned_row(id).await?.is_none() {
            return Ok(false);
        }
        let cursor_match = match &expected_cursor {
            SdkCursorMatch::Any => DbCursorMatch::Any,
            SdkCursorMatch::Unset => DbCursorMatch::Unset,
            SdkCursorMatch::Exact(val) => DbCursorMatch::Exact(val.as_str()),
            _ => DbCursorMatch::Any,
        };
        self.db
            .record_subscription_delivery_success(
                id,
                expected_revision,
                cursor_match,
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
        if self.resolve_owned_row(id).await?.is_none() {
            return Ok(SdkDeliveryFailureOutcome::new(false, 0, false));
        }
        let outcome = self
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
            outcome.updated,
            outcome.consecutive_failures,
            outcome.auto_paused,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::RuntimeActionSink;
    use nuono_app::plugin_scope::{PluginAccessScope, PluginScopeMode};
    use nuono_domain::{IdentityKind, IdentityScheme};
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    use serde_json::json;

    struct DummySink;

    #[async_trait::async_trait]
    impl RuntimeActionSink for DummySink {
        async fn send_action(&self, _action: Value) -> crate::error::Result<()> {
            Ok(())
        }

        async fn call_action(&self, _action: Value) -> crate::error::Result<Value> {
            Ok(Value::Null)
        }
    }

    fn sql_bool(backend: DbBackend, value: bool) -> sea_orm::Value {
        if backend == DbBackend::Postgres {
            value.into()
        } else {
            i64::from(value).into()
        }
    }

    async fn seed_plugin(db: &Database, plugin_id: &str) {
        db.sync_plugin(plugin_id, "1.0.0", &json!({}))
            .await
            .unwrap();
        db.set_plugin_enabled(plugin_id, true).await.unwrap();
    }

    #[tokio::test]
    async fn deliverable_enforces_group_scope_override_and_dynamic_route_fallback() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "plugin_a").await;
        seed_plugin(&db, "plugin_b").await;

        let router = Arc::new(RuntimeActionRouter::new());
        let subs_a = for_plugin(db.clone(), router.clone(), "plugin_a");
        let subs_b = for_plugin(db.clone(), router.clone(), "plugin_b");

        let g1 = db
            .ensure_group(&GroupIdentity::onebot("50001"), "正常群")
            .await
            .unwrap();
        let g2 = db
            .ensure_group(&GroupIdentity::onebot("50002"), "停用群")
            .await
            .unwrap();
        let g3 = db
            .ensure_group(&GroupIdentity::onebot("50003"), "关闭插件群")
            .await
            .unwrap();

        let target1 = SubscriptionTarget::group("onebot", "", "50001")
            .with_preferred_route(&RuntimeBotRoute::new("onebot", "inst-old", "bot-offline"));
        let target2 = SubscriptionTarget::group("onebot", "", "50002")
            .with_preferred_route(&RuntimeBotRoute::new("onebot", "inst-1", "bot-online"));
        let target3 = SubscriptionTarget::group("onebot", "", "50003")
            .with_preferred_route(&RuntimeBotRoute::new("onebot", "inst-1", "bot-online"));

        let s1 = subs_a
            .subscribe(
                SubscriptionRequest::for_user("daily", 0, target1.clone()).data_value(json!({})),
            )
            .await;
        assert!(s1.is_err(), "user_id=0 必须被拒绝");

        let s1 = subs_a
            .subscribe(
                SubscriptionRequest::for_group("daily", target1)
                    .unwrap()
                    .subject("", "日报"),
            )
            .await
            .unwrap();
        let _s2 = subs_a
            .subscribe(
                SubscriptionRequest::for_group("daily", target2)
                    .unwrap()
                    .subject("", "日报"),
            )
            .await
            .unwrap();
        let _s3 = subs_a
            .subscribe(
                SubscriptionRequest::for_group("daily", target3)
                    .unwrap()
                    .subject("", "日报"),
            )
            .await
            .unwrap();

        // 跨插件隔离：plugin_b 不能删除或暂停 plugin_a 的订阅。
        assert!(!subs_b.remove_by_id(s1.id).await.unwrap());
        assert!(subs_b.pause(s1.id, None).await.unwrap().is_none());

        // 停用 g2；在 g3 的插件覆盖中显式关闭 plugin_a；记录 bot-backup 在 g1 中。
        let backend = db.backend();
        let now = chrono::Utc::now().timestamp_millis();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_groups SET enabled = $1 WHERE id = $2",
                [sql_bool(backend, false), g2.id.into()],
            ))
            .await
            .unwrap();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "UPDATE nuono_plugins SET allow_group_overrides = $1 WHERE plugin_id = 'plugin_a'",
                [sql_bool(backend, true)],
            ))
            .await
            .unwrap();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO nuono_plugin_overrides (plugin_id, user_id, group_id, enabled, service_patch_json, config_patch_json, revision, created_at_ms, updated_at_ms) \
                 VALUES ('plugin_a', NULL, $1, $2, '{}', '{}', 1, $3, $3)",
                [g3.id.into(), sql_bool(backend, false), now.into()],
            ))
            .await
            .unwrap();
        db.record_group_bot(g1.id, "onebot", "bot-backup")
            .await
            .unwrap();

        // 尚无在线 Bot 时，deliverable 为空，且不触发熔断。
        assert!(subs_a.deliverable("daily").await.unwrap().is_empty());

        // 上线两台 Bot（bot-online 与 bot-backup），g1 首选 bot-offline 不在线，必须自动切换到在群的 bot-backup！
        router.register(
            RuntimeBotRoute::new("onebot", "inst-1", "bot-online"),
            Arc::new(DummySink),
        );
        router.register(
            RuntimeBotRoute::new("onebot", "inst-2", "bot-backup"),
            Arc::new(DummySink),
        );

        let list = subs_a.deliverable("daily").await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, s1.id);
        let resolved = list[0].resolved_target.as_ref().unwrap();
        assert_eq!(resolved.route.bot_self_id, "bot-backup");
        assert_eq!(resolved.route.instance_id, "inst-2");

        // 限制站点级准入范围为 Selected 且不包含 g1，deliverable 立即清零。
        db.save_plugin_access_scope(
            "plugin_a",
            &PluginAccessScope {
                group_scope: PluginScopeMode::Selected,
                allowed_group_ids: vec![g3.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(subs_a.deliverable("daily").await.unwrap().is_empty());

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn private_subscription_blocks_delivery_after_identity_rebind() {
        let db = crate::test_support::test_db(2).await;
        seed_plugin(&db, "wuwann").await;

        let router = Arc::new(RuntimeActionRouter::new());
        router.register(
            RuntimeBotRoute::new("onebot", "inst-1", "bot-1"),
            Arc::new(DummySink),
        );
        let subs = for_plugin(db.clone(), router, "wuwann");

        let qq_identity = IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Native,
            "666888",
            None::<String>,
        )
        .unwrap();
        let resolved = db
            .resolve_or_provision_identity(&qq_identity, Some("玩家甲"))
            .await
            .unwrap();
        let other_user = db
            .create_user(nuono_storage::db::NewUser {
                username: "other_owner".into(),
                email: Some("other@example.test".into()),
                password: "Pass123456!".into(),
                role: nuono_storage::db::ROLE_USER.into(),
                status: nuono_storage::db::STATUS_ACTIVE.into(),
                email_verified: true,
            })
            .await
            .unwrap();

        let sub = subs
            .subscribe(
                SubscriptionRequest::for_user(
                    "stamina",
                    resolved.user_id,
                    SubscriptionTarget::private("onebot", "", "666888"),
                )
                .subject("asia:1001", "UID 1001"),
            )
            .await
            .unwrap();
        assert_eq!(subs.deliverable("stamina").await.unwrap().len(), 1);

        // 模拟 QQ 666888 被解绑/换绑给另一个站内账号：宿主必须立即拦截旧用户的私聊推送，防止隐私泄露。
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                db.backend(),
                "UPDATE nuono_platform_identities SET user_id = $1 WHERE id = $2",
                [other_user.id.into(), resolved.identity_id.into()],
            ))
            .await
            .unwrap();
        assert!(subs.deliverable("stamina").await.unwrap().is_empty());

        // 订阅行仍保留在 list_all 中供排查或清理。
        assert_eq!(
            subs.list_all(SubscriptionQuery::for_topic("stamina"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(subs.remove_by_id(sub.id).await.unwrap());

        db.shutdown().await.unwrap();
    }
}
