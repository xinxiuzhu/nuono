//! 富消息交互策略：按「单机器人覆盖 → 平台默认 → 全局兜底」三层继承解析；普通文本仍保持普通文本。
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_PLATFORM_OVERRIDES: usize = 64;
const MAX_ROUTE_OVERRIDES: usize = 4096;

/// 将平台别名归一为标准平台键，避免 `qq` 与 `qq_official` 产生重复或漏匹配。
pub fn canonical_platform(platform: &str) -> &str {
    match platform {
        "qq" | "qq_official" => "qq_official",
        other => other,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownMode {
    #[default]
    Auto,
    Plain,
    Native,
    Template,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonMode {
    #[default]
    Auto,
    Text,
    Native,
    Template,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackMode {
    #[default]
    Text,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessagePolicy {
    pub markdown: MarkdownMode,
    pub buttons: ButtonMode,
    pub fallback: FallbackMode,
    pub button_columns: u8,
    pub markdown_template_id: String,
    pub markdown_template_key: String,
    pub button_template_id: String,
    pub onebot_extensions: bool,
    /// 插件与系统指令被动回复时是否引用原消息；`None` 表示遵循平台默认（OneBot 默认关闭，QQ 官方受协议限制始终关联，其余平台默认开启）。
    pub quote_reply: Option<bool>,
}

impl Default for MessagePolicy {
    fn default() -> Self {
        Self {
            markdown: MarkdownMode::Auto,
            buttons: ButtonMode::Auto,
            fallback: FallbackMode::Text,
            button_columns: 2,
            markdown_template_id: String::new(),
            markdown_template_key: "content".into(),
            button_template_id: String::new(),
            onebot_extensions: false,
            quote_reply: None,
        }
    }
}

impl MessagePolicy {
    /// 计算指定平台下被动回复是否附带引用原消息。
    pub fn effective_quote_reply(&self, platform: &str) -> bool {
        let canonical = canonical_platform(platform);
        if canonical == "qq_official" {
            return true;
        }
        self.quote_reply.unwrap_or(canonical != "onebot")
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=5).contains(&self.button_columns) {
            return invalid("每行按钮数必须是 1–5 的整数");
        }
        validate_identifier(&self.markdown_template_id, "Markdown 模板 ID", 128, true)?;
        validate_identifier(
            &self.markdown_template_key,
            "Markdown 正文参数名",
            64,
            false,
        )?;
        validate_identifier(&self.button_template_id, "按钮模板 ID", 128, true)?;
        if self.markdown == MarkdownMode::Template && self.markdown_template_id.is_empty() {
            return invalid("使用 Markdown 模板时必须填写模板 ID");
        }
        if self.buttons == ButtonMode::Template && self.button_template_id.is_empty() {
            return invalid("使用按钮模板时必须填写模板 ID");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlatformMessagePolicy {
    pub platform: String,
    #[serde(flatten)]
    pub policy: MessagePolicy,
}

impl<'de> Deserialize<'de> for PlatformMessagePolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PlatformVisitor;
        impl<'de> serde::de::Visitor<'de> for PlatformVisitor {
            type Value = PlatformMessagePolicy;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a platform identifier with message policy fields")
            }

            fn visit_map<M>(self, mut map: M) -> std::result::Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    fields.insert(key, map.next_value::<serde_json::Value>()?);
                }
                let platform = fields
                    .remove("platform")
                    .ok_or_else(|| serde::de::Error::missing_field("platform"))
                    .and_then(|value| {
                        String::deserialize(value).map_err(serde::de::Error::custom)
                    })?;
                // 手动剥离平台键后把剩余字段交给 `MessagePolicy` 反序列化，保证未知字段校验与默认值一致。
                let policy = MessagePolicy::deserialize(serde_json::Value::Object(fields))
                    .map_err(serde::de::Error::custom)?;
                Ok(PlatformMessagePolicy { platform, policy })
            }
        }
        deserializer.deserialize_map(PlatformVisitor)
    }
}

impl PlatformMessagePolicy {
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.platform, "平台标识", 256, false)?;
        self.policy.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageRoutePolicy {
    pub platform: String,
    pub instance_id: String,
    pub bot_self_id: String,
    #[serde(flatten)]
    pub policy: MessagePolicy,
}

impl<'de> Deserialize<'de> for MessageRoutePolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RouteVisitor;
        impl<'de> serde::de::Visitor<'de> for RouteVisitor {
            type Value = MessageRoutePolicy;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an exact bot route with message policy fields")
            }

            fn visit_map<M>(self, mut map: M) -> std::result::Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    fields.insert(key, map.next_value::<serde_json::Value>()?);
                }
                fn route_field<E: serde::de::Error>(
                    fields: &mut serde_json::Map<String, serde_json::Value>,
                    name: &'static str,
                ) -> std::result::Result<String, E> {
                    let value = fields.remove(name).ok_or_else(|| E::missing_field(name))?;
                    String::deserialize(value).map_err(E::custom)
                }

                let platform = route_field::<M::Error>(&mut fields, "platform")?;
                let instance_id = route_field::<M::Error>(&mut fields, "instance_id")?;
                let bot_self_id = route_field::<M::Error>(&mut fields, "bot_self_id")?;
                // `#[serde(flatten)]` 不会自动继承内嵌结构的 `deny_unknown_fields`；
                // 此处手动剥离路由字段后将剩余字段交给 `MessagePolicy` 反序列化，以确保严格校验未知字段、类型与默认值。
                let policy = MessagePolicy::deserialize(serde_json::Value::Object(fields))
                    .map_err(serde::de::Error::custom)?;
                Ok(MessageRoutePolicy {
                    platform,
                    instance_id,
                    bot_self_id,
                    policy,
                })
            }
        }
        deserializer.deserialize_map(RouteVisitor)
    }
}

impl MessageRoutePolicy {
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.platform, "平台标识", 256, false)?;
        validate_identifier(&self.instance_id, "实例标识", 256, false)?;
        validate_identifier(&self.bot_self_id, "机器人原生 ID", 256, false)?;
        self.policy.validate()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessageInteractionSettings {
    pub default: MessagePolicy,
    pub platforms: Vec<PlatformMessagePolicy>,
    pub routes: Vec<MessageRoutePolicy>,
}

impl MessageInteractionSettings {
    pub fn resolve(&self, platform: &str, instance_id: &str, bot_self_id: &str) -> MessagePolicy {
        if let Some(route) = self.routes.iter().find(|route| {
            route.platform == platform
                && route.instance_id == instance_id
                && route.bot_self_id == bot_self_id
        }) {
            return route.policy.clone();
        }
        let target = canonical_platform(platform);
        if let Some(entry) = self
            .platforms
            .iter()
            .find(|entry| canonical_platform(&entry.platform) == target)
        {
            return entry.policy.clone();
        }
        self.default.clone()
    }

    pub fn validate(&self) -> Result<()> {
        self.default.validate()?;
        if self.platforms.len() > MAX_PLATFORM_OVERRIDES {
            return invalid("平台默认策略设置不能超过 64 项");
        }
        let mut seen_platforms = BTreeSet::new();
        for entry in &self.platforms {
            entry.validate()?;
            if !seen_platforms.insert(canonical_platform(&entry.platform)) {
                return invalid("平台默认策略设置包含重复的平台标识");
            }
        }
        if self.routes.len() > MAX_ROUTE_OVERRIDES {
            return invalid("机器人消息覆盖设置不能超过 4096 项");
        }
        let mut seen = BTreeSet::new();
        for route in &self.routes {
            route.validate()?;
            if !seen.insert((&route.platform, &route.instance_id, &route.bot_self_id)) {
                return invalid("机器人消息覆盖设置包含重复的精确路由");
            }
        }
        Ok(())
    }
}

fn validate_identifier(value: &str, label: &str, maximum: usize, allow_empty: bool) -> Result<()> {
    if (!allow_empty && value.is_empty())
        || value.len() > maximum
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return invalid(&format!(
            "{label}长度、空白或控制字符无效（最多 {maximum} 字节）"
        ));
    }
    Ok(())
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(NuonoError::ConfigValidation(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route(platform: &str, instance_id: &str, bot_self_id: &str) -> MessageRoutePolicy {
        MessageRoutePolicy {
            platform: platform.into(),
            instance_id: instance_id.into(),
            bot_self_id: bot_self_id.into(),
            policy: MessagePolicy {
                markdown: MarkdownMode::Plain,
                ..MessagePolicy::default()
            },
        }
    }

    #[test]
    fn defaults_preserve_auto_and_legacy_configuration() {
        let settings: MessageInteractionSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(settings, MessageInteractionSettings::default());
        assert_eq!(settings.default.markdown, MarkdownMode::Auto);
        assert_eq!(settings.default.buttons, ButtonMode::Auto);
        assert!(!settings.default.onebot_extensions);
        settings.validate().unwrap();
    }

    #[test]
    fn resolution_preserves_all_three_exact_native_strings() {
        let settings = MessageInteractionSettings {
            routes: vec![route("onebot", "instance/甲", "00042")],
            ..MessageInteractionSettings::default()
        };
        assert_eq!(
            settings.resolve("onebot", "instance/甲", "00042").markdown,
            MarkdownMode::Plain
        );
        for (platform, instance, bot) in [
            ("onebot", "instance/甲", "42"),
            ("onebot_v12", "instance/甲", "00042"),
            ("onebot", "instance/乙", "00042"),
        ] {
            assert_eq!(settings.resolve(platform, instance, bot), settings.default);
        }
        let mut copy = settings.resolve("onebot", "instance/甲", "00042");
        copy.markdown_template_id = "owned copy".into();
        assert!(settings.routes[0].policy.markdown_template_id.is_empty());
    }

    #[test]
    fn duplicate_routes_invalid_values_and_excess_overrides_reject() {
        let mut settings = MessageInteractionSettings {
            routes: vec![route("onebot", "a", "1"), route("onebot", "a", "1")],
            ..MessageInteractionSettings::default()
        };
        assert!(settings.validate().is_err());
        settings.routes = (0..4097)
            .map(|index| route("onebot", "a", &index.to_string()))
            .collect();
        assert!(settings.validate().is_err());
        settings.routes = vec![route("onebot", "a", "\n")];
        assert!(settings.validate().is_err());
        settings.routes.clear();
        for columns in [0, 6] {
            settings.default.button_columns = columns;
            assert!(settings.validate().is_err());
        }
        for (key, value) in [
            ("markdown", json!("html")),
            ("buttons", json!("off")),
            ("fallback", json!("silent")),
            ("extra", json!(true)),
        ] {
            let mut policy = serde_json::to_value(MessagePolicy::default()).unwrap();
            policy[key] = value;
            assert!(serde_json::from_value::<MessagePolicy>(policy).is_err());
        }
    }

    #[test]
    fn template_modes_require_explicit_ids_and_keep_parameter_name() {
        let mut policy = MessagePolicy {
            markdown: MarkdownMode::Template,
            ..MessagePolicy::default()
        };
        assert!(policy.validate().is_err());
        policy.markdown_template_id = "approved-markdown".into();
        policy.markdown_template_key = "正文".into();
        policy.validate().unwrap();
        policy.buttons = ButtonMode::Template;
        assert!(policy.validate().is_err());
        policy.button_template_id = "approved-buttons".into();
        policy.validate().unwrap();
        policy.markdown_template_key = "".into();
        assert!(policy.validate().is_err());
    }

    #[test]
    fn route_policy_round_trips_flattened_policy_fields() {
        let original = route("qq_official", "config:qq_official", "app-id");
        let value = serde_json::to_value(&original).unwrap();
        assert_eq!(value["markdown"], "plain");
        assert!(value.get("policy").is_none());
        assert_eq!(
            serde_json::from_value::<MessageRoutePolicy>(value.clone()).unwrap(),
            original
        );
        let mut unknown = value;
        unknown["extra"] = json!(true);
        assert!(serde_json::from_value::<MessageRoutePolicy>(unknown).is_err());
    }

    #[test]
    fn route_policy_defaults_stay_shared_and_invalid_flat_fields_reject() {
        let base = json!({
            "platform": "onebot", "instance_id": "实例/甲", "bot_self_id": "00042"
        });
        let parsed: MessageRoutePolicy = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(parsed.policy, MessagePolicy::default());
        assert_eq!(parsed.bot_self_id, "00042");
        for key in ["platform", "instance_id", "bot_self_id"] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<MessageRoutePolicy>(missing).is_err());
        }
        for (key, value) in [
            ("platform", json!(42)),
            ("bot_self_id", json!(null)),
            ("button_columns", json!(2.0)),
            ("button_columns", json!("2")),
            ("onebot_extensions", json!(null)),
            ("markdown", json!("html")),
            ("buttons", json!("off")),
            ("policy", json!({"markdown": "plain"})),
            ("extra", json!({"nested": true})),
        ] {
            let mut invalid = base.clone();
            invalid[key] = value;
            assert!(
                serde_json::from_value::<MessageRoutePolicy>(invalid.clone()).is_err(),
                "{key}"
            );
            assert!(
                serde_json::from_value::<MessageInteractionSettings>(json!({"routes": [invalid]}))
                    .is_err(),
                "nested route: {key}"
            );
        }
    }

    #[test]
    fn route_policy_rejects_duplicate_identity_and_policy_keys() {
        for input in [
            r#"{"platform":"qq","platform":"discord","instance_id":"a","bot_self_id":"1"}"#,
            r#"{"platform":"qq","instance_id":"a","bot_self_id":"1","markdown":"plain","markdown":"native"}"#,
            r#"{"platform":"qq","instance_id":"a","bot_self_id":"1","button_columns":2,"button_columns":3}"#,
        ] {
            let error = serde_json::from_str::<MessageRoutePolicy>(input).unwrap_err();
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }

    #[test]
    fn platform_policy_sits_between_global_default_and_exact_route_override() {
        let settings = MessageInteractionSettings {
            default: MessagePolicy {
                button_columns: 2,
                ..MessagePolicy::default()
            },
            platforms: vec![PlatformMessagePolicy {
                platform: "qq_official".into(),
                policy: MessagePolicy {
                    buttons: ButtonMode::Native,
                    button_columns: 3,
                    ..MessagePolicy::default()
                },
            }],
            routes: vec![MessageRoutePolicy {
                platform: "qq_official".into(),
                instance_id: "vip-bot".into(),
                bot_self_id: "10086".into(),
                policy: MessagePolicy {
                    buttons: ButtonMode::Template,
                    button_template_id: "tpl-001".into(),
                    button_columns: 4,
                    ..MessagePolicy::default()
                },
            }],
        };
        settings.validate().unwrap();

        // 命中单机覆盖时优先使用单机配置。
        let vip = settings.resolve("qq_official", "vip-bot", "10086");
        assert_eq!(vip.buttons, ButtonMode::Template);
        assert_eq!(vip.button_columns, 4);

        // 其他官 Q 实例自动继承平台默认，别名 qq 同样生效。
        let normal = settings.resolve("qq_official", "other-bot", "99999");
        assert_eq!(normal.buttons, ButtonMode::Native);
        assert_eq!(normal.button_columns, 3);
        assert_eq!(
            settings.resolve("qq", "legacy-bot", "88888").buttons,
            ButtonMode::Native
        );

        // 未设平台默认的平台回落到全局默认，且 OneBot 默认关闭引用回复、QQ 官方始终关联原消息。
        let onebot = settings.resolve("onebot", "42", "42");
        assert_eq!(onebot.buttons, ButtonMode::Auto);
        assert_eq!(onebot.button_columns, 2);
        assert!(!onebot.effective_quote_reply("onebot"));
        assert!(onebot.effective_quote_reply("qq_official"));
        assert!(onebot.effective_quote_reply("telegram"));
        let mut explicit_quote = onebot;
        explicit_quote.quote_reply = Some(true);
        assert!(explicit_quote.effective_quote_reply("onebot"));

        // 重复平台或别名冲突（qq 与 qq_official）必须拒绝。
        let dup = MessageInteractionSettings {
            platforms: vec![
                PlatformMessagePolicy {
                    platform: "qq".into(),
                    policy: MessagePolicy::default(),
                },
                PlatformMessagePolicy {
                    platform: "qq_official".into(),
                    policy: MessagePolicy::default(),
                },
            ],
            ..MessageInteractionSettings::default()
        };
        assert!(dup.validate().is_err());
    }
}
