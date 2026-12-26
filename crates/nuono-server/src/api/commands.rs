use std::collections::HashMap;
use std::str::FromStr;

use crate::AppState;
use crate::api::ApiResponse;
use crate::api::input::ApiJson as Json;
use crate::middleware::CallerIdentity;
use axum::{
    Extension,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use nuono_runtime::config::{
    ConfigValue, CoreCommandPolicy, CoreCommandsConfig, HelpCardConfig, is_safe_help_card_filename,
};
use nuono_runtime::core::TriggerRegistry;
use nuono_runtime::core_commands::{CoreCommandPermission, resolve_commands};
use serde::{Deserialize, Serialize};
use tokio::fs;
use uuid::Uuid;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandOrigin {
    Core,
    #[default]
    Plugin,
}

#[derive(Debug, Serialize)]
pub struct CommandView {
    pub origin: CommandOrigin,
    pub name: String,
    pub display_name: Option<String>,
    pub aliases: Vec<String>,
    /// 系统核心指令的内置前缀触发形式（例如 `nuono 帮助`、`nuono help`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub builtin_triggers: Vec<String>,
    /// 所属插件配置的命令前缀（空列表表示无需前缀，用于前端精确冲突分析）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefixes: Vec<String>,
    pub description: String,
    pub usage: String,
    pub permission: String,
    /// 不可下调的最低安全权限下限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_permission: Option<String>,
    /// 当前生效的触发聊天场景（`all` / `group_only` / `private_only`）。
    pub chat_scope: String,
    /// 插件声明的触发场景边界。
    pub declared_chat_scope: String,
    pub priority: i32,
    pub plugin_name: Option<String>,
    pub group: Option<String>,
    pub trigger_type: String,
    pub enabled: bool,
    pub strip_prefix: bool,
}

#[derive(Debug, Serialize)]
pub struct CoreCommandItemView {
    pub id: String,
    pub name: String,
    pub english: String,
    pub display_name: String,
    pub description: String,
    pub usage: String,
    pub enabled: bool,
    pub permission: String,
    pub default_permission: String,
    pub min_permission: String,
    pub aliases: Vec<String>,
    pub builtin_triggers: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct HelpCardConfigView {
    pub appearance: String,
    pub background_blur: u8,
    pub banner_url: Option<String>,
    pub background_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CoreCommandsConfigView {
    pub prefix: String,
    pub commands: Vec<CoreCommandItemView>,
    pub help_card: HelpCardConfigView,
}

#[derive(Debug, Deserialize)]
pub struct UpdateCoreCommandPolicy {
    pub id: String,
    pub enabled: bool,
    pub permission: String,
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateHelpCardPayload {
    pub appearance: String,
    #[serde(default)]
    pub background_blur: Option<u8>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateCoreCommandsPayload {
    pub prefix: String,
    pub commands: Vec<UpdateCoreCommandPolicy>,
    #[serde(default)]
    pub help_card: Option<UpdateHelpCardPayload>,
}

fn help_card_view(config: &HelpCardConfig) -> HelpCardConfigView {
    let banner_url = config
        .banner_file
        .as_deref()
        .filter(|name| is_safe_help_card_filename(name))
        .map(|name| format!("/api/commands/core/help-card/image/banner?v={name}"));
    let background_url = config
        .background_file
        .as_deref()
        .filter(|name| is_safe_help_card_filename(name))
        .map(|name| format!("/api/commands/core/help-card/image/background?v={name}"));
    HelpCardConfigView {
        appearance: config.effective_appearance().to_owned(),
        background_blur: config.background_blur,
        banner_url,
        background_url,
    }
}

fn core_config_view(config: &CoreCommandsConfig) -> CoreCommandsConfigView {
    let prefix = config.effective_prefix().to_owned();
    let commands = resolve_commands(config)
        .into_iter()
        .map(|item| CoreCommandItemView {
            id: item.definition.key.into(),
            name: item.definition.name.into(),
            english: item.definition.english.into(),
            display_name: item.definition.display_name.into(),
            description: item.definition.description.into(),
            usage: item.usage,
            enabled: item.enabled,
            permission: item.permission.as_str().into(),
            default_permission: item.definition.default_permission.as_str().into(),
            min_permission: item.definition.min_permission.as_str().into(),
            aliases: item.aliases,
            builtin_triggers: item.builtin_triggers,
        })
        .collect();
    CoreCommandsConfigView {
        prefix,
        commands,
        help_card: help_card_view(&config.help_card),
    }
}

pub async fn list_commands(
    State(state): State<AppState>,
) -> crate::api::ApiReply<Vec<CommandView>> {
    let plugin_prefixes: HashMap<String, Vec<String>> = state
        .manager
        .plugin_host
        .list_plugin_configs()
        .await
        .into_iter()
        .map(|cfg| {
            let prefixes = cfg
                .prefix
                .iter()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .collect();
            (cfg.name.clone(), prefixes)
        })
        .collect();

    let registry = &state.manager.event_handler.trigger_registry;
    let mut plugin_commands: Vec<CommandView> = registry
        .get_all_commands()
        .iter()
        .map(|c| {
            let prefixes = c
                .plugin_name
                .as_deref()
                .and_then(|plugin| plugin_prefixes.get(plugin))
                .cloned()
                .unwrap_or_default();
            CommandView {
                origin: CommandOrigin::Plugin,
                name: c.name.clone(),
                display_name: c.display_name.clone(),
                aliases: c.aliases.clone(),
                builtin_triggers: vec![],
                prefixes,
                description: c.description.clone(),
                usage: c.usage.clone(),
                permission: format!("{:?}", c.permission),
                min_permission: Some(format!("{:?}", c.min_permission)),
                chat_scope: c.chat_scope.as_str().to_string(),
                declared_chat_scope: c.declared_chat_scope.as_str().to_string(),
                priority: c.priority,
                plugin_name: c.plugin_name.clone(),
                group: c.group.clone(),
                trigger_type: match c.trigger_type {
                    nuono_runtime::core::TriggerType::Command
                    | nuono_runtime::core::TriggerType::EventCommand => "Command".to_string(),
                    kind => format!("{kind:?}"),
                },
                enabled: c.enabled,
                strip_prefix: c.strip_prefix,
            }
        })
        .collect();
    plugin_commands.sort_by(|a, b| {
        a.plugin_name
            .cmp(&b.plugin_name)
            .then(a.group.cmp(&b.group))
            .then(a.name.cmp(&b.name))
    });

    let config = state.config.snapshot().await;
    let mut result = Vec::with_capacity(
        nuono_runtime::core_commands::definitions().len() + plugin_commands.len(),
    );
    append_core_commands(&mut result, &config.core_commands);
    result.extend(plugin_commands);
    ApiResponse::ok(result)
}

fn append_core_commands(result: &mut Vec<CommandView>, config: &CoreCommandsConfig) {
    result.extend(
        resolve_commands(config)
            .into_iter()
            .map(|item| CommandView {
                origin: CommandOrigin::Core,
                name: item.definition.key.into(),
                display_name: Some(item.definition.display_name.into()),
                aliases: item.aliases,
                builtin_triggers: item.builtin_triggers,
                prefixes: vec![config.effective_prefix().into()],
                description: item.definition.description.into(),
                usage: item.usage,
                permission: item.permission.as_str().into(),
                min_permission: Some(item.definition.min_permission.as_str().into()),
                chat_scope: "all".into(),
                declared_chat_scope: "all".into(),
                priority: 0,
                plugin_name: None,
                group: None,
                trigger_type: "Command".into(),
                enabled: item.enabled,
                strip_prefix: true,
            }),
    );
}

pub async fn get_core_config(
    State(state): State<AppState>,
) -> crate::api::ApiReply<CoreCommandsConfigView> {
    let config = state.manager.core_commands.current_config().await;
    ApiResponse::ok(core_config_view(&config))
}

pub async fn update_core_config(
    State(state): State<AppState>,
    caller: Option<Extension<CallerIdentity>>,
    Json(body): Json<UpdateCoreCommandsPayload>,
) -> crate::api::ApiReply<CoreCommandsConfigView> {
    let mut policies = Vec::with_capacity(body.commands.len());
    for item in body.commands {
        let permission = match CoreCommandPermission::from_str(&item.permission) {
            Ok(value) => value,
            Err(error) => return ApiResponse::from_err(&error),
        };
        policies.push(CoreCommandPolicy {
            id: item.id,
            enabled: item.enabled,
            permission: Some(permission),
            aliases: item.aliases,
        });
    }
    let (appearance, background_blur) = match body.help_card {
        Some(hc) => (Some(hc.appearance), hc.background_blur),
        None => (None, None),
    };
    let saved = match state
        .manager
        .core_commands
        .update_editable_config(body.prefix, policies, appearance, background_blur)
        .await
    {
        Ok(saved) => saved,
        Err(error) => return ApiResponse::from_err(&error),
    };
    let actor = caller.map(|caller| caller.0.username);
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "core_commands.update",
        None,
        actor.as_deref(),
        serde_json::json!({
            "prefix": saved.effective_prefix(),
            "policies": saved.policies,
            "help_card_appearance": saved.help_card.effective_appearance(),
            "help_card_background_blur": saved.help_card.background_blur,
            "source": "dashboard",
        }),
    )
    .await;
    ApiResponse::ok(core_config_view(&saved))
}

fn help_card_image_extension(content_type: &str) -> Option<&'static str> {
    match content_type {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn help_card_image_content_type(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

fn is_valid_help_card_slot(slot: &str) -> bool {
    matches!(slot, "banner" | "background")
}

async fn get_help_card_image(
    State(state): State<AppState>,
    crate::api::input::ApiPath(slot): crate::api::input::ApiPath<String>,
) -> Response {
    if !is_valid_help_card_slot(&slot) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let config = state.manager.core_commands.current_config().await;
    let filename = match slot.as_str() {
        "banner" => config.help_card.banner_file,
        "background" => config.help_card.background_file,
        _ => None,
    };
    let Some(name) = filename.filter(|value| is_safe_help_card_filename(value)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = state.paths.help_card_assets().join(&name);
    let Ok(bytes) = fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let content_type = help_card_image_content_type(&name);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn upload_help_card_image(
    State(state): State<AppState>,
    crate::api::input::ApiPath(slot): crate::api::input::ApiPath<String>,
    caller: Option<Extension<CallerIdentity>>,
    crate::api::input::ApiMultipart(mut multipart): crate::api::input::ApiMultipart,
) -> crate::api::ApiReply<CoreCommandsConfigView> {
    if !is_valid_help_card_slot(&slot) {
        return ApiResponse::bad_request("仅支持上传 banner（顶图）或 background（背景图）");
    }

    let upload_dir = state.paths.help_card_assets();
    if let Err(error) = fs::create_dir_all(&upload_dir).await {
        return ApiResponse::internal(error);
    }

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return super::input::multipart_error(error),
        };
        if field.name().unwrap_or("") != "file" {
            continue;
        }
        let content_type = field.content_type().unwrap_or("").to_owned();
        let Some(ext) = help_card_image_extension(&content_type) else {
            return crate::api::ApiReply::error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "仅支持 PNG、JPEG、WebP 或 GIF 图片",
            );
        };
        let data = match field.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => return super::input::multipart_error(error),
        };
        if let Err(error) = nuono_plugin::help::validate_help_backdrop_image(&data) {
            return ApiResponse::bad_request(error.to_string());
        }

        let filename = format!("{slot}-{}.{}", Uuid::new_v4(), ext);
        let filepath = upload_dir.join(&filename);
        if let Err(error) = fs::write(&filepath, &data).await {
            return ApiResponse::internal(error);
        }

        let (saved, previous) = match state
            .manager
            .core_commands
            .update_help_card_asset(&slot, Some(filename.clone()))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                let _ = fs::remove_file(&filepath).await;
                return ApiResponse::from_err(&error);
            }
        };

        if let Some(old) = previous
            && old != filename
            && is_safe_help_card_filename(&old)
        {
            let _ = fs::remove_file(upload_dir.join(old)).await;
        }

        let actor = caller.map(|caller| caller.0.username);
        let _ = nuono_runtime::audit::record_event(
            &state.db,
            "core_commands.help_card_image_upload",
            None,
            actor.as_deref(),
            serde_json::json!({ "slot": slot, "filename": filename, "source": "dashboard" }),
        )
        .await;
        return ApiResponse::ok(core_config_view(&saved));
    }

    ApiResponse::bad_request("未找到上传的图片文件")
}

async fn delete_help_card_image(
    State(state): State<AppState>,
    crate::api::input::ApiPath(slot): crate::api::input::ApiPath<String>,
    caller: Option<Extension<CallerIdentity>>,
) -> crate::api::ApiReply<CoreCommandsConfigView> {
    if !is_valid_help_card_slot(&slot) {
        return ApiResponse::bad_request("仅支持清除 banner（顶图）或 background（背景图）");
    }
    let (saved, previous) = match state
        .manager
        .core_commands
        .update_help_card_asset(&slot, None)
        .await
    {
        Ok(result) => result,
        Err(error) => return ApiResponse::from_err(&error),
    };
    if let Some(old) = previous
        && is_safe_help_card_filename(&old)
    {
        let _ = fs::remove_file(state.paths.help_card_assets().join(old)).await;
    }
    let actor = caller.map(|caller| caller.0.username);
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "core_commands.help_card_image_delete",
        None,
        actor.as_deref(),
        serde_json::json!({ "slot": slot, "source": "dashboard" }),
    )
    .await;
    ApiResponse::ok(core_config_view(&saved))
}

pub fn router() -> axum::Router<AppState> {
    let help_card_image_router = axum::Router::new()
        .route(
            "/core/help-card/image/{slot}",
            axum::routing::get(get_help_card_image)
                .post(upload_help_card_image)
                .delete(delete_help_card_image),
        )
        .layer(axum::extract::DefaultBodyLimit::max(6 * 1024 * 1024));

    axum::Router::new()
        .route("/", axum::routing::get(list_commands))
        .route(
            "/core/config",
            axum::routing::get(get_core_config).put(update_core_config),
        )
        .merge(help_card_image_router)
        .route("/{name}/toggle", axum::routing::post(toggle_command))
        .route(
            "/{name}/policy",
            axum::routing::patch(update_command_policy),
        )
}

#[derive(serde::Deserialize)]
pub struct CommandPolicyUpdatePayload {
    pub plugin_name: String,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub chat_scope: Option<String>,
}

#[derive(serde::Serialize)]
pub struct CommandPolicyUpdatedView {
    pub name: String,
    pub enabled: bool,
    pub permission: String,
    pub min_permission: String,
    pub chat_scope: String,
    pub declared_chat_scope: String,
}

/// 更新插件单条指令的运行期策略（开关、触发权限、触发场景），立即生效并持久化。
pub async fn update_command_policy(
    State(state): State<AppState>,
    crate::api::input::ApiPath(name): crate::api::input::ApiPath<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(body): Json<CommandPolicyUpdatePayload>,
) -> crate::api::ApiReply<CommandPolicyUpdatedView> {
    use nuono_plugin::{
        CommandChatScope, CommandPolicyError, CommandPolicyOverride, CommandPolicyPatch,
        PermissionLevel,
    };

    let permission = match body.permission.as_deref() {
        Some(raw) => match PermissionLevel::parse(raw) {
            Some(level) => Some(level),
            None => return ApiResponse::bad_request("无效的权限等级"),
        },
        None => None,
    };
    let chat_scope = match body.chat_scope.as_deref() {
        Some(raw) => match CommandChatScope::parse(raw) {
            Some(scope) => Some(scope),
            None => {
                return ApiResponse::bad_request(
                    "无效的触发场景，请使用 all、group_only 或 private_only",
                );
            }
        },
        None => None,
    };
    if body.enabled.is_none() && permission.is_none() && chat_scope.is_none() {
        return ApiResponse::bad_request("请至少提供 enabled、permission 或 chat_scope 中的一项");
    }

    let registry = &state.manager.event_handler.trigger_registry;
    let updated = match registry.update_command_policy_scoped(
        Some(&body.plugin_name),
        body.group.as_deref(),
        &name,
        CommandPolicyPatch {
            enabled: body.enabled,
            permission,
            chat_scope,
        },
    ) {
        Ok(cmd) => cmd,
        Err(CommandPolicyError::NotFound) => return ApiResponse::not_found("指令不存在"),
        Err(err) => return ApiResponse::bad_request(err.to_string()),
    };

    if let Err(e) = state
        .plugin_config
        .ensure_service_fields(&body.plugin_name)
        .await
    {
        return ApiResponse::from_err(&e);
    }

    let mut values = state
        .plugin_config
        .get_values(&body.plugin_name)
        .await
        .unwrap_or_default();

    let command_key = TriggerRegistry::command_config_key(body.group.as_deref(), &name);

    if let Some(enabled) = body.enabled {
        let mut disabled = match values.get("disabled_commands") {
            Some(ConfigValue::ListStr(v)) => v.clone(),
            _ => Vec::new(),
        };
        if enabled {
            disabled.retain(|item| item != &name && item != &command_key);
        } else if !disabled.iter().any(|item| item == &command_key) {
            disabled.push(command_key.clone());
            disabled.sort();
        }
        values.insert(
            "disabled_commands".to_string(),
            ConfigValue::ListStr(disabled),
        );
    }

    let mut overrides: HashMap<String, CommandPolicyOverride> = match values.get("command_policies")
    {
        Some(ConfigValue::String(raw)) if !raw.trim().is_empty() => {
            serde_json::from_str(raw).unwrap_or_default()
        }
        _ => HashMap::new(),
    };
    let next_override = CommandPolicyOverride {
        permission: (updated.permission != updated.min_permission).then_some(updated.permission),
        chat_scope: (updated.chat_scope != updated.declared_chat_scope)
            .then_some(updated.chat_scope),
    };
    overrides.remove(&name);
    if next_override.is_empty() {
        overrides.remove(&command_key);
    } else {
        overrides.insert(command_key, next_override);
    }
    let serialized = match serde_json::to_string(&overrides) {
        Ok(json) => json,
        Err(err) => return ApiResponse::bad_request(format!("序列化指令策略失败: {err}")),
    };
    values.insert(
        "command_policies".to_string(),
        ConfigValue::String(serialized),
    );

    if let Err(e) = state
        .plugin_config
        .set_values(&body.plugin_name, values)
        .await
    {
        return ApiResponse::from_err(&e);
    }

    let actor = caller.map(|caller| caller.0.username);
    let _ = nuono_runtime::audit::record_event(
        &state.db,
        "plugin_command.policy_update",
        None,
        actor.as_deref(),
        serde_json::json!({
            "plugin": body.plugin_name,
            "group": body.group,
            "command": name,
            "enabled": updated.enabled,
            "permission": updated.permission.as_str(),
            "chat_scope": updated.chat_scope.as_str(),
            "source": "dashboard",
        }),
    )
    .await;

    ApiResponse::ok(CommandPolicyUpdatedView {
        name: updated.name.clone(),
        enabled: updated.enabled,
        permission: updated.permission.as_str().to_string(),
        min_permission: updated.min_permission.as_str().to_string(),
        chat_scope: updated.chat_scope.as_str().to_string(),
        declared_chat_scope: updated.declared_chat_scope.as_str().to_string(),
    })
}

#[derive(serde::Deserialize)]
pub struct TogglePayload {
    pub enabled: bool,
    #[serde(default)]
    pub origin: CommandOrigin,
    #[serde(default)]
    pub plugin_name: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

impl TogglePayload {
    fn target(&self) -> Result<CommandOrigin, &'static str> {
        if self.origin == CommandOrigin::Core
            && (self.plugin_name.is_some() || self.group.is_some())
        {
            return Err("系统核心指令不能指定插件或分组归属");
        }
        Ok(self.origin)
    }
}

pub async fn toggle_command(
    State(state): State<AppState>,
    crate::api::input::ApiPath(name): crate::api::input::ApiPath<String>,
    caller: Option<Extension<CallerIdentity>>,
    Json(body): Json<TogglePayload>,
) -> crate::api::ApiReply<()> {
    match body.target() {
        Ok(CommandOrigin::Core) => {
            if let Err(error) = state
                .manager
                .core_commands
                .set_enabled(&name, body.enabled)
                .await
            {
                return ApiResponse::from_err(&error);
            }
            let actor = caller.map(|caller| caller.0.username);
            let _ = nuono_runtime::audit::record_event(
                &state.db,
                "core_command.toggle",
                None,
                actor.as_deref(),
                serde_json::json!({"command": name, "enabled": body.enabled, "source": "dashboard"}),
            )
            .await;
            return ApiResponse::ok(());
        }
        Ok(CommandOrigin::Plugin) => {}
        Err(error) => return ApiResponse::bad_request(error),
    }
    let registry = &state.manager.event_handler.trigger_registry;

    let changed = if body.plugin_name.is_some() || body.group.is_some() {
        registry.toggle_command_scoped(
            body.plugin_name.as_deref(),
            body.group.as_deref(),
            &name,
            body.enabled,
        )
    } else {
        registry.toggle_command(&name, body.enabled)
    };

    if !changed {
        return crate::api::ApiResponse::not_found("指令不存在");
    }

    if let Some(plugin_name) = body.plugin_name.as_deref() {
        if let Err(e) = state.plugin_config.ensure_service_fields(plugin_name).await {
            return crate::api::ApiResponse::from_err(&e);
        }

        let mut values = state
            .plugin_config
            .get_values(plugin_name)
            .await
            .unwrap_or_default();

        let mut disabled = match values.get("disabled_commands") {
            Some(ConfigValue::ListStr(v)) => v.clone(),
            _ => Vec::new(),
        };

        let command_key = TriggerRegistry::command_config_key(body.group.as_deref(), &name);

        if body.enabled {
            disabled.retain(|item| item != &name && item != &command_key);
        } else if !disabled.iter().any(|item| item == &command_key) {
            disabled.push(command_key);
            disabled.sort();
        }

        values.insert(
            "disabled_commands".to_string(),
            ConfigValue::ListStr(disabled),
        );

        if let Err(e) = state.plugin_config.set_values(plugin_name, values).await {
            return crate::api::ApiResponse::from_err(&e);
        }
    }

    crate::api::ApiResponse::ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_origin_keeps_same_name_core_and_plugin_targets_separate() {
        let plugin: TogglePayload = serde_json::from_value(serde_json::json!({
            "enabled": false, "plugin_name": "Example", "group": "maintenance"
        }))
        .unwrap();
        let core: TogglePayload = serde_json::from_value(serde_json::json!({
            "enabled": false, "origin": "core"
        }))
        .unwrap();
        assert_eq!(plugin.target().unwrap(), CommandOrigin::Plugin);
        assert_eq!(core.target().unwrap(), CommandOrigin::Core);

        let ambiguous: TogglePayload = serde_json::from_value(serde_json::json!({
            "enabled": false, "origin": "core", "plugin_name": "Example"
        }))
        .unwrap();
        assert!(ambiguous.target().is_err());
        assert!(
            serde_json::from_value::<TogglePayload>(serde_json::json!({
                "enabled": false, "origin": "unknown"
            }))
            .is_err()
        );
    }

    #[test]
    fn list_keeps_core_and_plugin_names_and_enabled_states_independent() {
        let key = nuono_runtime::core_commands::definitions()[0].key;
        let mut commands = vec![CommandView {
            origin: CommandOrigin::Plugin,
            name: key.into(),
            display_name: Some("Plugin title".into()),
            aliases: vec![],
            builtin_triggers: vec![],
            prefixes: vec![],
            description: "plugin command".into(),
            usage: key.into(),
            permission: "Everyone".into(),
            min_permission: Some("Everyone".into()),
            chat_scope: "all".into(),
            declared_chat_scope: "all".into(),
            priority: 1,
            plugin_name: Some("Example".into()),
            group: None,
            trigger_type: "Command".into(),
            enabled: true,
            strip_prefix: true,
        }];
        let config = CoreCommandsConfig {
            prefix: "bot".into(),
            policies: vec![CoreCommandPolicy {
                id: key.into(),
                enabled: false,
                permission: Some(CoreCommandPermission::GroupAdmin),
                aliases: vec!["菜单".into()],
            }],
            help_card: HelpCardConfig::default(),
        };
        append_core_commands(&mut commands, &config);
        let matching: Vec<_> = commands
            .iter()
            .filter(|command| command.name == key)
            .collect();
        assert_eq!(matching.len(), 2);
        assert_eq!(matching[0].origin, CommandOrigin::Plugin);
        assert!(matching[0].enabled);
        assert_eq!(matching[0].display_name.as_deref(), Some("Plugin title"));
        assert_eq!(matching[1].origin, CommandOrigin::Core);
        assert!(!matching[1].enabled);
        assert_eq!(matching[1].permission, "GroupAdmin");
        assert_eq!(matching[1].aliases, vec!["菜单"]);
        assert!(matching[1].usage.starts_with("bot "));
        assert!(matching[1].plugin_name.is_none());
    }
}
