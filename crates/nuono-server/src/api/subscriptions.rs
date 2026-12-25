//! 全局插件订阅管理与主题目录接口（`/api/subscriptions`）。

use std::collections::HashMap;

use axum::extract::{Query, State};
use nuono_plugin::{
    SubscriptionTargetKind as SdkTargetKind, SubscriptionTopicMode, SubscriptionTopicSpec,
};
use nuono_runtime::core::plugin_host::PluginInfoView;
use nuono_runtime::db::plugin_subscriptions::{
    PluginSubscription, SubscriptionFilter, SubscriptionScope, SubscriptionStateChange,
    SubscriptionTargetKind, UpsertGroupSubscription,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::api::input::{ApiJson as Json, ApiPath as Path};
use crate::api::{ApiReply, ApiResponse};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/", axum::routing::get(list).post(create))
        .route("/topics", axum::routing::get(list_topics))
        .route("/{id}/toggle", axum::routing::post(toggle))
        .route("/{id}", axum::routing::delete(remove))
}

/// 面向管理后台展示的统一插件订阅视图。
#[derive(Debug, Clone, Serialize)]
pub struct SubscriptionView {
    pub id: String,
    pub plugin_id: String,
    pub plugin_display_name: String,
    pub topic: String,
    pub topic_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_mode: Option<SubscriptionTopicMode>,
    pub subject_key: String,
    pub subject_label: String,
    pub scope: SubscriptionScope,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub owner_user_id: Option<String>,
    pub owner_username: Option<String>,
    pub target_kind: String,
    pub platform: String,
    pub namespace: String,
    pub native_parent_id: String,
    pub native_target_id: String,
    pub preferred_instance_id: Option<String>,
    pub preferred_bot_id: Option<String>,
    pub enabled: bool,
    pub pause_reason: Option<String>,
    pub data: serde_json::Value,
    pub revision: String,
    pub delivery_cursor: Option<String>,
    pub last_delivered_at_ms: Option<String>,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub created_at_ms: String,
    pub updated_at_ms: String,
}

/// 已安装插件静态声明的订阅主题目录条目。
#[derive(Debug, Clone, Serialize)]
pub struct SubscriptionTopicCatalogItem {
    pub plugin_id: String,
    pub plugin_display_name: String,
    pub plugin_enabled: bool,
    pub topic: String,
    pub title: String,
    pub description: String,
    pub mode: SubscriptionTopicMode,
    pub supported_targets: Vec<SdkTargetKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_hint: Option<String>,
}

/// 汇总已安装插件声明的全部订阅主题（按插件名与主题名排序）。
pub(crate) fn collect_topic_catalog(
    infos: &HashMap<String, PluginInfoView>,
    include_service_plugins: bool,
) -> Vec<SubscriptionTopicCatalogItem> {
    let mut items = Vec::new();
    for (plugin_id, info) in infos {
        if !include_service_plugins && info.plugin_role.is_service() {
            continue;
        }
        for spec in &info.subscription_topics {
            items.push(SubscriptionTopicCatalogItem {
                plugin_id: plugin_id.clone(),
                plugin_display_name: info.display_name.clone(),
                plugin_enabled: info.enabled,
                topic: spec.topic.clone(),
                title: spec.title.clone(),
                description: spec.description.clone(),
                mode: spec.mode,
                supported_targets: spec.supported_targets.clone(),
                schedule_hint: spec.schedule_hint.clone(),
            });
        }
    }
    items.sort_by(|a, b| {
        a.plugin_id
            .cmp(&b.plugin_id)
            .then_with(|| a.topic.cmp(&b.topic))
    });
    items
}

fn find_topic_spec<'a>(
    infos: &'a HashMap<String, PluginInfoView>,
    plugin_id: &str,
    topic: &str,
) -> Option<&'a SubscriptionTopicSpec> {
    infos
        .get(plugin_id)?
        .subscription_topics
        .iter()
        .find(|spec| spec.topic == topic)
}

/// 从 `nuono_groups.native_parent_id` 存储的 `[1, IdentityRef]` JSON 提取原生父级标识。
pub(crate) fn group_target_parts(
    group: &nuono_runtime::db::groups::Group,
) -> (SubscriptionTargetKind, String) {
    if group.conversation_kind.starts_with("channel:") {
        let parent = serde_json::from_str::<serde_json::Value>(&group.native_parent_id)
            .ok()
            .and_then(|val| {
                val.as_array()?
                    .get(1)?
                    .get("value")?
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| group.native_parent_id.clone());
        (SubscriptionTargetKind::Channel, parent)
    } else {
        (SubscriptionTargetKind::Group, String::new())
    }
}

/// 批量补齐插件显示名、主题中文标题、群名称与账号显示名，构造前端视图列表。
pub(crate) async fn hydrate_subscription_views(
    db: &nuono_runtime::db::Database,
    infos: &HashMap<String, PluginInfoView>,
    rows: Vec<PluginSubscription>,
    redact_personal_data_for: Option<i64>,
) -> nuono_runtime::Result<Vec<SubscriptionView>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let group_ids: Vec<i64> = rows.iter().filter_map(|row| row.group_id).collect();
    let user_ids: Vec<i64> = rows.iter().filter_map(|row| row.owner_user_id).collect();
    let groups = db.groups_by_ids(&group_ids).await?;
    let users = db.users_by_ids(&user_ids).await?;

    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        let plugin_display_name = infos
            .get(&row.plugin_id)
            .map(|info| info.display_name.clone())
            .unwrap_or_else(|| row.plugin_id.clone());
        let topic_spec = find_topic_spec(infos, &row.plugin_id, &row.topic);
        let topic_title = topic_spec
            .map(|spec| spec.title.clone())
            .unwrap_or_else(|| row.topic.clone());
        let topic_mode = topic_spec.map(|spec| spec.mode);
        let scope = if row.owner_user_id.is_some() {
            SubscriptionScope::User
        } else {
            SubscriptionScope::Group
        };
        let group_name = row.group_id.and_then(|gid| {
            groups.get(&gid).map(|g| {
                if g.display_name.trim().is_empty() {
                    g.native_group_id.clone()
                } else {
                    g.display_name.clone()
                }
            })
        });
        let owner_username = row.owner_user_id.map(|uid| {
            users
                .get(&uid)
                .map(|u| {
                    if !u.display_name.trim().is_empty() {
                        u.display_name.clone()
                    } else if let Some(username) = u.username.as_deref() {
                        username.to_owned()
                    } else {
                        format!("用户 #{uid}")
                    }
                })
                .unwrap_or_else(|| format!("用户 #{uid}"))
        });
        let should_redact = redact_personal_data_for
            .is_some_and(|viewer_id| row.owner_user_id.is_some_and(|owner| owner != viewer_id));
        let data = if should_redact {
            serde_json::json!({})
        } else {
            serde_json::from_str::<serde_json::Value>(&row.data_json)
                .unwrap_or_else(|_| serde_json::json!({}))
        };
        views.push(SubscriptionView {
            id: row.id.to_string(),
            plugin_id: row.plugin_id,
            plugin_display_name,
            topic: row.topic,
            topic_title,
            topic_mode,
            subject_key: row.subject_key,
            subject_label: row.subject_label,
            scope,
            group_id: row.group_id.map(|id| id.to_string()),
            group_name,
            owner_user_id: row.owner_user_id.map(|id| id.to_string()),
            owner_username,
            target_kind: row.target_kind,
            platform: row.platform,
            namespace: row.namespace,
            native_parent_id: row.native_parent_id,
            native_target_id: row.native_target_id,
            preferred_instance_id: row.preferred_instance_id,
            preferred_bot_id: row.preferred_bot_id,
            enabled: row.enabled,
            pause_reason: row.pause_reason,
            data,
            revision: row.revision.to_string(),
            delivery_cursor: row.delivery_cursor,
            last_delivered_at_ms: row.last_delivered_at_ms.map(|ms| ms.to_string()),
            consecutive_failures: row.consecutive_failures,
            last_error: row.last_error,
            created_at_ms: row.created_at_ms.to_string(),
            updated_at_ms: row.updated_at_ms.to_string(),
        });
    }
    Ok(views)
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    plugin_id: Option<String>,
    topic: Option<String>,
    scope: Option<String>,
    group_id: Option<String>,
    owner_user_id: Option<String>,
    enabled: Option<bool>,
    after_id: Option<String>,
    limit: Option<u64>,
}

async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiReply<Vec<SubscriptionView>> {
    let scope = match query
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some("group") => Some(SubscriptionScope::Group),
        Some("user") => Some(SubscriptionScope::User),
        Some(_) => return ApiResponse::bad_request("scope 仅支持 group 或 user"),
        None => None,
    };
    let group_id = match query
        .group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) if id > 0 => Some(id),
            _ => return ApiResponse::bad_request("group_id 必须为正整数"),
        },
        None => None,
    };
    let owner_user_id = match query
        .owner_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) if id > 0 => Some(id),
            _ => return ApiResponse::bad_request("owner_user_id 必须为正整数"),
        },
        None => None,
    };
    let after_id = match query
        .after_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) if id >= 0 => Some(id),
            _ => return ApiResponse::bad_request("after_id 必须为非负整数"),
        },
        None => None,
    };

    let filter = SubscriptionFilter {
        plugin_id: query
            .plugin_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        topic: query
            .topic
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        subject_key: None,
        scope,
        group_id,
        owner_user_id,
        enabled: query.enabled,
        after_id,
        limit: query.limit.or(Some(200)),
    };
    let rows = match state.db.list_plugin_subscriptions(&filter).await {
        Ok(rows) => rows,
        Err(err) => return ApiResponse::from_err(&err),
    };
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    ApiResponse::from_result(hydrate_subscription_views(&state.db, &infos, rows, None).await)
}

async fn list_topics(State(state): State<AppState>) -> ApiReply<Vec<SubscriptionTopicCatalogItem>> {
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    ApiResponse::ok(collect_topic_catalog(&infos, true))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateGroupSubscriptionBody {
    plugin_id: String,
    topic: String,
    group_id: String,
    #[serde(default)]
    subject_key: String,
    #[serde(default)]
    subject_label: String,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreateGroupSubscriptionBody>,
) -> ApiReply<SubscriptionView> {
    let plugin_id = body.plugin_id.trim();
    let topic = body.topic.trim();
    if plugin_id.is_empty() || topic.is_empty() {
        return ApiResponse::bad_request("plugin_id 与 topic 不能为空");
    }
    let Ok(group_id) = body.group_id.trim().parse::<i64>() else {
        return ApiResponse::bad_request("group_id 必须为正整数");
    };
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    let Some(spec) = find_topic_spec(&infos, plugin_id, topic) else {
        return ApiResponse::bad_request("指定插件未声明该订阅主题");
    };
    let Some(group) = (match state.db.group_by_id(group_id).await {
        Ok(group) => group,
        Err(err) => return ApiResponse::from_err(&err),
    }) else {
        return ApiResponse::not_found("群对象不存在");
    };
    let (target_kind, native_parent_id) = group_target_parts(&group);
    let sdk_kind = match target_kind {
        SubscriptionTargetKind::Channel => SdkTargetKind::Channel,
        _ => SdkTargetKind::Group,
    };
    if !spec.supported_targets.contains(&sdk_kind) {
        return ApiResponse::bad_request("该订阅主题不支持当前群或频道会话类型");
    }
    let subject_key = match spec.mode {
        SubscriptionTopicMode::Toggle => String::new(),
        SubscriptionTopicMode::Subject => {
            let trimmed = body.subject_key.trim();
            if trimmed.is_empty() {
                return ApiResponse::bad_request("监听型主题必须填写订阅对象标识（subject_key）");
            }
            trimmed.to_owned()
        }
        _ => body.subject_key.trim().to_owned(),
    };
    let subject_label = if body.subject_label.trim().is_empty() {
        spec.title.clone()
    } else {
        body.subject_label.trim().to_owned()
    };
    let data_json = match body.data {
        Some(val) => match serde_json::to_string(&val) {
            Ok(json) => json,
            Err(err) => return ApiResponse::bad_request(format!("附加数据序列化失败: {err}")),
        },
        None => "{}".to_owned(),
    };
    let created = match state
        .db
        .upsert_group_subscription(&UpsertGroupSubscription {
            plugin_id: plugin_id.to_owned(),
            topic: topic.to_owned(),
            subject_key,
            subject_label,
            group_id: group.id,
            target_kind,
            platform: group.platform.clone(),
            namespace: group.namespace.clone(),
            native_parent_id,
            native_target_id: group.native_group_id.clone(),
            preferred_instance_id: None,
            preferred_bot_id: None,
            data_json,
        })
        .await
    {
        Ok(row) => row,
        Err(err) => return ApiResponse::from_err(&err),
    };
    match hydrate_subscription_views(&state.db, &infos, vec![created], None).await {
        Ok(mut items) => match items.pop() {
            Some(view) => ApiResponse::ok(view),
            None => ApiResponse::internal("构造订阅视图失败"),
        },
        Err(err) => ApiResponse::from_err(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToggleSubscriptionBody {
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

async fn toggle(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ToggleSubscriptionBody>,
) -> ApiReply<SubscriptionView> {
    let change = if body.enabled {
        SubscriptionStateChange::Enable
    } else {
        SubscriptionStateChange::Pause {
            reason: body.reason.or_else(|| Some("管理员手动暂停".into())),
        }
    };
    let updated = match state.db.set_plugin_subscription_state(id, change).await {
        Ok(Some(row)) => row,
        Ok(None) => return ApiResponse::not_found("订阅记录不存在"),
        Err(err) => return ApiResponse::from_err(&err),
    };
    let infos = state.manager.plugin_host.installed_plugin_infos().await;
    match hydrate_subscription_views(&state.db, &infos, vec![updated], None).await {
        Ok(mut items) => match items.pop() {
            Some(view) => ApiResponse::ok(view),
            None => ApiResponse::internal("构造订阅视图失败"),
        },
        Err(err) => ApiResponse::from_err(&err),
    }
}

async fn remove(State(state): State<AppState>, Path(id): Path<i64>) -> ApiReply<()> {
    match state.db.delete_plugin_subscription_by_id(id).await {
        Ok(true) => ApiResponse::ok(()),
        Ok(false) => ApiResponse::not_found("订阅记录不存在"),
        Err(err) => ApiResponse::from_err(&err),
    }
}
