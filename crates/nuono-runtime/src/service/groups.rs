use crate::{
    auth::Scope,
    core::{RuntimeActionRouter, RuntimeBotRoute},
    db::Database,
    error::{NuonoError, Result},
};
pub use nuono_app::groups::{GroupBotPresence, GroupRecord};
use serde_json::{Value, json};
pub async fn get_groups(db: &Database, scope: Scope) -> Result<Vec<GroupRecord>> {
    nuono_app::groups::GroupService::new(db).list(scope).await
}
pub async fn ensure_group_writable(db: &Database, id: i64, scope: Scope) -> Result<()> {
    nuono_app::groups::GroupService::new(db)
        .ensure_writable(id, scope)
        .await
}
pub async fn ensure_group_serviceable(db: &Database, id: i64, scope: Scope) -> Result<()> {
    nuono_app::groups::GroupService::new(db)
        .ensure_serviceable(id, scope)
        .await
}
pub async fn toggle_group(db: &Database, id: i64, enabled: bool) -> Result<()> {
    nuono_app::groups::GroupStore::toggle_group(db, id, enabled).await
}
pub async fn rename_group(db: &Database, id: i64, display_name: &str) -> Result<()> {
    nuono_app::groups::GroupStore::rename_group(db, id, display_name).await
}
pub async fn delete_group(db: &Database, id: i64) -> Result<nuono_storage::groups::Group> {
    db.delete_group(id).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedGroupPlatform {
    OneBot,
    Milky,
    QqOfficial,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedGroupTarget {
    pub id: i64,
    pub platform: ManagedGroupPlatform,
    pub native_group_id: String,
    pub namespace: String,
}

/// 校验群对象是否支持平台级群管理（OneBot / Milky 原生群或 QQ 官方群）并提取平台路由目标。
pub async fn managed_group_target(db: &Database, id: i64) -> Result<ManagedGroupTarget> {
    let group = db
        .group_by_id(id)
        .await?
        .ok_or_else(|| NuonoError::NotFound("群不存在".into()))?;
    if !group.native_parent_id.is_empty() {
        return Err(NuonoError::InvalidInput("该群不支持平台群管理操作".into()));
    }
    let platform = match group.platform.as_str() {
        "onebot" if group.namespace.is_empty() && group.conversation_kind == "group:native" => {
            ManagedGroupPlatform::OneBot
        }
        "milky" if group.namespace.is_empty() && group.conversation_kind == "group:native" => {
            ManagedGroupPlatform::Milky
        }
        "qq_official"
            if matches!(
                group.conversation_kind.as_str(),
                "group:openid" | "group:native"
            ) =>
        {
            ManagedGroupPlatform::QqOfficial
        }
        _ => {
            return Err(NuonoError::InvalidInput("该群不支持平台群管理操作".into()));
        }
    };
    Ok(ManagedGroupTarget {
        id: group.id,
        platform,
        native_group_id: group.native_group_id,
        namespace: group.namespace,
    })
}

/// 平台返回的群基础信息（兼容 OneBot `get_group_info` 与 QQ 官方 `GET /v2/groups/{group_openid}/info`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct GroupPlatformInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_member_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

fn non_empty_str(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn optional_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        })
    })
}

pub fn parse_platform_group_info(value: &Value) -> GroupPlatformInfo {
    let tags = value
        .get("group_tags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    GroupPlatformInfo {
        group_name: non_empty_str(value, &["group_name", "name"])
            .map(|name| nuono_storage::groups::sanitize_group_display_name(&name))
            .filter(|name| !name.is_empty()),
        member_count: optional_u64(value, &["group_member_num", "member_count"]),
        max_member_count: optional_u64(value, &["max_member_count"]),
        memo: non_empty_str(value, &["group_finger_memo", "group_memo", "memo"]),
        class_text: non_empty_str(value, &["group_class_text"]),
        tags,
    }
}

/// 将 QQ 官方 `GET /v2/groups/{group_openid}/members` 响应规范化为前端统一的成员数组。
pub fn normalize_qq_members_page(value: &Value) -> (Vec<Value>, Option<String>) {
    let raw_list = value
        .get("members")
        .and_then(Value::as_array)
        .or_else(|| value.get("data").and_then(Value::as_array))
        .or_else(|| value.as_array());
    let members = raw_list
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let user_id = non_empty_str(
                item,
                &["member_openid", "user_openid", "openid", "id", "user_id"],
            )?;
            let nickname = non_empty_str(item, &["username", "nickname", "nick"])
                .unwrap_or_else(|| user_id.clone());
            let card = non_empty_str(item, &["member_nickname", "card"]).unwrap_or_default();
            let role = non_empty_str(item, &["member_role", "role"])
                .map(|r| r.to_ascii_lowercase())
                .unwrap_or_else(|| "member".to_owned());
            let mut normalized = json!({
                "user_id": user_id,
                "nickname": nickname,
                "card": card,
                "role": role,
            });
            if let Some(joined_at) = non_empty_str(item, &["joined_at"]) {
                normalized["joined_at"] = Value::String(joined_at);
            }
            if let Some(is_bot) = item.get("bot").and_then(Value::as_bool) {
                normalized["bot"] = Value::Bool(is_bot);
            }
            Some(normalized)
        })
        .collect();
    let next_cursor = non_empty_str(value, &["next_cursor", "cursor"]);
    (members, next_cursor)
}

/// 判断 QQ 官方接口错误是否明确表示机器人已不在群内（例如 `40011026: 鉴权失败，机器人非群成员`）。
pub fn is_qq_bot_not_in_group_error(error: &NuonoError) -> bool {
    let text = error.to_string();
    text.contains("40011026") || text.contains("机器人非群成员")
}

/// 推导 QQ 官方机器人在 `nuono_group_bots` 表中的规范标识（优先使用 `app_id` 命名空间）。
pub fn canonical_qq_official_bot_id<'a>(
    route: &'a RuntimeBotRoute,
    namespace: Option<&'a str>,
    group_namespace: &'a str,
) -> &'a str {
    namespace
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let trimmed = group_namespace.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or_else(|| route.bot_self_id.trim())
}

/// 当 QQ 官方接口确认机器人已不在群内时，清理该机器人在群表中的残留归属记录。
pub async fn remove_qq_official_group_bot(
    db: &Database,
    group_id: i64,
    route: &RuntimeBotRoute,
    namespace: Option<&str>,
    group_namespace: &str,
) -> Result<bool> {
    let mut removed = false;
    let mut tried = Vec::with_capacity(4);
    for candidate in [
        namespace,
        Some(group_namespace),
        Some(route.bot_self_id.as_str()),
        Some(route.instance_id.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        let bot_id = candidate.trim();
        if bot_id.is_empty() || tried.contains(&bot_id) {
            continue;
        }
        tried.push(bot_id);
        if db.remove_group_bot(group_id, "qq_official", bot_id).await? {
            removed = true;
        }
    }
    Ok(removed)
}

fn format_qq_api_error(error: NuonoError) -> NuonoError {
    let text = error.to_string();
    if text.contains("11253") {
        return NuonoError::PermissionDenied(
            "该 QQ 官方机器人暂无此接口白名单权限（错误码 11253），请在 QQ 开放平台申请权限或手动编辑群备注名".into(),
        );
    }
    if text.contains("40011026") || text.contains("机器人非群成员") {
        return NuonoError::NotFound("该 QQ 官方机器人已不在群内（错误码 40011026）".into());
    }
    error
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct GroupSyncSummary {
    pub reported: usize,
    pub created: usize,
    pub updated: usize,
}
pub async fn sync_groups_from_bot(
    db: &Database,
    self_id: i64,
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
) -> Result<GroupSyncSummary> {
    let resp = api_client
        .call("get_group_list", json!({}), msg_tx)
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    let groups = resp
        .as_array()
        .ok_or_else(|| NuonoError::OneBot("get_group_list 返回格式错误".into()))?;
    let mut summary = GroupSyncSummary {
        reported: groups.len(),
        ..Default::default()
    };
    let mut synced_group_ids = Vec::with_capacity(groups.len());
    let mut last_error: Option<NuonoError> = None;
    for group in groups {
        match db.upsert_synced_group(group).await {
            Ok((group_id, created)) => {
                synced_group_ids.push(group_id);
                if created {
                    summary.created += 1;
                } else {
                    summary.updated += 1;
                }
            }
            Err(error) => {
                tracing::warn!(
                    bot_id = self_id,
                    group_id = ?group.get("group_id"),
                    %error,
                    "同步单个 OneBot 群记录失败，跳过该群"
                );
                last_error = Some(error);
            }
        }
    }
    if synced_group_ids.is_empty()
        && !groups.is_empty()
        && let Some(error) = last_error
    {
        return Err(error);
    }
    db.replace_bot_groups("onebot", &self_id.to_string(), &synced_group_ids)
        .await?;
    Ok(summary)
}

/// 通过 Milky 适配器全量拉取群列表并同步群名称与机器人归属。
pub async fn sync_milky_groups(
    db: &Database,
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
) -> Result<GroupSyncSummary> {
    let resp = router
        .call(
            route,
            json!({
                "action": "get_group_list",
                "params": { "no_cache": true }
            }),
        )
        .await?;
    let groups = resp
        .as_array()
        .or_else(|| resp.get("groups").and_then(Value::as_array))
        .ok_or_else(|| NuonoError::Platform("Milky get_group_list 返回格式错误".into()))?;
    let mut summary = GroupSyncSummary {
        reported: groups.len(),
        ..Default::default()
    };
    let mut synced_group_ids = Vec::with_capacity(groups.len());
    let mut last_error: Option<NuonoError> = None;
    for group in groups {
        match db.upsert_synced_group_for_platform("milky", group).await {
            Ok((group_id, created)) => {
                synced_group_ids.push(group_id);
                if created {
                    summary.created += 1;
                } else {
                    summary.updated += 1;
                }
            }
            Err(error) => {
                tracing::warn!(
                    bot_id = %route.bot_self_id,
                    group_id = ?group.get("group_id"),
                    %error,
                    "同步单个 Milky 群记录失败，跳过该群"
                );
                last_error = Some(error);
            }
        }
    }
    if synced_group_ids.is_empty()
        && !groups.is_empty()
        && let Some(error) = last_error
    {
        return Err(error);
    }
    db.replace_bot_groups("milky", &route.bot_self_id, &synced_group_ids)
        .await?;
    Ok(summary)
}

pub async fn get_milky_group_info(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_id: &str,
) -> Result<GroupPlatformInfo> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let resp = router
        .call(
            route,
            json!({
                "action": "get_group_info",
                "params": { "group_id": gid, "no_cache": true }
            }),
        )
        .await?;
    let info_obj = resp.get("group").unwrap_or(&resp);
    Ok(parse_platform_group_info(info_obj))
}

pub async fn get_milky_group_members(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_id: &str,
) -> Result<Vec<Value>> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let resp = router
        .call(
            route,
            json!({
                "action": "get_group_member_list",
                "params": { "group_id": gid, "no_cache": true }
            }),
        )
        .await?;
    Ok(resp
        .as_array()
        .or_else(|| resp.get("members").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default())
}

pub async fn send_milky_group_message(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_id: &str,
    content: &str,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let _ = router
        .call(
            route,
            json!({
                "action": "send_group_msg",
                "params": {
                    "group_id": gid,
                    "message": [{"type": "text", "data": {"text": content}}]
                }
            }),
        )
        .await?;
    Ok(())
}

pub async fn set_milky_group_ban(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_id: &str,
    user_id: &str,
    duration_secs: u64,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("用户 ID 格式错误".into()))?;
    let _ = router
        .call(
            route,
            json!({
                "action": "set_group_ban",
                "params": {
                    "group_id": gid,
                    "user_id": uid,
                    "duration": duration_secs
                }
            }),
        )
        .await?;
    Ok(())
}

pub async fn set_milky_group_kick(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_id: &str,
    user_id: &str,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("用户 ID 格式错误".into()))?;
    let _ = router
        .call(
            route,
            json!({
                "action": "set_group_kick",
                "params": {
                    "group_id": gid,
                    "user_id": uid,
                    "reject_add_request": false
                }
            }),
        )
        .await?;
    Ok(())
}

/// 逐群调用 QQ 官方 `GET /v2/groups/{group_openid}/info` 同步群名称、人数与在群状态；
/// 遇到 11253 白名单错误立即终止，遇到 40011026（机器人非群成员）时清理在群归属记录。
pub async fn sync_qq_official_groups(
    db: &Database,
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    namespace: Option<&str>,
) -> Result<GroupSyncSummary> {
    let recorded = db
        .list_groups_for_platform("qq_official", namespace)
        .await?;
    let mut summary = GroupSyncSummary {
        reported: recorded.len(),
        created: 0,
        updated: 0,
    };
    for group in recorded {
        let resp = match router
            .call(
                route,
                json!({
                    "action": "get_group_info",
                    "params": { "group_openid": group.native_group_id }
                }),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                let mapped = format_qq_api_error(error);
                if matches!(mapped, NuonoError::PermissionDenied(_)) {
                    return Err(mapped);
                }
                if is_qq_bot_not_in_group_error(&mapped) {
                    let removed = remove_qq_official_group_bot(
                        db,
                        group.id,
                        route,
                        namespace,
                        &group.namespace,
                    )
                    .await?;
                    if removed {
                        summary.updated += 1;
                    }
                    tracing::info!(
                        group_id = group.id,
                        native_group_id = %group.native_group_id,
                        removed,
                        "QQ 官方机器人已不在群内，已同步清理在群记录"
                    );
                    continue;
                }
                tracing::warn!(
                    group_id = group.id,
                    native_group_id = %group.native_group_id,
                    error = %mapped,
                    "同步 QQ 官方群信息失败，跳过该群"
                );
                continue;
            }
        };
        let bot_id = canonical_qq_official_bot_id(route, namespace, &group.namespace);
        db.record_group_bot(group.id, "qq_official", bot_id).await?;
        let info = parse_platform_group_info(&resp);
        if db
            .sync_group_metadata(
                group.id,
                info.group_name.as_deref(),
                info.member_count,
                info.max_member_count,
            )
            .await?
        {
            summary.updated += 1;
        }
    }
    Ok(summary)
}

pub async fn get_onebot_group_info(
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    group_id: &str,
) -> Result<GroupPlatformInfo> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let resp = api_client
        .call(
            "get_group_info",
            json!({"group_id": gid, "no_cache": true}),
            msg_tx,
        )
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    Ok(parse_platform_group_info(&resp))
}

pub async fn get_qq_official_group_info(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_openid: &str,
) -> Result<GroupPlatformInfo> {
    let resp = router
        .call(
            route,
            json!({
                "action": "get_group_info",
                "params": { "group_openid": group_openid }
            }),
        )
        .await
        .map_err(format_qq_api_error)?;
    Ok(parse_platform_group_info(&resp))
}

pub async fn get_qq_official_group_members(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_openid: &str,
) -> Result<Vec<Value>> {
    const MAX_PAGES: usize = 20;
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut params = json!({ "group_openid": group_openid });
        if let Some(c) = cursor.as_deref() {
            params["cursor"] = Value::String(c.to_owned());
        }
        let resp = router
            .call(
                route,
                json!({
                    "action": "get_group_member_list",
                    "params": params
                }),
            )
            .await
            .map_err(format_qq_api_error)?;
        let (page, next) = normalize_qq_members_page(&resp);
        let page_empty = page.is_empty();
        all.extend(page);
        match next {
            Some(next_cursor) if !page_empty && cursor.as_deref() != Some(next_cursor.as_str()) => {
                cursor = Some(next_cursor);
            }
            _ => break,
        }
    }
    Ok(all)
}

pub async fn send_qq_official_group_message(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_openid: &str,
    content: &str,
) -> Result<()> {
    let _ = router
        .call(
            route,
            json!({
                "action": "send_group_msg",
                "params": {
                    "group_openid": group_openid,
                    "message": [{"type": "text", "data": {"text": content}}]
                }
            }),
        )
        .await
        .map_err(format_qq_api_error)?;
    Ok(())
}

pub async fn set_qq_official_group_ban(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_openid: &str,
    member_openid: &str,
    duration_secs: u64,
) -> Result<()> {
    let _ = router
        .call(
            route,
            json!({
                "action": "set_group_ban",
                "params": {
                    "group_openid": group_openid,
                    "member_openid": member_openid,
                    "duration": duration_secs
                }
            }),
        )
        .await
        .map_err(format_qq_api_error)?;
    Ok(())
}

pub async fn set_qq_official_group_kick(
    router: &RuntimeActionRouter,
    route: &RuntimeBotRoute,
    group_openid: &str,
    member_openid: &str,
) -> Result<()> {
    let _ = router
        .call(
            route,
            json!({
                "action": "set_group_kick",
                "params": {
                    "group_openid": group_openid,
                    "member_openid": member_openid
                }
            }),
        )
        .await
        .map_err(format_qq_api_error)?;
    Ok(())
}
pub async fn get_group_members(
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    group_id: &str,
) -> Result<Vec<Value>> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let resp = api_client
        .call("get_group_member_list", json!({"group_id": gid}), msg_tx)
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    Ok(resp.as_array().cloned().unwrap_or_default())
}

pub async fn send_group_message(
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    group_id: &str,
    content: &str,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let _ = api_client
        .call(
            "send_group_msg",
            json!({
                "group_id": gid,
                "message": [{"type": "text", "data": {"text": content}}]
            }),
            msg_tx,
        )
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    Ok(())
}

pub async fn set_group_ban(
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    group_id: &str,
    user_id: &str,
    duration_secs: u64,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("用户 ID 格式错误".into()))?;
    let _ = api_client
        .call(
            "set_group_ban",
            json!({
                "group_id": gid,
                "user_id": uid,
                "duration": duration_secs
            }),
            msg_tx,
        )
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    Ok(())
}

pub async fn set_group_kick(
    api_client: &std::sync::Arc<crate::core::onebot_client::ApiClient>,
    msg_tx: &tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    group_id: &str,
    user_id: &str,
) -> Result<()> {
    let gid = group_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("群号格式错误".into()))?;
    let uid = user_id
        .parse::<i64>()
        .map_err(|_| NuonoError::InvalidInput("用户 ID 格式错误".into()))?;
    let _ = api_client
        .call(
            "set_group_kick",
            json!({
                "group_id": gid,
                "user_id": uid,
                "reject_add_request": false
            }),
            msg_tx,
        )
        .await
        .map_err(|e| NuonoError::OneBot(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qq_official_and_onebot_group_info() {
        let qq = parse_platform_group_info(&json!({
            "group_openid": "3E5D8A1F7B2C9E4D6A0F1B3C5D7E9F2A",
            "group_name": "读书分享会",
            "group_finger_memo": "每周共读一本好书",
            "group_class_text": "文化",
            "group_tags": ["阅读", " 文学 ", ""],
            "group_member_num": 256
        }));
        assert_eq!(qq.group_name.as_deref(), Some("读书分享会"));
        assert_eq!(qq.member_count, Some(256));
        assert_eq!(qq.memo.as_deref(), Some("每周共读一本好书"));
        assert_eq!(qq.class_text.as_deref(), Some("文化"));
        assert_eq!(qq.tags, vec!["阅读", "文学"]);

        let onebot = parse_platform_group_info(&json!({
            "group_id": 123456,
            "group_name": "测试群",
            "member_count": 42,
            "max_member_count": 500
        }));
        assert_eq!(onebot.group_name.as_deref(), Some("测试群"));
        assert_eq!(onebot.member_count, Some(42));
        assert_eq!(onebot.max_member_count, Some(500));
    }

    #[test]
    fn normalizes_qq_official_members_page_and_cursor() {
        let (members, cursor) = normalize_qq_members_page(&json!({
            "members": [
                {
                    "member_openid": "OPENID_001",
                    "username": "群主小明",
                    "member_role": "owner",
                    "joined_at": "2026-01-01T00:00:00Z",
                    "bot": false
                },
                {
                    "member_openid": "OPENID_002",
                    "nickname": "管理小红",
                    "member_nickname": "小红名片",
                    "member_role": "ADMIN"
                }
            ],
            "next_cursor": "cursor-2"
        }));
        assert_eq!(cursor.as_deref(), Some("cursor-2"));
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["user_id"], "OPENID_001");
        assert_eq!(members[0]["nickname"], "群主小明");
        assert_eq!(members[0]["role"], "owner");
        assert_eq!(members[1]["user_id"], "OPENID_002");
        assert_eq!(members[1]["card"], "小红名片");
        assert_eq!(members[1]["role"], "admin");
    }

    #[test]
    fn maps_qq_11253_to_clear_permission_denied() {
        let err = format_qq_api_error(NuonoError::Platform("QQ API error 11253".into()));
        assert!(matches!(err, NuonoError::PermissionDenied(_)));
        assert!(err.to_string().contains("11253"));
    }

    #[test]
    fn detects_and_maps_qq_40011026_bot_not_in_group() {
        let raw = NuonoError::Platform(
            "QQ API 错误 (HTTP 403, err_code=40011026): 鉴权失败，机器人非群成员".into(),
        );
        assert!(is_qq_bot_not_in_group_error(&raw));
        let mapped = format_qq_api_error(raw);
        assert!(matches!(mapped, NuonoError::NotFound(_)));
        assert!(is_qq_bot_not_in_group_error(&mapped));
    }

    #[test]
    fn sanitizes_control_and_nul_bytes_in_platform_group_name() {
        let raw = "异鸣环潮\u{0000}\u{0001}\u{0014}ǿ\u{0000}C<$ÿĀ\u{0000}><$ÿĀ\u{0000}> ǿ C";
        let info = parse_platform_group_info(&json!({
            "group_id": 1053444860,
            "group_name": raw
        }));
        assert_eq!(info.group_name.as_deref(), Some("异鸣环潮ǿC<$ÿĀ><$ÿĀ> ǿ C"));
        let only_controls = parse_platform_group_info(&json!({
            "group_id": 1053444860,
            "group_name": "\u{0000}\u{0014}   "
        }));
        assert_eq!(only_controls.group_name, None);
    }
}
