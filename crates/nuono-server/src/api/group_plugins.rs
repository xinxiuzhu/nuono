//! 群级插件配置覆盖、定时推送订阅管理及多来源授权接口。
use crate::{
    AppState,
    api::{ApiReply, ApiResponse, input::ApiJson as Json},
};
use axum::extract::State;
use nuono_runtime::db::plugin_overrides::{OverridePatch, OverrideTarget};
use nuono_runtime::{auth::Capability, service::group_plugins as svc};
use serde::Deserialize;

pub async fn list(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<Vec<svc::GroupPluginState>> {
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    match svc::list_for_group(
        &state.db,
        &state.manager.plugin_host,
        &state.plugin_config,
        group_id,
        &actor,
    )
    .await
    {
        Ok(value) => ApiResponse::ok(value),
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub async fn save_config(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, name)): crate::api::input::ApiPath<(i64, String)>,
    Json(patch): Json<OverridePatch>,
) -> ApiReply<serde_json::Value> {
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    match svc::save_override(
        &state.db,
        &state.manager.plugin_host,
        &state.plugin_config,
        group_id,
        &name,
        &actor,
        patch,
    )
    .await
    {
        Ok(value) => ApiResponse::ok(serde_json::json!(value)),
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub async fn toggle(
    state: State<AppState>,
    caller: crate::api::input::ApiCaller,
    path: crate::api::input::ApiPath<(i64, String)>,
    body: Json<OverridePatch>,
) -> ApiReply<serde_json::Value> {
    save_config(state, caller, path, body).await
}

pub async fn clear_config(
    State(state): State<AppState>,
    caller: crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, name)): crate::api::input::ApiPath<(i64, String)>,
    Json(mut patch): Json<OverridePatch>,
) -> ApiReply<serde_json::Value> {
    let row = match state
        .db
        .plugin_override(&name, OverrideTarget::Group(group_id))
        .await
    {
        Ok(row) => row,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Some(row) = row {
        let parse = |raw: &str| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw)
                .map(|values| values.into_iter().map(|(key, _)| key).collect::<Vec<_>>())
        };
        patch.remove_config = match parse(&row.config_patch_json) {
            Ok(value) => value,
            Err(_) => return ApiResponse::bad_request("已保存配置格式无效"),
        };
        patch.remove_service = match parse(&row.service_patch_json) {
            Ok(value) => value,
            Err(_) => return ApiResponse::bad_request("已保存服务配置格式无效"),
        };
    }
    patch.set_config.clear();
    patch.set_service.clear();
    patch.set_enabled = None;
    patch.inherit_enabled = true;
    save_config(
        State(state),
        caller,
        crate::api::input::ApiPath((group_id, name)),
        Json(patch),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetGroupPluginScopeAccessBody {
    pub allowed: bool,
}

pub async fn set_scope_access(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, name)): crate::api::input::ApiPath<(i64, String)>,
    Json(body): Json<SetGroupPluginScopeAccessBody>,
) -> ApiReply<serde_json::Value> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    match svc::set_group_scope_access(
        &state.db,
        &state.manager.plugin_host,
        group_id,
        &name,
        body.allowed,
    )
    .await
    {
        Ok(scope) => {
            let _ = nuono_runtime::audit::record_event(
                &state.db,
                "plugin.group_scope_toggled",
                None,
                Some(caller.username.as_str()),
                serde_json::json!({
                    "plugin": name,
                    "group_id": group_id.to_string(),
                    "allowed": body.allowed,
                    "group_scope": scope.group_scope.as_str(),
                }),
            )
            .await;
            ApiResponse::ok(serde_json::json!({
                "group_scope": scope.group_scope,
                "scope_allowed": scope.allows_group(group_id),
            }))
        }
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/{group_id}/plugins", axum::routing::get(list))
        .route(
            "/{group_id}/plugins/{name}/toggle",
            axum::routing::post(toggle),
        )
        .route(
            "/{group_id}/plugins/{name}/scope",
            axum::routing::post(set_scope_access),
        )
        .route(
            "/{group_id}/plugins/{name}/config",
            axum::routing::post(save_config).delete(clear_config),
        )
        .route(
            "/{group_id}/subscriptions",
            axum::routing::get(list_subscriptions).post(create_subscription),
        )
        .route(
            "/{group_id}/subscriptions/{subscription_id}/toggle",
            axum::routing::post(toggle_subscription),
        )
        .route(
            "/{group_id}/subscriptions/{subscription_id}",
            axum::routing::delete(delete_subscription),
        )
        .route(
            "/{group_id}/authorizations",
            axum::routing::get(list_authorizations).post(grant_authorization),
        )
        .route(
            "/users/{user_id}/authorizations",
            axum::routing::get(list_user_authorizations),
        )
        .route(
            "/{group_id}/authorizations/{authorization_id}",
            axum::routing::delete(revoke_authorization),
        )
}

/// 群详情页订阅面板返回结构：包含本群当前订阅记录及可供一键开启的开关型主题目录。
#[derive(Debug, serde::Serialize)]
pub struct GroupSubscriptionsResponse {
    pub subscriptions: Vec<crate::api::subscriptions::SubscriptionView>,
    pub available_topics: Vec<crate::api::subscriptions::SubscriptionTopicCatalogItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateGroupToggleSubscriptionBody {
    pub plugin_id: String,
    pub topic: String,
}

/// 列出指定群的插件推送订阅记录及支持一键开启的群级订阅主题。
pub async fn list_subscriptions(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<GroupSubscriptionsResponse> {
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) = svc::ensure_group_settings_writable(&state.db, group_id, None, &actor).await
    {
        return ApiResponse::from_err(&error);
    }
    let group = match state.db.group_by_id(group_id).await {
        Ok(Some(group)) => group,
        Ok(None) => return ApiResponse::not_found("群对象不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let rows = match state
        .db
        .list_plugin_subscriptions(
            &nuono_runtime::db::plugin_subscriptions::SubscriptionFilter {
                group_id: Some(group.id),
                limit: Some(500),
                ..Default::default()
            },
        )
        .await
    {
        Ok(rows) => rows,
        Err(error) => return ApiResponse::from_err(&error),
    };

    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    let mut visible_rows = Vec::with_capacity(rows.len());
    for row in rows {
        if state
            .manager
            .plugin_host
            .plugin_role(&row.plugin_id)
            .await
            .is_service()
        {
            continue;
        }
        if svc::ensure_group_settings_writable(&state.db, group_id, Some(&row.plugin_id), &actor)
            .await
            .is_err()
        {
            continue;
        }
        visible_rows.push(row);
    }

    let redact_for = if matches!(
        actor.mode,
        nuono_app::configuration::ConfigurationMode::Administrator
    ) {
        None
    } else {
        Some(caller.user_id)
    };
    let subscriptions = match crate::api::subscriptions::hydrate_subscription_views(
        &state.db,
        &infos,
        visible_rows,
        redact_for,
    )
    .await
    {
        Ok(views) => views,
        Err(error) => return ApiResponse::from_err(&error),
    };

    let (target_kind, _) = crate::api::subscriptions::group_target_parts(&group);
    let sdk_kind = match target_kind {
        nuono_runtime::db::plugin_subscriptions::SubscriptionTargetKind::Channel => {
            nuono_plugin::SubscriptionTargetKind::Channel
        }
        _ => nuono_plugin::SubscriptionTargetKind::Group,
    };
    let mut available_topics = Vec::new();
    for item in crate::api::subscriptions::collect_topic_catalog(&infos, false) {
        if !item.supported_targets.contains(&sdk_kind) {
            continue;
        }
        if svc::ensure_group_settings_writable(&state.db, group_id, Some(&item.plugin_id), &actor)
            .await
            .is_err()
        {
            continue;
        }
        available_topics.push(item);
    }

    ApiResponse::ok(GroupSubscriptionsResponse {
        subscriptions,
        available_topics,
    })
}

/// 在指定群内直接开启一个无参数开关型（`Toggle`）插件订阅主题。
pub async fn create_subscription(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<CreateGroupToggleSubscriptionBody>,
) -> ApiReply<crate::api::subscriptions::SubscriptionView> {
    let plugin_id = body.plugin_id.trim();
    let topic = body.topic.trim();
    if plugin_id.is_empty() || topic.is_empty() {
        return ApiResponse::bad_request("plugin_id 与 topic 不能为空");
    }
    if state
        .manager
        .plugin_host
        .plugin_role(plugin_id)
        .await
        .is_service()
    {
        return ApiResponse::forbidden("底层服务插件不支持群级推送订阅管理");
    }
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) =
        svc::ensure_group_settings_writable(&state.db, group_id, Some(plugin_id), &actor).await
    {
        return ApiResponse::from_err(&error);
    }
    if !matches!(
        actor.mode,
        nuono_app::configuration::ConfigurationMode::Administrator
    ) && !nuono_app::entitlement::is_group_active(group_id).await
    {
        return ApiResponse::forbidden("当前群组服务未激活");
    }
    let group = match state.db.group_by_id(group_id).await {
        Ok(Some(group)) => group,
        Ok(None) => return ApiResponse::not_found("群对象不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    let Some(spec) = infos
        .get(plugin_id)
        .and_then(|info| info.subscription_topics.iter().find(|t| t.topic == topic))
    else {
        return ApiResponse::bad_request("指定插件未声明该订阅主题");
    };
    if spec.mode != nuono_plugin::SubscriptionTopicMode::Toggle {
        return ApiResponse::bad_request(
            "仅开关型订阅主题支持在后台直接开启，监听型主题请在群内发送对应指令创建",
        );
    }
    let (target_kind, native_parent_id) = crate::api::subscriptions::group_target_parts(&group);
    let sdk_kind = match target_kind {
        nuono_runtime::db::plugin_subscriptions::SubscriptionTargetKind::Channel => {
            nuono_plugin::SubscriptionTargetKind::Channel
        }
        _ => nuono_plugin::SubscriptionTargetKind::Group,
    };
    if !spec.supported_targets.contains(&sdk_kind) {
        return ApiResponse::bad_request("该订阅主题不支持当前群或频道类型");
    }

    let created = match state
        .db
        .upsert_group_subscription(
            &nuono_runtime::db::plugin_subscriptions::UpsertGroupSubscription {
                plugin_id: plugin_id.to_owned(),
                topic: topic.to_owned(),
                subject_key: String::new(),
                subject_label: spec.title.clone(),
                group_id: group.id,
                target_kind,
                platform: group.platform.clone(),
                namespace: group.namespace.clone(),
                native_parent_id,
                native_target_id: group.native_group_id.clone(),
                preferred_instance_id: None,
                preferred_bot_id: None,
                data_json: "{}".to_owned(),
            },
        )
        .await
    {
        Ok(row) => row,
        Err(error) => return ApiResponse::from_err(&error),
    };
    match crate::api::subscriptions::hydrate_subscription_views(
        &state.db,
        &infos,
        vec![created],
        None,
    )
    .await
    {
        Ok(mut items) => match items.pop() {
            Some(view) => ApiResponse::ok(view),
            None => ApiResponse::internal("构造订阅视图失败"),
        },
        Err(error) => ApiResponse::from_err(&error),
    }
}

/// 暂停或恢复指定群内的一条插件推送订阅。
pub async fn toggle_subscription(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, subscription_id)): crate::api::input::ApiPath<(i64, i64)>,
    Json(body): Json<crate::api::subscriptions::ToggleSubscriptionBody>,
) -> ApiReply<crate::api::subscriptions::SubscriptionView> {
    let Some(existing) = (match state.db.plugin_subscription_by_id(subscription_id).await {
        Ok(row) => row,
        Err(error) => return ApiResponse::from_err(&error),
    }) else {
        return ApiResponse::not_found("订阅记录不存在");
    };
    if existing.group_id != Some(group_id) {
        return ApiResponse::not_found("订阅记录不属于当前群");
    }
    if state
        .manager
        .plugin_host
        .plugin_role(&existing.plugin_id)
        .await
        .is_service()
    {
        return ApiResponse::forbidden("底层服务插件不支持群级推送订阅管理");
    }
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) =
        svc::ensure_group_settings_writable(&state.db, group_id, Some(&existing.plugin_id), &actor)
            .await
    {
        return ApiResponse::from_err(&error);
    }
    if !matches!(
        actor.mode,
        nuono_app::configuration::ConfigurationMode::Administrator
    ) && !nuono_app::entitlement::is_group_active(group_id).await
    {
        return ApiResponse::forbidden("当前群组服务未激活");
    }
    let change = if body.enabled {
        nuono_runtime::db::plugin_subscriptions::SubscriptionStateChange::Enable
    } else {
        nuono_runtime::db::plugin_subscriptions::SubscriptionStateChange::Pause {
            reason: body.reason.or_else(|| Some("群管理手动暂停".into())),
        }
    };
    let updated = match state
        .db
        .set_plugin_subscription_state(subscription_id, change)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return ApiResponse::not_found("订阅记录不存在"),
        Err(error) => return ApiResponse::from_err(&error),
    };
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    let redact_for = if matches!(
        actor.mode,
        nuono_app::configuration::ConfigurationMode::Administrator
    ) {
        None
    } else {
        Some(caller.user_id)
    };
    match crate::api::subscriptions::hydrate_subscription_views(
        &state.db,
        &infos,
        vec![updated],
        redact_for,
    )
    .await
    {
        Ok(mut items) => match items.pop() {
            Some(view) => ApiResponse::ok(view),
            None => ApiResponse::internal("构造订阅视图失败"),
        },
        Err(error) => ApiResponse::from_err(&error),
    }
}

/// 取消指定群内的一条插件推送订阅。
pub async fn delete_subscription(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, subscription_id)): crate::api::input::ApiPath<(i64, i64)>,
) -> ApiReply<bool> {
    let Some(existing) = (match state.db.plugin_subscription_by_id(subscription_id).await {
        Ok(row) => row,
        Err(error) => return ApiResponse::from_err(&error),
    }) else {
        return ApiResponse::not_found("订阅记录不存在");
    };
    if existing.group_id != Some(group_id) {
        return ApiResponse::not_found("订阅记录不属于当前群");
    }
    if state
        .manager
        .plugin_host
        .plugin_role(&existing.plugin_id)
        .await
        .is_service()
    {
        return ApiResponse::forbidden("底层服务插件不支持群级推送订阅管理");
    }
    let actor = match state
        .manager
        .plugin_host
        .configuration_actor_for_group(&caller, group_id)
        .await
    {
        Ok(actor) => actor,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Err(error) =
        svc::ensure_group_settings_writable(&state.db, group_id, Some(&existing.plugin_id), &actor)
            .await
    {
        return ApiResponse::from_err(&error);
    }
    if !matches!(
        actor.mode,
        nuono_app::configuration::ConfigurationMode::Administrator
    ) && !nuono_app::entitlement::is_group_active(group_id).await
    {
        return ApiResponse::forbidden("当前群组服务未激活");
    }
    match state
        .db
        .delete_plugin_subscription_by_id(subscription_id)
        .await
    {
        Ok(deleted) => ApiResponse::ok(deleted),
        Err(error) => ApiResponse::from_err(&error),
    }
}

#[derive(Debug, Deserialize)]
pub struct GroupAuthorizationBody {
    user_id: String,
    plugin_id: Option<String>,
    source_key: String,
    valid_from_ms: String,
    expires_at_ms: Option<String>,
}

pub async fn list_authorizations(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<Vec<serde_json::Value>> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    match state.db.group_configuration_grants(group_id).await {
        Ok(grants) => ApiResponse::ok(grants.iter().map(authorization_json).collect()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub async fn list_user_authorizations(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(user_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<Vec<serde_json::Value>> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    match state.db.user_configuration_grants(user_id).await {
        Ok(grants) => ApiResponse::ok(grants.iter().map(authorization_json).collect()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub async fn grant_authorization(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<GroupAuthorizationBody>,
) -> ApiReply<serde_json::Value> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    let Ok(user_id) = body.user_id.parse::<i64>() else {
        return ApiResponse::bad_request("账号 ID 无效");
    };
    let Ok(valid_from_ms) = body.valid_from_ms.parse::<i64>() else {
        return ApiResponse::bad_request("授权开始时间无效");
    };
    let expires_at_ms = match body
        .expires_at_ms
        .map(|value| value.parse::<i64>())
        .transpose()
    {
        Ok(value) => value,
        Err(_) => return ApiResponse::bad_request("授权有效期无效"),
    };
    let grant = nuono_runtime::db::group_authorizations::ManualGroupGrant {
        user_id,
        group_id,
        plugin_id: body.plugin_id,
        source_key: body.source_key,
        valid_from_ms,
        expires_at_ms,
    };
    match state
        .db
        .grant_group_configuration(caller.user_id, &grant)
        .await
    {
        Ok(saved) => ApiResponse::ok(authorization_json(&saved)),
        Err(error) => ApiResponse::from_err(&error),
    }
}

pub async fn revoke_authorization(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, id)): crate::api::input::ApiPath<(i64, String)>,
) -> ApiReply<String> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    let Ok(id) = id.parse::<i64>() else {
        return ApiResponse::bad_request("授权 ID 无效");
    };
    match state
        .db
        .revoke_group_configuration(caller.user_id, group_id, id)
        .await
    {
        Ok(()) => ApiResponse::ok("已撤销该授权来源".into()),
        Err(error) => ApiResponse::from_err(&error),
    }
}

fn authorization_json(
    row: &nuono_runtime::db::group_authorizations::GroupAuthorization,
) -> serde_json::Value {
    serde_json::json!({
        "id": row.id.to_string(), "user_id": row.user_id.to_string(), "group_id": row.group_id.to_string(),
        "plugin_id": row.plugin_id, "issuer_kind": row.issuer_kind,
        "issuer_user_id": row.issuer_user_id.map(|id| id.to_string()), "issuer_plugin_id": row.issuer_plugin_id,
        "source_key": row.source_key, "valid_from_ms": row.valid_from_ms.to_string(),
        "expires_at_ms": row.expires_at_ms.map(|time| time.to_string()),
        "revoked_at_ms": row.revoked_at_ms.map(|time| time.to_string()), "revision": row.revision.to_string(),
    })
}
