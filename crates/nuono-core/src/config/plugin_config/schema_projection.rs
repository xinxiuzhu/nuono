//! 插件配置表单 Schema 派生、数据库值合并与类型校验辅助函数。

use std::collections::HashMap;

use crate::config::schema::{
    ConfigField, ConfigSchema, ConfigValue, StructuredConfig, StructuredConfigField,
};
use crate::core::config_schema::{ConfigFieldType, PluginConfigField};
use crate::core::plugin_service::{PluginArea, ServicePolicy};
use crate::error::{NuonoError, Result};

pub(super) fn toml_contains_datetime(value: &toml::Value) -> bool {
    match value {
        toml::Value::Datetime(_) => true,
        toml::Value::Array(values) => values.iter().any(toml_contains_datetime),
        toml::Value::Table(values) => values.values().any(toml_contains_datetime),
        _ => false,
    }
}

pub fn secret_fields(schema: &ConfigSchema) -> Vec<String> {
    schema.iter().filter(|(_,field)|matches!(field,ConfigField::String{widget:Some(widget),..} if widget=="password" || widget=="token")).map(|(key,_)|key.clone()).collect()
}

pub(super) fn database_values(
    schema: &ConfigSchema,
    saved: &nuono_storage::plugins::PluginConfiguration,
) -> Result<StructuredConfig> {
    let mut result: StructuredConfig = schema
        .iter()
        .map(|(key, field)| (key.clone(), StructuredConfigField::from_config_field(field)))
        .collect();
    for (key, raw) in saved.values.iter().chain(&saved.service) {
        let field = schema.get(key).ok_or_else(|| {
            NuonoError::ConfigValidation(format!("已保存配置字段 {key} 未声明，需要显式转换"))
        })?;
        let value: ConfigValue = serde_json::from_value(raw.clone())
            .map_err(|_| NuonoError::ConfigValidation(format!("插件配置字段 {key} 类型错误")))?;
        validate_config_value(key, &value, field).map_err(NuonoError::ConfigValidation)?;
        if let Some(entry) = result.get_mut(key) {
            set_entry_data(key, entry, value)?;
        }
    }
    for (key, field) in schema {
        if let Some(entry) = result.get(key) {
            validate_config_value(key, &entry.data_value(), field)
                .map_err(NuonoError::ConfigValidation)?;
        }
    }
    Ok(result)
}

/// 将插件公开的字段声明转换为管理端与持久化层共享的 schema。
///
/// `group_scoped` 从插件声明原样带过来 —— 这里是它进入授权判据的唯一入口，
/// 所以不做任何加工，插件没标就是 false。
pub fn plugin_fields_to_schema(fields: &[PluginConfigField]) -> Result<ConfigSchema> {
    nuono_plugin::config_validation::validate_config_fields(fields)
        .map_err(NuonoError::ConfigValidation)?;
    Ok(fields
        .iter()
        .map(|field| {
            let section = field.section.clone();
            let group_scoped = field.group_scoped;
            let user_scoped = field.user_scoped;
            let ui = field.effective_ui();
            let options: Vec<String> = ui
                .options
                .iter()
                .map(|option| option.value.clone())
                .collect();
            let schema = match &field.field_type {
                ConfigFieldType::Boolean | ConfigFieldType::Switch => ConfigField::Bool {
                    title: field.label.clone(),
                    desc: field.description.clone(),
                    default: field.default.as_bool().unwrap_or(false),
                    section,
                    group_scoped,
                    user_scoped,
                    ui,
                },
                ConfigFieldType::Number => ConfigField::Int {
                    title: field.label.clone(),
                    desc: field.description.clone(),
                    default: field.default.as_i64().unwrap_or(0),
                    min: field.min,
                    max: field.max,
                    section,
                    group_scoped,
                    user_scoped,
                    ui,
                },
                ConfigFieldType::Float => ConfigField::Float {
                    title: field.label.clone(),
                    desc: field.description.clone(),
                    default: field.default.as_f64().unwrap_or(0.0),
                    min: field.min.map(|value| value as f64),
                    max: field.max.map(|value| value as f64),
                    section,
                    group_scoped,
                    user_scoped,
                    ui,
                },
                ConfigFieldType::Select => ConfigField::Select {
                    title: field.label.clone(),
                    desc: field.description.clone(),
                    default: field.default.as_str().unwrap_or_default().to_string(),
                    options,
                    section,
                    group_scoped,
                    user_scoped,
                    ui,
                },
                ConfigFieldType::IntegerList | ConfigFieldType::Token => ConfigField::ListStr {
                    title: field.label.clone(),
                    desc: field.description.clone(),
                    default: field
                        .default
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default(),
                    options,
                    section,
                    group_scoped,
                    user_scoped,
                    ui,
                },
                ConfigFieldType::Text | ConfigFieldType::Textarea | ConfigFieldType::Password => {
                    ConfigField::String {
                        title: field.label.clone(),
                        desc: field.description.clone(),
                        default: field.default.as_str().unwrap_or_default().to_string(),
                        options: (!options.is_empty()).then_some(options),
                        section,
                        widget: match field.field_type {
                            ConfigFieldType::Textarea => Some("textarea".into()),
                            ConfigFieldType::Password => Some("password".into()),
                            _ => None,
                        },
                        group_scoped,
                        user_scoped,
                        ui,
                    }
                }
            };
            (field.key.clone(), schema)
        })
        .collect())
}

pub fn is_service_field(key: &str) -> bool {
    key == "auto_listen_enabled" || service_schema(None).contains_key(key)
}

pub(super) fn service_schema(service_config: Option<&ServicePolicy>) -> ConfigSchema {
    let mut structured = StructuredConfig::new();
    // 注入 prefix（插件命令入口前缀，自动监听使用独立能力及开关）
    if !structured.contains_key("prefix") {
        let prefix = service_config
            .map(|cfg| cfg.prefix.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        structured.insert(
            "prefix".to_string(),
            StructuredConfigField::ListStr {
                title: "命令前缀".to_string(),
                desc: "限定插件命令和规则入口，命中后再匹配正文；自动监听独立管理。英文字母不区分大小写，多个前缀取最长匹配".to_string(),
                data: prefix,
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("force_prefix") {
        let force_prefix = service_config
            .map(|cfg| cfg.force_prefix.clone())
            .unwrap_or_default();
        structured.insert(
            "force_prefix".to_string(),
            StructuredConfigField::ListStr {
                title: "额外前缀".to_string(),
                desc: "与插件前缀并列的额外入口；不是需要连续输入的第二层前缀".to_string(),
                data: force_prefix,
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("disable_force_prefix") {
        structured.insert(
            "disable_force_prefix".to_string(),
            StructuredConfigField::Bool {
                title: "禁用额外前缀".to_string(),
                desc: "开启后忽略 force_prefix，只保留插件前缀".to_string(),
                data: service_config
                    .map(|cfg| cfg.disable_force_prefix)
                    .unwrap_or(false),
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("min_permission") {
        structured.insert(
            "min_permission".to_string(),
            StructuredConfigField::Select {
                title: "最低权限等级".to_string(),
                desc: "正序 5 档权限：Everyone < GroupAdmin < GroupOwner < BotAdmin < BotOwner"
                    .to_string(),
                data: service_config
                    .map(|cfg| cfg.min_permission.as_str().to_string())
                    .unwrap_or_else(|| {
                        crate::core::permission::PermissionLevel::Everyone
                            .as_str()
                            .to_string()
                    }),
                options: vec![
                    "Everyone".to_string(),
                    "GroupAdmin".to_string(),
                    "GroupOwner".to_string(),
                    "BotAdmin".to_string(),
                    "BotOwner".to_string(),
                ],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("area") {
        structured.insert(
            "area".to_string(),
            StructuredConfigField::Select {
                title: "生效区域".to_string(),
                desc: "限制插件在群聊、私聊或全部场景生效".to_string(),
                data: service_config
                    .map(|cfg| area_to_string(cfg.area))
                    .unwrap_or_else(|| "ALL".to_string()),
                options: vec!["ALL".to_string(), "GROUP".to_string(), "DIRECT".to_string()],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("black_list") {
        let black_list = service_config
            .map(|cfg| cfg.black_list.clone())
            .unwrap_or_default();
        structured.insert(
            "black_list".to_string(),
            StructuredConfigField::ListStr {
                title: "黑名单".to_string(),
                desc: "禁止使用该插件的用户 ID 或群 ID".to_string(),
                data: black_list,
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("white_list") {
        let white_list = service_config
            .map(|cfg| cfg.white_list.clone())
            .unwrap_or_default();
        structured.insert(
            "white_list".to_string(),
            StructuredConfigField::ListStr {
                title: "白名单".to_string(),
                desc: "非空时，仅允许列表中的用户 ID 或群 ID 使用该插件".to_string(),
                data: white_list,
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("alias") {
        let alias = service_config
            .map(|cfg| cfg.alias.clone())
            .unwrap_or_default();
        structured.insert(
            "alias".to_string(),
            StructuredConfigField::ListStr {
                title: "插件别名".to_string(),
                desc: "插件显示或业务识别使用的别名".to_string(),
                data: alias,
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    if !structured.contains_key("disabled_commands") {
        structured.insert(
            "disabled_commands".to_string(),
            StructuredConfigField::ListStr {
                title: "禁用指令".to_string(),
                desc: "由指令管理自动维护，记录当前插件被禁用的指令".to_string(),
                data: vec![],
                options: vec![],
                section: Some("服务配置".to_string()),
            },
        );
    }

    let mut schema: ConfigSchema = structured
        .into_iter()
        .map(|(key, field)| (key, field.to_config_field()))
        .collect();
    if let Some(enabled) = service_config.and_then(|cfg| cfg.auto_listen_enabled) {
        schema.insert(
            "auto_listen_enabled".into(),
            ConfigField::Bool {
                title: "自动监听".into(),
                desc: "监听插件声明的普通消息；已被显式命令前缀认领的消息不会进入自动监听。可按群覆盖，关闭后仍可使用命令前缀".into(),
                default: enabled,
                section: Some("服务配置".into()),
                group_scoped: true,
                user_scoped: false,
                ui: Default::default(),
            },
        );
    }
    schema
}

pub(super) fn schema_to_defaults(schema: &ConfigSchema) -> HashMap<String, ConfigValue> {
    schema
        .iter()
        .map(|(k, v)| (k.clone(), field_default(v)))
        .collect()
}

fn field_default(field: &ConfigField) -> ConfigValue {
    match field {
        ConfigField::String { default, .. } => ConfigValue::String(default.clone()),
        ConfigField::Bool { default, .. } => ConfigValue::Bool(*default),
        ConfigField::Int { default, .. } => ConfigValue::Int(*default),
        ConfigField::Float { default, .. } => ConfigValue::Float(*default),
        ConfigField::ListStr { default, .. } => ConfigValue::ListStr(default.clone()),
        ConfigField::Select { default, .. } => ConfigValue::String(default.clone()),
    }
}

/// 判断提交的配置值是否与当前代码声明的字段默认值一致（用于持久化层仅保存显式差异）。
pub(super) fn matches_field_default(field: &ConfigField, value: &ConfigValue) -> bool {
    match (field, value) {
        (ConfigField::Float { default, .. }, ConfigValue::Int(v)) => (*v as f64) == *default,
        _ => field_default(field) == *value,
    }
}

pub(super) fn scope_label(target: nuono_app::config_schema::ConfigurationTarget) -> String {
    match target {
        nuono_app::config_schema::ConfigurationTarget::Global => "global".to_owned(),
        nuono_app::config_schema::ConfigurationTarget::User(id) => format!("user:{id}"),
        nuono_app::config_schema::ConfigurationTarget::Group(id) => format!("group:{id}"),
    }
}

/// 清理已不再声明的旧配置键；`allow_business_prune` 仅在同版本同步时开启，
/// 避免掩盖显式版本迁移函数遗漏或写错的业务字段名。
pub(super) fn prune_obsolete_fields(
    schema: &ConfigSchema,
    values: &mut serde_json::Map<String, serde_json::Value>,
    service: &mut serde_json::Map<String, serde_json::Value>,
    allow_business_prune: bool,
) -> Vec<String> {
    let mut pruned = Vec::new();
    if allow_business_prune {
        values.retain(|key, _| {
            if schema.contains_key(key) {
                true
            } else {
                pruned.push(key.clone());
                false
            }
        });
    }
    if !schema.contains_key("auto_listen_enabled")
        && service.remove("auto_listen_enabled").is_some()
    {
        pruned.push("auto_listen_enabled".to_owned());
    }
    pruned
}

fn validate_stored_entry(
    key: &str,
    raw: &serde_json::Value,
    target: nuono_app::config_schema::ConfigurationTarget,
    schema: &ConfigSchema,
    resources: &[nuono_app::configuration_resources::ConfigurationResourceDefinition],
) -> std::result::Result<ConfigValue, String> {
    use nuono_app::config_schema::ConfigurationTarget;
    let field = schema
        .get(key)
        .ok_or_else(|| format!("配置字段 {key} 未在当前声明中定义"))?;
    let permitted = match target {
        ConfigurationTarget::Global => true,
        ConfigurationTarget::User(_) => field.user_scoped(),
        ConfigurationTarget::Group(_) => field.group_scoped(),
    };
    if !permitted {
        return Err(format!("字段 {key} 不允许在当前作用域下覆盖"));
    }
    let value: ConfigValue =
        serde_json::from_value(raw.clone()).map_err(|_| format!("字段 {key} 的持久化类型错误"))?;
    validate_config_value(key, &value, field)?;
    let mut entry = StructuredConfigField::from_config_field(field);
    set_entry_data(key, &mut entry, value).map_err(|error| error.to_string())?;
    if target == ConfigurationTarget::Global
        && let Some(resource) = resources.iter().find(|item| item.key == key)
    {
        let text = raw
            .as_str()
            .ok_or_else(|| "结构配置必须使用 JSON 文本".to_owned())?;
        let parsed: nuono_app::configuration_resources::ConfigurationResource =
            serde_json::from_str(text)
                .map_err(|error| format!("结构配置 JSON 解析失败: {error}"))?;
        resource.check(&parsed).map_err(|error| error.to_string())?;
    }
    Ok(entry.data_value())
}

fn make_field_error(
    scope: &str,
    field: &str,
    raw: Option<&serde_json::Value>,
    is_secret: bool,
    reason: String,
) -> crate::config::PluginConfigFieldError {
    crate::config::PluginConfigFieldError {
        scope: scope.to_owned(),
        field: field.to_owned(),
        old_value: if is_secret { None } else { raw.cloned() },
        redacted: is_secret,
        reason,
    }
}

/// 收集全局与所有用户/群组覆盖中的全部字段校验冲突（不因首条错误提前终止，并自动脱敏密钥旧值）。
pub(super) fn collect_configuration_errors(
    schema: &ConfigSchema,
    resources: &[nuono_app::configuration_resources::ConfigurationResourceDefinition],
    global_values: &serde_json::Map<String, serde_json::Value>,
    global_service: &serde_json::Map<String, serde_json::Value>,
    overrides: &[nuono_storage::plugin_config_migration::PluginOverrideMigrationEntry],
) -> Vec<crate::config::PluginConfigFieldError> {
    use nuono_app::config_schema::ConfigurationTarget;
    let secret_keys: std::collections::HashSet<String> =
        secret_fields(schema).into_iter().collect();
    let mut errors = Vec::new();
    let mut global_checked = std::collections::HashSet::new();

    for (key, raw) in global_values.iter().chain(global_service) {
        global_checked.insert(key.clone());
        if let Err(reason) =
            validate_stored_entry(key, raw, ConfigurationTarget::Global, schema, resources)
        {
            errors.push(make_field_error(
                "global",
                key,
                Some(raw),
                secret_keys.contains(key),
                reason,
            ));
        }
    }

    for (key, field) in schema {
        if global_checked.contains(key) {
            continue;
        }
        let default = field_default(field);
        if let Err(reason) = validate_config_value(key, &default, field) {
            let raw = serde_json::to_value(&default).ok();
            errors.push(make_field_error(
                "global",
                key,
                raw.as_ref(),
                secret_keys.contains(key),
                reason,
            ));
        }
    }

    for entry in overrides {
        let scope = scope_label(entry.target);
        for (key, raw) in entry.values.iter().chain(&entry.service) {
            if let Err(reason) = validate_stored_entry(key, raw, entry.target, schema, resources) {
                errors.push(make_field_error(
                    &scope,
                    key,
                    Some(raw),
                    secret_keys.contains(key),
                    reason,
                ));
            }
        }
    }

    errors.sort_by(|left, right| {
        left.scope
            .cmp(&right.scope)
            .then_with(|| left.field.cmp(&right.field))
    });
    errors
}

/// 在全局配置存在部分冲突字段时生成尽力而为的表单值视图：合法字段保留持久化值，坏字段回退默认值。
pub(super) fn best_effort_values(
    schema: &ConfigSchema,
    resources: &[nuono_app::configuration_resources::ConfigurationResourceDefinition],
    saved: &nuono_storage::plugins::PluginConfiguration,
) -> HashMap<String, ConfigValue> {
    let mut values = schema_to_defaults(schema);
    for (key, raw) in saved.values.iter().chain(&saved.service) {
        if let Ok(valid) = validate_stored_entry(
            key,
            raw,
            nuono_app::config_schema::ConfigurationTarget::Global,
            schema,
            resources,
        ) {
            values.insert(key.clone(), valid);
        }
    }
    values
}

/// 找出在指定待重置字段集合内、当前校验失败的覆盖项键，避免单字段重置误伤合法的用户/群覆盖。
pub(super) fn invalid_override_removals(
    schema: &ConfigSchema,
    resources: &[nuono_app::configuration_resources::ConfigurationResourceDefinition],
    overrides: &[nuono_storage::plugin_config_migration::PluginOverrideMigrationEntry],
    reset_fields: &std::collections::HashSet<String>,
) -> Vec<(i64, Vec<String>, Vec<String>)> {
    let mut removals = Vec::new();
    for entry in overrides {
        let mut remove_values = Vec::new();
        let mut remove_service = Vec::new();
        for (key, raw) in &entry.values {
            if reset_fields.contains(key)
                && validate_stored_entry(key, raw, entry.target, schema, resources).is_err()
            {
                remove_values.push(key.clone());
            }
        }
        for (key, raw) in &entry.service {
            if reset_fields.contains(key)
                && validate_stored_entry(key, raw, entry.target, schema, resources).is_err()
            {
                remove_service.push(key.clone());
            }
        }
        if !remove_values.is_empty() || !remove_service.is_empty() {
            removals.push((entry.id, remove_values, remove_service));
        }
    }
    removals
}

/// 收集同版本覆盖记录中残留的已删除旧字段（及已移除自动监听能力插件的 `auto_listen_enabled`），
/// 避免“删除字段 A + 字段 B 冲突”启动回滚后，修复 B 时被覆盖表里残留的 A 卡住。
pub(super) fn obsolete_override_removals(
    schema: &ConfigSchema,
    overrides: &[nuono_storage::plugin_config_migration::PluginOverrideMigrationEntry],
) -> Vec<(i64, Vec<String>, Vec<String>)> {
    let allow_auto_listen = schema.contains_key("auto_listen_enabled");
    let mut removals = Vec::new();
    for entry in overrides {
        let remove_values: Vec<String> = entry
            .values
            .keys()
            .filter(|key| !schema.contains_key(*key))
            .cloned()
            .collect();
        let remove_service =
            if !allow_auto_listen && entry.service.contains_key("auto_listen_enabled") {
                vec!["auto_listen_enabled".to_owned()]
            } else {
                Vec::new()
            };
        if !remove_values.is_empty() || !remove_service.is_empty() {
            removals.push((entry.id, remove_values, remove_service));
        }
    }
    removals
}

/// 按覆盖记录 ID 合并多组待清理字段列表，去重并保持稳定顺序。
pub(super) fn merge_override_removals(
    first: Vec<(i64, Vec<String>, Vec<String>)>,
    second: Vec<(i64, Vec<String>, Vec<String>)>,
) -> Vec<(i64, Vec<String>, Vec<String>)> {
    let mut merged: std::collections::BTreeMap<i64, (Vec<String>, Vec<String>)> =
        std::collections::BTreeMap::new();
    for (id, values, service) in first.into_iter().chain(second) {
        let entry = merged.entry(id).or_default();
        for key in values {
            if !entry.0.contains(&key) {
                entry.0.push(key);
            }
        }
        for key in service {
            if !entry.1.contains(&key) {
                entry.1.push(key);
            }
        }
    }
    merged
        .into_iter()
        .map(|(id, (values, service))| (id, values, service))
        .collect()
}

pub(super) fn format_field_errors_summary(
    errors: &[crate::config::PluginConfigFieldError],
) -> String {
    match errors {
        [] => "配置校验失败".to_owned(),
        [single] => {
            if single.scope == "global" {
                format!("配置校验失败：{}（{}）", single.field, single.reason)
            } else {
                format!(
                    "配置校验失败：{}.{}（{}）",
                    single.scope, single.field, single.reason
                )
            }
        }
        many => {
            let preview: Vec<String> = many
                .iter()
                .take(3)
                .map(|item| {
                    if item.scope == "global" {
                        format!("{}（{}）", item.field, item.reason)
                    } else {
                        format!("{}.{}（{}）", item.scope, item.field, item.reason)
                    }
                })
                .collect();
            let suffix = if many.len() > 3 { " 等" } else { "" };
            format!(
                "配置校验失败（共 {} 项冲突）：{}{}",
                many.len(),
                preview.join("；"),
                suffix
            )
        }
    }
}

pub(crate) fn set_entry_data(
    key: &str,
    entry: &mut StructuredConfigField,
    value: ConfigValue,
) -> Result<()> {
    match (entry, value) {
        (StructuredConfigField::String { data, .. }, ConfigValue::String(v)) => *data = v,
        (StructuredConfigField::Bool { data, .. }, ConfigValue::Bool(v)) => *data = v,
        (StructuredConfigField::Int { data, .. }, ConfigValue::Int(v)) => *data = v,
        (StructuredConfigField::Float { data, .. }, ConfigValue::Float(v)) => *data = v,
        (StructuredConfigField::Float { data, .. }, ConfigValue::Int(v)) => *data = v as f64,
        (StructuredConfigField::ListStr { data, .. }, ConfigValue::ListStr(v)) => *data = v,
        (StructuredConfigField::Select { data, .. }, ConfigValue::String(v)) => *data = v,
        _ => {
            return Err(NuonoError::ConfigValidation(format!(
                "插件配置字段 {key} 的持久化类型不兼容，请显式迁移后保存"
            )));
        }
    }
    Ok(())
}

fn area_to_string(area: PluginArea) -> String {
    match area {
        PluginArea::Group => "GROUP",
        PluginArea::Direct => "DIRECT",
        PluginArea::All | PluginArea::FollowPlugin | _ => "ALL",
    }
    .to_string()
}

/// 所有文件和 HTTP 保存入口共用的校验。错误只描述字段和约束，不包含配置值。
pub fn validate_config_value(
    key: &str,
    value: &ConfigValue,
    field: &ConfigField,
) -> std::result::Result<(), String> {
    let mut declared = match field {
        ConfigField::String { options, .. } => {
            PluginConfigField::text(key, field.title(), field.desc(), "").with_options(
                options
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|value| nuono_plugin::ConfigFieldOption {
                        label: value.clone(),
                        value,
                    })
                    .collect(),
            )
        }
        ConfigField::Select { options, .. } => PluginConfigField::select(
            key,
            field.title(),
            field.desc(),
            "",
            options
                .iter()
                .map(|value| nuono_plugin::ConfigFieldOption {
                    label: value.clone(),
                    value: value.clone(),
                })
                .collect(),
        ),
        ConfigField::Bool { .. } => {
            PluginConfigField::boolean(key, field.title(), field.desc(), false)
        }
        ConfigField::Int { min, max, .. } => {
            let mut field = PluginConfigField::number(key, field.title(), field.desc(), 0);
            field.min = *min;
            field.max = *max;
            field
        }
        ConfigField::Float { min, max, .. } => {
            let number = match value {
                ConfigValue::Float(v) => *v,
                ConfigValue::Int(v) => *v as f64,
                _ => return Err(format!("插件配置字段 {key} 类型不匹配")),
            };
            nuono_plugin::config_validation::validate_number(key, number, *min, *max)?;
            PluginConfigField::decimal(key, field.title(), field.desc(), 0.0)
        }
        ConfigField::ListStr { options, .. } => {
            PluginConfigField::string_list(key, field.title(), field.desc(), vec![]).with_options(
                options
                    .iter()
                    .map(|value| nuono_plugin::ConfigFieldOption {
                        label: value.clone(),
                        value: value.clone(),
                    })
                    .collect(),
            )
        }
    };
    declared.ui = field.ui().clone();
    let json = serde_json::to_value(value).map_err(|_| format!("插件配置字段 {key} 类型不匹配"))?;
    nuono_plugin::config_validation::validate_config_field_value(key, &json, &declared)
}
