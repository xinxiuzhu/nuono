use crate::api::input::ApiJson as Json;
use axum::extract::State;
use nuono_core::auth::Capability;
use serde::Deserialize;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::AppState;
use crate::api::{ApiReply, ApiResponse};
use crate::middleware::CallerIdentity;

/// 写操作前置校验：客户碰不属于自己的群直接拒。
///
/// 范围由 [`CallerIdentity::scope`] 给出，不在这里按角色现算 —— 现算过一次就会有第二处，
/// 两处判据迟早不一致。
async fn guard<T: serde::Serialize>(
    state: &AppState,
    caller: &CallerIdentity,
    group_id: i64,
) -> Result<(), ApiReply<T>> {
    nuono_core::service::groups::ensure_group_writable(
        &state.db,
        group_id,
        caller.scope(Capability::ManageAllGroups),
    )
    .await
    .map_err(|e| ApiResponse::from_err(&e))
}

/// 用读取范围校验群服务可用性，与 [`guard`] 的归属校验独立。
async fn service_gate<T: serde::Serialize>(
    state: &AppState,
    caller: &CallerIdentity,
    group_id: i64,
) -> Result<(), ApiReply<T>> {
    nuono_core::service::groups::ensure_group_serviceable(
        &state.db,
        group_id,
        caller.scope(Capability::ViewAllGroups),
    )
    .await
    .map_err(|e| ApiResponse::from_err(&e))
}

fn onebot_avatar_url(bot_id: &str) -> Option<String> {
    let number = bot_id
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == bot_id)?;
    Some(format!("https://q1.qlogo.cn/g?b=qq&nk={number}&s=100"))
}

/// 补全群组来源标签（例如将 `qq_official` + `app_id` 解析为 `QQ 官方 · 小小`）、各群 AI 暂停状态与群内机器人列表。
async fn enrich_groups(state: &AppState, groups: &mut [nuono_core::service::groups::GroupRecord]) {
    use nuono_core::service::groups::GroupBotPresence;
    use std::collections::{HashMap, HashSet};

    let config_snapshot = state.config.snapshot().await;
    let blocked_groups = &config_snapshot.ai.blocked_groups;
    let mut group_ids = Vec::with_capacity(groups.len());
    for group in groups.iter_mut() {
        if let Ok(id) = group.group_id.parse::<i64>() {
            group.ai_blocked = blocked_groups.contains(&id);
            group_ids.push(id);
        } else {
            group.ai_blocked = false;
        }
    }

    let instances = state.bot_instances.list().await.unwrap_or_default();
    let onebot_bots =
        nuono_core::service::bots::get_bot_list_with_runtime(&state.db, &state.manager.bot_states)
            .await
            .unwrap_or_default();
    let connected_routes = state
        .manager
        .event_kernel
        .action_router()
        .connected_routes();
    let group_bots_map = state
        .db
        .list_group_bots(&group_ids)
        .await
        .unwrap_or_default();

    let mut onebot_by_id: HashMap<String, (String, bool)> = HashMap::new();
    for bot in onebot_bots {
        let label = bot
            .nickname
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&bot.bot_id)
            .to_owned();
        let online = bot.status == "online" || bot.transport_connected == Some(true);
        onebot_by_id.insert(bot.bot_id, (label, online));
    }

    let mut instances_by_id: HashMap<String, &crate::bot_instances::BotInstanceView> =
        HashMap::new();
    let mut instances_by_app: HashMap<(String, String), &crate::bot_instances::BotInstanceView> =
        HashMap::new();
    for instance in &instances {
        instances_by_id.insert(instance.id.clone(), instance);
        let app_id = instance
            .config
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !app_id.is_empty() {
            instances_by_app.insert((instance.adapter_type.clone(), app_id.to_owned()), instance);
        }
    }

    let mut route_instance_by_bot: HashMap<(String, String), String> = HashMap::new();
    for route in connected_routes {
        route_instance_by_bot.insert((route.platform, route.bot_self_id), route.instance_id);
    }

    for group in groups {
        let base = match group.platform.as_str() {
            "onebot" => "OneBot v11",
            "milky" => "Milky",
            "qq_official" => "QQ 官方",
            "feishu" => "飞书",
            "telegram" => "Telegram",
            "discord" => "Discord",
            other if !other.is_empty() => other,
            _ => "未知平台",
        };
        if !group.namespace.is_empty() {
            let instance_name = instances_by_app
                .get(&(group.platform.clone(), group.namespace.clone()))
                .map(|instance| instance.name.trim())
                .filter(|name| !name.is_empty())
                .unwrap_or(&group.namespace);
            group.source_label = format!("{base} · {instance_name}");
        } else {
            group.source_label = match group.platform.as_str() {
                "qq_official" => "QQ 官方机器人".to_owned(),
                _ => base.to_owned(),
            };
        }

        let mut seen = HashSet::<(String, String)>::new();
        let mut bots = Vec::<GroupBotPresence>::new();
        if let Ok(id) = group.group_id.parse::<i64>()
            && let Some(rows) = group_bots_map.get(&id)
        {
            for row in rows {
                if !seen.insert((row.platform.clone(), row.bot_id.clone())) {
                    continue;
                }
                if row.platform == "onebot" {
                    let (label, online) = onebot_by_id
                        .get(&row.bot_id)
                        .cloned()
                        .unwrap_or_else(|| (row.bot_id.clone(), false));
                    bots.push(GroupBotPresence {
                        avatar_url: onebot_avatar_url(&row.bot_id),
                        bot_id: row.bot_id.clone(),
                        platform: row.platform.clone(),
                        label,
                        online,
                    });
                } else {
                    let matched = instances_by_id
                        .get(&row.bot_id)
                        .copied()
                        .or_else(|| {
                            route_instance_by_bot
                                .get(&(row.platform.clone(), row.bot_id.clone()))
                                .and_then(|instance_id| instances_by_id.get(instance_id).copied())
                        })
                        .or_else(|| {
                            instances_by_app
                                .get(&(row.platform.clone(), row.bot_id.clone()))
                                .copied()
                        })
                        .or_else(|| {
                            (!group.namespace.is_empty())
                                .then(|| {
                                    instances_by_app
                                        .get(&(row.platform.clone(), group.namespace.clone()))
                                        .copied()
                                })
                                .flatten()
                        });
                    if let Some(instance) = matched {
                        let label = if instance.name.trim().is_empty() {
                            row.bot_id.clone()
                        } else {
                            instance.name.trim().to_owned()
                        };
                        bots.push(GroupBotPresence {
                            bot_id: row.bot_id.clone(),
                            platform: row.platform.clone(),
                            label,
                            online: instance.connected,
                            avatar_url: instance.avatar_url.clone().or_else(|| {
                                (row.platform == "milky")
                                    .then(|| onebot_avatar_url(&row.bot_id))
                                    .flatten()
                            }),
                        });
                    } else {
                        let online = route_instance_by_bot
                            .contains_key(&(row.platform.clone(), row.bot_id.clone()));
                        bots.push(GroupBotPresence {
                            bot_id: row.bot_id.clone(),
                            platform: row.platform.clone(),
                            label: row.bot_id.clone(),
                            online,
                            avatar_url: (row.platform == "milky")
                                .then(|| onebot_avatar_url(&row.bot_id))
                                .flatten(),
                        });
                    }
                }
            }
        }

        bots.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
                .then_with(|| a.bot_id.cmp(&b.bot_id))
        });
        group.bots = bots;
    }
}

/// 收集普通用户通过已验证绑定身份或归属扩展点拥有的机器人所在群 ID。
async fn discover_user_bot_groups(
    state: &AppState,
    user_id: i64,
    existing_ids: &std::collections::HashSet<i64>,
) -> nuono_core::error::Result<std::collections::HashSet<i64>> {
    use std::collections::{HashMap, HashSet};

    let rows = state.db.all_group_bots().await?;
    if rows.is_empty() {
        return Ok(HashSet::new());
    }
    let identities = state.db.verified_user_platform_identities(user_id).await?;
    let bound_bots: HashSet<(String, String)> = identities
        .into_iter()
        .map(|(platform, _namespace, native_user_id)| (platform, native_user_id))
        .collect();

    let mut owner_cache: HashMap<String, Option<i64>> = HashMap::new();
    let mut matched = HashSet::new();
    for row in rows {
        if existing_ids.contains(&row.group_id) || matched.contains(&row.group_id) {
            continue;
        }
        if bound_bots.contains(&(row.platform, row.bot_id.clone())) {
            matched.insert(row.group_id);
            continue;
        }
        let owner = if let Some(cached) = owner_cache.get(&row.bot_id) {
            *cached
        } else {
            let resolved =
                nuono_core::service::discovery::resolve_bot_owner(&state.db, &row.bot_id).await?;
            owner_cache.insert(row.bot_id.clone(), resolved);
            resolved
        };
        if owner == Some(user_id) {
            matched.insert(row.group_id);
        }
    }
    Ok(matched)
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "groups_list",
    tag = "groups",
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<nuono_core::service::groups::GroupRecord>>))
)]
pub async fn list(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
) -> crate::api::ApiReply<Vec<nuono_core::service::groups::GroupRecord>> {
    match nuono_core::service::groups::get_groups(
        &state.db,
        caller.scope(Capability::ViewAllGroups),
    )
    .await
    {
        Ok(mut groups) => {
            if !caller.has(Capability::ViewAllGroups) {
                let existing_ids: std::collections::HashSet<i64> = groups
                    .iter()
                    .filter_map(|row| row.group_id.parse::<i64>().ok())
                    .collect();
                let mut verified_role_ids = std::collections::HashSet::new();
                let enabled = match state
                    .db
                    .get_global_config("configuration.platform_roles_enabled")
                    .await
                {
                    Ok(value) => value.and_then(|v| v.as_bool()).unwrap_or(false),
                    Err(error) => return ApiResponse::from_err(&error),
                };
                if enabled {
                    let raw_groups = match state.db.all_groups().await {
                        Ok(rows) => rows,
                        Err(error) => return ApiResponse::from_err(&error),
                    };
                    let candidates: Vec<_> = raw_groups
                        .into_iter()
                        .filter(|g| !existing_ids.contains(&g.id))
                        .collect();
                    verified_role_ids = match state
                        .manager
                        .plugin_host
                        .verified_platform_role_groups(&caller, &candidates)
                        .await
                    {
                        Ok(ids) => ids,
                        Err(error) => return ApiResponse::from_err(&error),
                    };
                }
                let bot_group_ids =
                    match discover_user_bot_groups(&state, caller.user_id, &existing_ids).await {
                        Ok(ids) => ids,
                        Err(error) => return ApiResponse::from_err(&error),
                    };
                if !verified_role_ids.is_empty() || !bot_group_ids.is_empty() {
                    let all = match nuono_core::service::groups::get_groups(
                        &state.db,
                        nuono_core::auth::Scope::All,
                    )
                    .await
                    {
                        Ok(rows) => rows,
                        Err(error) => return ApiResponse::from_err(&error),
                    };
                    let check_entitlement = nuono_app::entitlement::has_entitlement_provider();
                    for mut group in all {
                        let Ok(id) = group.group_id.parse::<i64>() else {
                            continue;
                        };
                        if existing_ids.contains(&id) {
                            continue;
                        }
                        if verified_role_ids.contains(&id) {
                            if check_entitlement
                                && !nuono_app::entitlement::is_group_active(id).await
                            {
                                group.enabled = None;
                                group.last_activity = None;
                                group.member_count = None;
                                group.max_member_count = None;
                            }
                            groups.push(group);
                        } else if bot_group_ids.contains(&id) {
                            // 仅因存在本人绑定或名下机器人而发现的群保持只读，不绕过群配置授权边界。
                            group.enabled = None;
                            group.last_activity = None;
                            group.member_count = None;
                            group.max_member_count = None;
                            groups.push(group);
                        }
                    }
                    groups.sort_by_key(|group| group.group_id.parse::<i64>().unwrap_or(i64::MAX));
                }
            }
            enrich_groups(&state, &mut groups).await;
            ApiResponse::ok(groups)
        }
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::RenameBody)]
pub struct RenameBody {
    display_name: String,
}

#[utoipa::path(
    patch,
    path = "/{group_id}",
    operation_id = "groups_rename",
    tag = "groups",
    request_body = RenameBody,
    params(("group_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
pub async fn rename(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<RenameBody>,
) -> ApiReply<String> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    match nuono_core::service::groups::rename_group(&state.db, group_id, &body.display_name).await {
        Ok(()) => ApiResponse::ok("群名称已更新".to_string()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::ToggleBody)]
pub struct ToggleBody {
    enabled: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::BatchToggleBody)]
pub struct BatchToggleBody {
    group_ids: Vec<String>,
    enabled: bool,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
#[schema(as = api::groups::BatchToggleResult)]
pub struct BatchToggleResult {
    pub updated: usize,
}

#[utoipa::path(
    post,
    path = "/batch-toggle",
    operation_id = "groups_batch_toggle",
    tag = "groups",
    request_body = BatchToggleBody,
    responses((status = 200, description = "批量更新群内功能开关结果；请同时检查 success 与 error", body = ApiResponse<BatchToggleResult>))
)]
pub async fn batch_toggle(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    Json(body): Json<BatchToggleBody>,
) -> ApiReply<BatchToggleResult> {
    if body.group_ids.is_empty() {
        return ApiResponse::bad_request("请选择至少一个群组");
    }
    if body.group_ids.len() > 2000 {
        return ApiResponse::bad_request("单次最多批量操作 2000 个群组");
    }
    let mut parsed_ids = Vec::with_capacity(body.group_ids.len());
    let mut seen = std::collections::HashSet::with_capacity(body.group_ids.len());
    for raw in &body.group_ids {
        let Ok(group_id) = raw.trim().parse::<i64>() else {
            return ApiResponse::bad_request(format!("群组 ID '{}' 无效", raw.trim()));
        };
        if seen.insert(group_id) {
            parsed_ids.push(group_id);
        }
    }
    // 逐群校验归属与服务可用性，任一不通过则整批拒绝，避免半途写入。
    for &group_id in &parsed_ids {
        if let Err(resp) = guard(&state, &caller, group_id).await {
            return resp;
        }
        if let Err(resp) = service_gate(&state, &caller, group_id).await {
            return resp;
        }
    }
    let mut updated = 0usize;
    for group_id in parsed_ids {
        if let Err(e) =
            nuono_core::service::groups::toggle_group(&state.db, group_id, body.enabled).await
        {
            return ApiResponse::from_err(&e);
        }
        updated += 1;
    }
    ApiResponse::ok(BatchToggleResult { updated })
}

#[utoipa::path(
    post,
    path = "/{group_id}/toggle",
    operation_id = "groups_toggle",
    tag = "groups",
    request_body = ToggleBody,
    params(("group_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
pub async fn toggle(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<ToggleBody>,
) -> ApiReply<String> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    match nuono_core::service::groups::toggle_group(&state.db, group_id, body.enabled).await {
        Ok(()) => ApiResponse::ok(format!(
            "群组 {} 已{}",
            group_id,
            if body.enabled { "启用" } else { "禁用" }
        )),
        Err(e) => ApiResponse::from_err(&e),
    }
}

async fn resolve_milky_route(
    state: &AppState,
    bot_id: &str,
) -> Option<nuono_core::core::RuntimeBotRoute> {
    let target = bot_id.trim();
    if target.is_empty() {
        return None;
    }
    state
        .manager
        .event_kernel
        .action_router()
        .connected_routes()
        .into_iter()
        .find(|route| {
            route.platform == "milky"
                && (route.bot_self_id == target || route.instance_id == target)
        })
}

async fn resolve_qq_official_route(
    state: &AppState,
    bot_id: &str,
    preferred_namespace: Option<&str>,
) -> Option<(nuono_core::core::RuntimeBotRoute, Option<String>)> {
    let target = bot_id.trim();
    let preferred_ns = preferred_namespace
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let routes: Vec<_> = state
        .manager
        .event_kernel
        .action_router()
        .connected_routes()
        .into_iter()
        .filter(|route| route.platform == "qq_official")
        .collect();
    if routes.is_empty() {
        return None;
    }
    let instances = state.bot_instances.list().await.unwrap_or_default();
    let instance_app = |instance_id: &str| -> Option<String> {
        instances
            .iter()
            .find(|inst| inst.adapter_type == "qq_official" && inst.id == instance_id)
            .and_then(|inst| inst.config.get("app_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    if !target.is_empty()
        && let Some(route) = routes.iter().find(|route| {
            route.bot_self_id == target
                || route.instance_id == target
                || instance_app(&route.instance_id).as_deref() == Some(target)
        })
    {
        let ns = instance_app(&route.instance_id).or_else(|| preferred_ns.map(ToOwned::to_owned));
        return Some((route.clone(), ns));
    }
    if let Some(ns) = preferred_ns
        && let Some(route) = routes
            .iter()
            .find(|route| instance_app(&route.instance_id).as_deref() == Some(ns))
    {
        return Some((route.clone(), Some(ns.to_owned())));
    }
    None
}

#[utoipa::path(
    post,
    path = "/sync/{bot_id}",
    operation_id = "groups_sync_groups",
    tag = "groups",
    params(("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<nuono_core::service::groups::GroupSyncSummary>))
)]
pub async fn sync_groups(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(bot_id): crate::api::input::ApiPath<String>,
) -> crate::api::ApiReply<nuono_core::service::groups::GroupSyncSummary> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    if let Ok(bot_id_i64) = bot_id.parse::<i64>()
        && let Some(tx) = state.manager.bot_txs.get(&bot_id_i64)
    {
        let tx = tx.clone();
        // bot 身份就是这里解析出来的 `bot_id_i64`（OneBot 的 self_id），
        // 共享的 api_client 只按 echo 关联，进不去函数里就再也认不出来是哪个 bot。
        return match nuono_core::service::groups::sync_groups_from_bot(
            &state.db,
            bot_id_i64,
            &state.manager.api_client,
            &tx,
        )
        .await
        {
            Ok(summary) => ApiResponse::ok(summary),
            Err(e) => ApiResponse::from_err(&e),
        };
    }

    if let Some(route) = resolve_milky_route(&state, &bot_id).await {
        let router = state.manager.event_kernel.action_router();
        return match nuono_core::service::groups::sync_milky_groups(&state.db, &router, &route)
            .await
        {
            Ok(summary) => ApiResponse::ok(summary),
            Err(e) => ApiResponse::from_err(&e),
        };
    }

    if let Some((route, namespace)) = resolve_qq_official_route(&state, &bot_id, None).await {
        let router = state.manager.event_kernel.action_router();
        return match nuono_core::service::groups::sync_qq_official_groups(
            &state.db,
            &router,
            &route,
            namespace.as_deref(),
        )
        .await
        {
            Ok(summary) => ApiResponse::ok(summary),
            Err(e) => ApiResponse::from_err(&e),
        };
    }

    ApiResponse::conflict(format!("Bot {} 未在线或未连接", bot_id))
}

#[utoipa::path(
    post,
    path = "/{group_id}/sync-info/{bot_id}",
    operation_id = "groups_sync_group_info",
    tag = "groups",
    params(("group_id" = String, Path), ("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<nuono_core::service::groups::GroupPlatformInfo>))
)]
pub async fn sync_group_info(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, bot_id)): crate::api::input::ApiPath<(i64, String)>,
) -> ApiReply<nuono_core::service::groups::GroupPlatformInfo> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let target = match nuono_core::service::groups::managed_group_target(&state.db, group_id).await
    {
        Ok(value) => value,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let info = match target.platform {
        nuono_core::service::groups::ManagedGroupPlatform::OneBot => {
            let tx = match get_bot_tx(&state, &bot_id) {
                Ok(tx) => tx,
                Err(resp) => return resp,
            };
            nuono_core::service::groups::get_onebot_group_info(
                &state.manager.api_client,
                &tx,
                &target.native_group_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::Milky => {
            let Some(route) = resolve_milky_route(&state, &bot_id).await else {
                return ApiResponse::conflict(format!("Milky 机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::get_milky_group_info(
                &router,
                &route,
                &target.native_group_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::QqOfficial => {
            let Some((route, namespace)) =
                resolve_qq_official_route(&state, &bot_id, Some(&target.namespace)).await
            else {
                return ApiResponse::conflict(format!("QQ 官方机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            let result = nuono_core::service::groups::get_qq_official_group_info(
                &router,
                &route,
                &target.native_group_id,
            )
            .await;
            match &result {
                Ok(_) => {
                    let canonical = nuono_core::service::groups::canonical_qq_official_bot_id(
                        &route,
                        namespace.as_deref(),
                        &target.namespace,
                    );
                    if let Err(error) = state
                        .db
                        .record_group_bot(target.id, "qq_official", canonical)
                        .await
                    {
                        tracing::warn!(group_id = target.id, %error, "记录 QQ 官方在群状态失败");
                    }
                }
                Err(error) if nuono_core::service::groups::is_qq_bot_not_in_group_error(error) => {
                    if let Err(remove_err) =
                        nuono_core::service::groups::remove_qq_official_group_bot(
                            &state.db,
                            target.id,
                            &route,
                            namespace.as_deref(),
                            &target.namespace,
                        )
                        .await
                    {
                        tracing::warn!(
                            group_id = target.id,
                            error = %remove_err,
                            "清理 QQ 官方退群机器人归属失败"
                        );
                    }
                }
                Err(_) => {}
            }
            result
        }
    };
    let info = match info {
        Ok(info) => info,
        Err(e) => return ApiResponse::from_err(&e),
    };
    if let Err(e) = state
        .db
        .sync_group_metadata(
            target.id,
            info.group_name.as_deref(),
            info.member_count,
            info.max_member_count,
        )
        .await
    {
        return ApiResponse::from_err(&e);
    }
    ApiResponse::ok(info)
}

fn get_bot_tx<T: serde::Serialize>(
    state: &AppState,
    bot_id: &str,
) -> Result<tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>, ApiReply<T>> {
    let Ok(bot_id_i64) = bot_id.parse::<i64>() else {
        return Err(ApiResponse::bad_request(format!(
            "bot_id '{}' 无法解析为整数",
            bot_id
        )));
    };
    match state.manager.bot_txs.get(&bot_id_i64) {
        Some(tx) => Ok(tx.clone()),
        // Bot 不在线属于运行状态冲突，返回 409：
        // 前端据此提示「重新扫码」，而 403 会被当成越权。
        None => Err(ApiResponse::conflict(format!("Bot {} 未在线", bot_id))),
    }
}

#[utoipa::path(
    get,
    path = "/{group_id}/members/{bot_id}",
    operation_id = "groups_get_members",
    tag = "groups",
    params(("group_id" = String, Path), ("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<super::docs::AnyJson>>))
)]
pub async fn get_members(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, bot_id)): crate::api::input::ApiPath<(i64, String)>,
) -> ApiReply<Vec<serde_json::Value>> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let target = match nuono_core::service::groups::managed_group_target(&state.db, group_id).await
    {
        Ok(value) => value,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let result = match target.platform {
        nuono_core::service::groups::ManagedGroupPlatform::OneBot => {
            let tx = match get_bot_tx(&state, &bot_id) {
                Ok(tx) => tx,
                Err(resp) => return resp,
            };
            nuono_core::service::groups::get_group_members(
                &state.manager.api_client,
                &tx,
                &target.native_group_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::Milky => {
            let Some(route) = resolve_milky_route(&state, &bot_id).await else {
                return ApiResponse::conflict(format!("Milky 机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::get_milky_group_members(
                &router,
                &route,
                &target.native_group_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::QqOfficial => {
            let Some((route, _)) =
                resolve_qq_official_route(&state, &bot_id, Some(&target.namespace)).await
            else {
                return ApiResponse::conflict(format!("QQ 官方机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::get_qq_official_group_members(
                &router,
                &route,
                &target.native_group_id,
            )
            .await
        }
    };
    match result {
        Ok(members) => ApiResponse::ok(members),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::SendMessageBody)]
pub struct SendMessageBody {
    content: String,
}

#[utoipa::path(
    post,
    path = "/{group_id}/send/{bot_id}",
    operation_id = "groups_send_message",
    tag = "groups",
    request_body = SendMessageBody,
    params(("group_id" = String, Path), ("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
pub async fn send_message(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, bot_id)): crate::api::input::ApiPath<(i64, String)>,
    Json(body): Json<SendMessageBody>,
) -> ApiReply<String> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let target = match nuono_core::service::groups::managed_group_target(&state.db, group_id).await
    {
        Ok(value) => value,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let result = match target.platform {
        nuono_core::service::groups::ManagedGroupPlatform::OneBot => {
            let tx = match get_bot_tx(&state, &bot_id) {
                Ok(tx) => tx,
                Err(resp) => return resp,
            };
            nuono_core::service::groups::send_group_message(
                &state.manager.api_client,
                &tx,
                &target.native_group_id,
                &body.content,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::Milky => {
            let Some(route) = resolve_milky_route(&state, &bot_id).await else {
                return ApiResponse::conflict(format!("Milky 机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::send_milky_group_message(
                &router,
                &route,
                &target.native_group_id,
                &body.content,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::QqOfficial => {
            let Some((route, _)) =
                resolve_qq_official_route(&state, &bot_id, Some(&target.namespace)).await
            else {
                return ApiResponse::conflict(format!("QQ 官方机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::send_qq_official_group_message(
                &router,
                &route,
                &target.native_group_id,
                &body.content,
            )
            .await
        }
    };
    match result {
        Ok(()) => ApiResponse::ok("消息已发送".to_string()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::BanBody)]
pub struct BanBody {
    user_id: String,
    duration_secs: u64,
}

#[utoipa::path(
    post,
    path = "/{group_id}/ban/{bot_id}",
    operation_id = "groups_ban_member",
    tag = "groups",
    request_body = BanBody,
    params(("group_id" = String, Path), ("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
pub async fn ban_member(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, bot_id)): crate::api::input::ApiPath<(i64, String)>,
    Json(body): Json<BanBody>,
) -> ApiReply<String> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let target = match nuono_core::service::groups::managed_group_target(&state.db, group_id).await
    {
        Ok(value) => value,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let result = match target.platform {
        nuono_core::service::groups::ManagedGroupPlatform::OneBot => {
            let tx = match get_bot_tx(&state, &bot_id) {
                Ok(tx) => tx,
                Err(resp) => return resp,
            };
            nuono_core::service::groups::set_group_ban(
                &state.manager.api_client,
                &tx,
                &target.native_group_id,
                &body.user_id,
                body.duration_secs,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::Milky => {
            let Some(route) = resolve_milky_route(&state, &bot_id).await else {
                return ApiResponse::conflict(format!("Milky 机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::set_milky_group_ban(
                &router,
                &route,
                &target.native_group_id,
                &body.user_id,
                body.duration_secs,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::QqOfficial => {
            let Some((route, _)) =
                resolve_qq_official_route(&state, &bot_id, Some(&target.namespace)).await
            else {
                return ApiResponse::conflict(format!("QQ 官方机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::set_qq_official_group_ban(
                &router,
                &route,
                &target.native_group_id,
                &body.user_id,
                body.duration_secs,
            )
            .await
        }
    };
    match result {
        Ok(()) => ApiResponse::ok(format!("已禁言 {} 秒", body.duration_secs)),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[utoipa::path(
    get,
    path = "/users/{user_id}",
    operation_id = "groups_list_by_user",
    tag = "groups",
    params(("user_id" = i64, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<Vec<nuono_core::service::groups::GroupRecord>>))
)]
pub async fn list_by_user(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(user_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<Vec<nuono_core::service::groups::GroupRecord>> {
    // 账号页展开一个客户时要看他名下的群。客户自己只能用 `GET /`（已按 Scope 收窄），
    // 这条按任意 user_id 查询，所以必须要求跨归属读取能力。
    if !caller.has(Capability::ViewAllGroups) {
        return ApiResponse::forbidden(Capability::ViewAllGroups.denial_message());
    }
    match nuono_core::service::groups::get_groups(
        &state.db,
        nuono_core::auth::Scope::OwnedBy(user_id),
    )
    .await
    {
        Ok(mut groups) => {
            enrich_groups(&state, &mut groups).await;
            ApiResponse::ok(groups)
        }
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::KickBody)]
pub struct KickBody {
    user_id: String,
}

#[utoipa::path(
    post,
    path = "/{group_id}/kick/{bot_id}",
    operation_id = "groups_kick_member",
    tag = "groups",
    request_body = KickBody,
    params(("group_id" = String, Path), ("bot_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<String>))
)]
pub async fn kick_member(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath((group_id, bot_id)): crate::api::input::ApiPath<(i64, String)>,
    Json(body): Json<KickBody>,
) -> ApiReply<String> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    // 踢人是不可撤销的群管理动作，到期后一律不放行。
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let target = match nuono_core::service::groups::managed_group_target(&state.db, group_id).await
    {
        Ok(value) => value,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let result = match target.platform {
        nuono_core::service::groups::ManagedGroupPlatform::OneBot => {
            let tx = match get_bot_tx(&state, &bot_id) {
                Ok(tx) => tx,
                Err(resp) => return resp,
            };
            nuono_core::service::groups::set_group_kick(
                &state.manager.api_client,
                &tx,
                &target.native_group_id,
                &body.user_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::Milky => {
            let Some(route) = resolve_milky_route(&state, &bot_id).await else {
                return ApiResponse::conflict(format!("Milky 机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::set_milky_group_kick(
                &router,
                &route,
                &target.native_group_id,
                &body.user_id,
            )
            .await
        }
        nuono_core::service::groups::ManagedGroupPlatform::QqOfficial => {
            let Some((route, _)) =
                resolve_qq_official_route(&state, &bot_id, Some(&target.namespace)).await
            else {
                return ApiResponse::conflict(format!("QQ 官方机器人 {} 未在线", bot_id));
            };
            let router = state.manager.event_kernel.action_router();
            nuono_core::service::groups::set_qq_official_group_kick(
                &router,
                &route,
                &target.native_group_id,
                &body.user_id,
            )
            .await
        }
    };
    match result {
        Ok(()) => ApiResponse::ok("已踢出群".to_string()),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = api::groups::SetGroupAiAccessBody)]
pub struct SetGroupAiAccessBody {
    pub blocked: bool,
}

/// PATCH /api/groups/{group_id}/ai-access
///
/// 暂停或恢复指定群组的 AI 自动回复能力（按内部群 ID 记录在 `ai.blocked_groups` 中）。
#[utoipa::path(
    patch,
    path = "/{group_id}/ai-access",
    operation_id = "groups_set_ai_access",
    tag = "groups",
    request_body = SetGroupAiAccessBody,
    params(("group_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<super::docs::AnyJson>))
)]
pub async fn set_ai_access(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    Json(body): Json<SetGroupAiAccessBody>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let mut blocked = state.config.get().await.ai.blocked_groups;
    let was_blocked = blocked.contains(&group_id);
    if body.blocked {
        if !was_blocked {
            blocked.push(group_id);
        }
    } else {
        blocked.retain(|id| *id != group_id);
    }
    blocked.sort_unstable();
    blocked.dedup();
    if let Err(e) = state
        .config
        .update_patch(nuono_core::db::RuntimeConfigPatch {
            settings: serde_json::json!({ "ai": { "blocked_groups": blocked } }),
            secrets: Vec::new(),
        })
        .await
    {
        return ApiResponse::from_err(&e);
    }
    if was_blocked != body.blocked {
        let _ = nuono_core::audit::record_event(
            &state.db,
            "group.ai_access_changed",
            None,
            Some(caller.username.as_str()),
            serde_json::json!({
                "group_id": group_id.to_string(),
                "ai_blocked": body.blocked,
                "actor": caller.username,
            }),
        )
        .await;
    }
    ApiResponse::ok(serde_json::json!({
        "group_id": group_id.to_string(),
        "ai_blocked": body.blocked,
    }))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GroupQuotaQuery {
    #[serde(default)]
    pub tz_offset: Option<i32>,
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct SetGroupAiQuotaBody {
    #[serde(default)]
    pub minute_tokens: Option<u64>,
    #[serde(default)]
    pub hour_tokens: Option<u64>,
    #[serde(default)]
    pub day_tokens: Option<u64>,
    #[serde(default)]
    pub month_tokens: Option<u64>,
    #[serde(default)]
    pub minute_requests: Option<u64>,
    #[serde(default)]
    pub hour_requests: Option<u64>,
    #[serde(default)]
    pub day_requests: Option<u64>,
    #[serde(default)]
    pub month_requests: Option<u64>,
    #[serde(default)]
    pub window_secs: Option<u64>,
    #[serde(default)]
    pub window_tokens: Option<u64>,
    #[serde(default)]
    pub window_requests: Option<u64>,
}

/// GET /api/groups/{group_id}/ai-quota
///
/// 查询指定群组的 AI Token 周期配额与当前各周期消耗。
#[utoipa::path(
    get,
    path = "/{group_id}/ai-quota",
    operation_id = "groups_get_ai_quota",
    tag = "groups",
    params(("group_id" = String, Path), GroupQuotaQuery),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<super::docs::AnyJson>))
)]
pub async fn get_ai_quota(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<GroupQuotaQuery>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let tz_offset = query
        .tz_offset
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let default_limits = state
        .db
        .get_default_group_ai_quota_limits()
        .await
        .unwrap_or_default();
    match state
        .db
        .get_ai_token_quota(nuono_app::entitlement::SUBJECT_GROUP, group_id, tz_offset)
        .await
    {
        Ok(snapshot) => ApiResponse::ok(serde_json::json!({
            "group_id": group_id.to_string(),
            "limits": snapshot.limits,
            "default_limits": default_limits,
            "usage": snapshot.usage,
        })),
        Err(e) => ApiResponse::from_err(&e),
    }
}

/// PUT /api/groups/{group_id}/ai-quota
///
/// 更新或清空指定群组的 AI Token 周期配额（分钟 / 小时 / 日 / 月）。
#[utoipa::path(
    put,
    path = "/{group_id}/ai-quota",
    operation_id = "groups_set_ai_quota",
    tag = "groups",
    request_body = SetGroupAiQuotaBody,
    params(("group_id" = String, Path), GroupQuotaQuery),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<super::docs::AnyJson>))
)]
pub async fn set_ai_quota(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
    crate::api::input::ApiQuery(query): crate::api::input::ApiQuery<GroupQuotaQuery>,
    Json(body): Json<SetGroupAiQuotaBody>,
) -> ApiReply<serde_json::Value> {
    if let Err(resp) = guard(&state, &caller, group_id).await {
        return resp;
    }
    if let Err(resp) = service_gate(&state, &caller, group_id).await {
        return resp;
    }
    let tz_offset = query
        .tz_offset
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let limits = nuono_app::entitlement::AiTokenQuotaLimits {
        minute_tokens: body.minute_tokens,
        hour_tokens: body.hour_tokens,
        day_tokens: body.day_tokens,
        month_tokens: body.month_tokens,
        minute_requests: body.minute_requests,
        hour_requests: body.hour_requests,
        day_requests: body.day_requests,
        month_requests: body.month_requests,
        window_secs: body.window_secs,
        window_tokens: body.window_tokens,
        window_requests: body.window_requests,
    };
    let snapshot = match state
        .db
        .set_ai_token_quota(
            nuono_app::entitlement::SUBJECT_GROUP,
            group_id,
            &limits,
            tz_offset,
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(e) => return ApiResponse::from_err(&e),
    };
    let default_limits = state
        .db
        .get_default_group_ai_quota_limits()
        .await
        .unwrap_or_default();
    let _ = nuono_core::audit::record_event(
        &state.db,
        "group.ai_quota_changed",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "group_id": group_id.to_string(),
            "limits": snapshot.limits,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(serde_json::json!({
        "group_id": group_id.to_string(),
        "limits": snapshot.limits,
        "default_limits": default_limits,
        "usage": snapshot.usage,
    }))
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct GroupDefaultsView {
    pub default_enabled: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateGroupDefaultsBody {
    pub default_enabled: bool,
}

#[utoipa::path(get, path = "/settings", operation_id = "groups_get_settings", tag = "groups",
    responses((status = 200, description = "获取新发现群组的默认群内功能开关状态", body = ApiResponse<GroupDefaultsView>)))]
pub async fn get_settings(State(state): State<AppState>) -> ApiReply<GroupDefaultsView> {
    match state.db.new_group_default_enabled().await {
        Ok(default_enabled) => ApiResponse::ok(GroupDefaultsView { default_enabled }),
        Err(e) => ApiResponse::from_err(&e),
    }
}

#[utoipa::path(put, path = "/settings", operation_id = "groups_update_settings", tag = "groups",
    request_body = UpdateGroupDefaultsBody,
    responses((status = 200, description = "更新新发现群组的默认群内功能开关状态", body = ApiResponse<GroupDefaultsView>)))]
pub async fn update_settings(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    Json(body): Json<UpdateGroupDefaultsBody>,
) -> ApiReply<GroupDefaultsView> {
    if let Err(e) = state
        .db
        .set_new_group_default_enabled(body.default_enabled)
        .await
    {
        return ApiResponse::from_err(&e);
    }
    let _ = nuono_core::audit::record_event(
        &state.db,
        "groups.default_enabled_changed",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "default_enabled": body.default_enabled,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(GroupDefaultsView {
        default_enabled: body.default_enabled,
    })
}

/// DELETE /api/groups/{group_id}
///
/// 移除后台群记录及其附属插件/配额/授权配置（仅管理员可操作，不会让机器人主动退群）。
#[utoipa::path(
    delete,
    path = "/{group_id}",
    operation_id = "groups_delete",
    tag = "groups",
    params(("group_id" = String, Path)),
    responses((status = 200, description = "操作结果；请同时检查 success 与 error", body = ApiResponse<super::docs::AnyJson>))
)]
pub async fn delete_group(
    State(state): State<AppState>,
    crate::api::input::ApiCaller(caller): crate::api::input::ApiCaller,
    crate::api::input::ApiPath(group_id): crate::api::input::ApiPath<i64>,
) -> ApiReply<serde_json::Value> {
    if !caller.has(Capability::ManageAllGroups) {
        return ApiResponse::forbidden(Capability::ManageAllGroups.denial_message());
    }
    let deleted = match nuono_core::service::groups::delete_group(&state.db, group_id).await {
        Ok(group) => group,
        Err(e) => return ApiResponse::from_err(&e),
    };
    // 若该群曾被加入 AI 暂停名单，顺手从运行配置里清理残留 ID。
    let current_blocked = state.config.snapshot().await.ai.blocked_groups.clone();
    if current_blocked.contains(&group_id) {
        let next_blocked: Vec<i64> = current_blocked
            .into_iter()
            .filter(|id| *id != group_id)
            .collect();
        let _ = state
            .config
            .update_patch(nuono_app::settings::RuntimeConfigPatch {
                settings: serde_json::json!({
                    "ai": {
                        "blocked_groups": next_blocked,
                    }
                }),
                secrets: Vec::new(),
            })
            .await;
    }
    let _ = nuono_core::audit::record_event(
        &state.db,
        "group.deleted",
        None,
        Some(caller.username.as_str()),
        serde_json::json!({
            "group_id": deleted.id.to_string(),
            "platform": deleted.platform,
            "native_group_id": deleted.native_group_id,
            "display_name": deleted.display_name,
            "actor": caller.username,
        }),
    )
    .await;
    ApiResponse::ok(serde_json::json!({
        "deleted": true,
        "group_id": deleted.id.to_string(),
    }))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(get_settings, update_settings))
        .routes(routes!(rename, delete_group))
        .routes(routes!(toggle))
        .routes(routes!(batch_toggle))
        .routes(routes!(set_ai_access))
        .routes(routes!(get_ai_quota, set_ai_quota))
        .routes(routes!(list_by_user))
        .routes(routes!(sync_groups))
        .routes(routes!(sync_group_info))
        .routes(routes!(get_members))
        .routes(routes!(send_message))
        .routes(routes!(ban_member))
        .routes(routes!(kick_member))
}

#[cfg(test)]
mod tests {
    /// 按群操作同时检查归属和服务可用性，豁免的入口单独列出。
    #[test]
    fn every_per_group_write_checks_both_gates() {
        /// 读取自身源码。`include_str!` 在编译期解析，路径相对本文件。
        const SOURCE: &str = include_str!("groups.rs");

        /// 按设计不需要服务可用性校验的 handler。
        const OWNERSHIP_ONLY: &[(&str, &str)] = &[
            // bot 级全量同步，不针对单个群；
            // 路由层要求 ManageAllGroups，客户根本到不了。
            ("sync_groups", "bot 级操作，路由层已限制为员工"),
            // 群列表保留受限群的标识，详细字段由服务层裁剪。
            ("list", "群列表按可见性裁剪字段"),
        ];

        let mut current: Option<&str> = None;
        let mut has_guard = false;
        let mut has_service_gate = false;
        let mut missing: Vec<&str> = Vec::new();

        for line in SOURCE.lines() {
            if let Some(rest) = line.strip_prefix("pub async fn ") {
                current = rest.split('(').next();
                has_guard = false;
                has_service_gate = false;
            } else if line.contains("guard(&state") && !line.contains("service_gate") {
                has_guard = true;
            } else if line.contains("service_gate(&state") {
                has_service_gate = true;
            } else if line == "}"
                && let Some(name) = current.take()
            {
                let exempt = OWNERSHIP_ONLY.iter().any(|(n, _)| *n == name);
                if has_guard && !has_service_gate && !exempt {
                    missing.push(name);
                }
            }
        }

        assert!(
            missing.is_empty(),
            "以下 handler 缺少服务可用性校验: {missing:?}\n\
             要么补 service_gate，要么把它加进 OWNERSHIP_ONLY 并写明理由"
        );
    }

    /// 上面那道测试必须真的会失败 —— 否则它只是在空转。
    #[test]
    fn the_gate_audit_would_catch_a_missing_service_gate() {
        let sample = "pub async fn toggle(\n\
                          if let Err(resp) = guard(&state, &caller, group_id).await {\n\
                      }\n";
        let mut flagged = false;
        let mut has_guard = false;
        for line in sample.lines() {
            if line.starts_with("pub async fn ") {
                has_guard = false;
            } else if line.contains("guard(&state") {
                has_guard = true;
            } else if line == "}" && has_guard {
                flagged = true;
            }
        }
        assert!(flagged, "审计逻辑本身失效，无法发现缺失的服务可用性校验");
    }
}
