//! 插件前缀是消息命名空间；规则匹配和普通事件回调共享这个入口。

use std::collections::HashMap;
use std::sync::Arc;

use super::{PluginHost, ServicePolicy};

#[derive(Debug, Clone)]
struct PrefixRouteEntry {
    prefix: String,
    plugin_name: String,
}

/// 按前缀字节长度降序预构建的不可变插件前缀表，避免每次路由克隆全部插件配置。
#[derive(Debug, Default)]
pub(super) struct PrefixRouteTable {
    entries: Vec<PrefixRouteEntry>,
}

impl PrefixRouteTable {
    pub(super) fn from_registry(registry: &HashMap<String, Arc<ServicePolicy>>) -> Self {
        let mut entries = Vec::new();
        for plugin in registry.values() {
            for prefix in plugin.effective_prefixes() {
                if prefix.is_empty() {
                    continue;
                }
                entries.push(PrefixRouteEntry {
                    prefix,
                    plugin_name: plugin.name.clone(),
                });
            }
        }
        // 按前缀字节长度降序、插件名升序排列，查表命中首个最长前缀后遇到更短项即可提前终止。
        entries.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then_with(|| a.plugin_name.cmp(&b.plugin_name))
        });
        Self { entries }
    }

    pub(super) fn resolve(&self, text: &str) -> PluginMessageRoute {
        // 与 AgentRuntime::clean_trigger_content 的现有入口一致；不扩展大小写或分隔符。
        if text.starts_with("/ai ") {
            return PluginMessageRoute::FrameworkAgent;
        }
        let text = text.trim();
        let mut longest = 0usize;
        let mut owners: Vec<&str> = Vec::new();
        for entry in &self.entries {
            if longest > 0 && entry.prefix.len() < longest {
                break;
            }
            if !text
                .get(..entry.prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&entry.prefix))
            {
                continue;
            }
            longest = entry.prefix.len();
            if !owners.contains(&entry.plugin_name.as_str()) {
                owners.push(entry.plugin_name.as_str());
            }
        }
        match owners.len() {
            0 => PluginMessageRoute::Unprefixed,
            1 => PluginMessageRoute::Plugin {
                name: owners[0].to_owned(),
                prefix: text[..longest].to_owned(),
            },
            _ => {
                owners.sort_unstable();
                PluginMessageRoute::Conflict {
                    prefix: text[..longest].to_owned(),
                    plugins: owners.into_iter().map(str::to_owned).collect(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginMessageRoute {
    Unprefixed,
    /// 框架已有的 `/ai ` 显式入口，优先于插件命名空间。
    FrameworkAgent,
    Plugin {
        name: String,
        prefix: String,
    },
    Conflict {
        prefix: String,
        plugins: Vec<String>,
    },
}

impl PluginMessageRoute {
    pub fn allows_plugin(&self, name: &str) -> bool {
        match self {
            Self::Unprefixed => true,
            Self::Plugin { name: owner, .. } => owner == name,
            Self::FrameworkAgent | Self::Conflict { .. } => false,
        }
    }

    pub fn is_explicit(&self) -> bool {
        !matches!(self, Self::Unprefixed)
    }

    pub fn prefix(&self) -> &str {
        match self {
            Self::Plugin { prefix, .. } => prefix,
            Self::Unprefixed | Self::FrameworkAgent | Self::Conflict { .. } => "",
        }
    }

    pub(crate) fn conflict_message(&self) -> Option<String> {
        match self {
            Self::Conflict { prefix, plugins } => Some(format!(
                "插件前缀“{prefix}”冲突（{}），请管理员为这些插件设置不同前缀后重试。",
                plugins.join("、")
            )),
            _ => None,
        }
    }
}

impl PluginHost {
    /// 重建前缀路由与策略配置只读快照表（在 `plugin_registry` 变更后同步刷新）。
    pub(super) fn refresh_prefix_route_table(
        &self,
        registry: &HashMap<String, Arc<ServicePolicy>>,
    ) {
        let next = Arc::new(PrefixRouteTable::from_registry(registry));
        *self
            .prefix_route_table
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = next;
        *self
            .sync_plugin_configs
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = Arc::new(registry.clone());
    }

    /// 按最长非空前缀认领消息。停用插件仍保留前缀，避免命令落入其他插件。
    /// 同一最长前缀属于多个插件时拒绝分发，不以加载顺序决定命令的归属。
    pub async fn message_route(&self, text: &str) -> PluginMessageRoute {
        if !nuono_plugin::config::has_runtime_service_overrides() {
            let table = self
                .prefix_route_table
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            return table.resolve(text);
        }
        let registry = self.list_plugin_configs().await;
        resolve_message_route(text, registry.iter().map(AsRef::as_ref))
    }
}

fn resolve_message_route<'a>(
    text: &str,
    plugins: impl IntoIterator<Item = &'a ServicePolicy>,
) -> PluginMessageRoute {
    // 与 AgentRuntime::clean_trigger_content 的现有入口一致；不扩展大小写或分隔符。
    if text.starts_with("/ai ") {
        return PluginMessageRoute::FrameworkAgent;
    }
    let text = text.trim();
    let mut longest = 0;
    let mut owners = Vec::new();
    for plugin in plugins {
        for prefix in plugin.effective_prefixes() {
            if prefix.is_empty()
                || prefix.len() < longest
                || !text
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
            {
                continue;
            }
            if prefix.len() > longest {
                longest = prefix.len();
                owners.clear();
            }
            owners.push(plugin.name.clone());
        }
    }
    owners.sort_unstable();
    owners.dedup();
    let prefix = text[..longest].to_owned();
    match owners.len() {
        0 => PluginMessageRoute::Unprefixed,
        1 => PluginMessageRoute::Plugin {
            name: owners.pop().unwrap(),
            prefix,
        },
        _ => PluginMessageRoute::Conflict {
            prefix,
            plugins: owners,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framework_agent_command_precedes_plugin_prefixes_without_expanding_its_syntax() {
        let slash = ServicePolicy::new("Slash").prefix(["/"]);
        let ai = ServicePolicy::new("AiPrefix").prefix(["/ai"]);
        let route = resolve_message_route("/ai 问题", [&slash, &ai]);
        assert_eq!(route, PluginMessageRoute::FrameworkAgent);
        assert!(route.is_explicit());
        assert!(!route.allows_plugin("Slash"));
        assert!(!route.allows_plugin("AiPrefix"));
        assert!(!route.allows_plugin("Unprefixed"));
        assert_eq!(route.prefix(), "");
        for text in ["/AI 问题", "/ai\t问题", "/ai", " /ai 问题"] {
            assert!(!matches!(
                resolve_message_route(text, [&slash, &ai]),
                PluginMessageRoute::FrameworkAgent
            ));
        }
    }

    #[test]
    fn longest_explicit_prefix_routes_case_insensitively_and_excludes_empty_plugins() {
        let url = ServicePolicy::new("Links").prefix(["url"]);
        let music = ServicePolicy::new("Music").prefix(["urlmusic"]);
        let ambient = ServicePolicy::new("Ambient");
        let configs = [&url, &music, &ambient];
        assert_eq!(
            resolve_message_route("  URLmusic 登录 ", configs),
            PluginMessageRoute::Plugin {
                name: "Music".into(),
                prefix: "URLmusic".into()
            }
        );
        let route = resolve_message_route("url未声明的命令", configs);
        assert!(route.allows_plugin("Links"));
        assert!(!route.allows_plugin("Ambient"));
        assert!(!route.allows_plugin("Music"));
        assert!(route.is_explicit());
        assert_eq!(
            resolve_message_route("普通消息", configs),
            PluginMessageRoute::Unprefixed
        );
    }

    #[test]
    fn duplicate_prefixes_in_one_plugin_are_not_cross_plugin_conflicts() {
        let first = ServicePolicy::new("A").prefix(["ww", "WW"]);
        let second = ServicePolicy::new("B").prefix(["WW"]);
        assert_eq!(
            resolve_message_route("ww帮助", [&first]),
            PluginMessageRoute::Plugin {
                name: "A".into(),
                prefix: "ww".into()
            }
        );
        let conflict = resolve_message_route("ww帮助", [&second, &first]);
        assert_eq!(
            conflict,
            PluginMessageRoute::Conflict {
                prefix: "ww".into(),
                plugins: vec!["A".into(), "B".into()]
            }
        );
        assert!(!conflict.allows_plugin("A"));
        assert!(conflict.conflict_message().unwrap().contains("A、B"));
    }

    #[test]
    fn disabled_namespaces_are_reserved_and_unicode_boundaries_are_safe() {
        let mut plugin = ServicePolicy::new("Disabled").prefix(["dm", "示例"]);
        plugin.enabled = false;
        let other = ServicePolicy::new("Other").prefix(["d", "x"]);
        assert!(matches!(
            resolve_message_route("dm帮助", [&plugin, &other]),
            PluginMessageRoute::Plugin { name, .. } if name == "Disabled"
        ));
        assert!(matches!(
            resolve_message_route("示例帮助", [&plugin, &other]),
            PluginMessageRoute::Plugin { name, .. } if name == "Disabled"
        ));
        assert_eq!(
            resolve_message_route("你好", [&plugin, &other]),
            PluginMessageRoute::Unprefixed
        );
    }

    #[test]
    fn prebuilt_prefix_route_table_matches_linear_resolution() {
        let mut disabled = ServicePolicy::new("Disabled").prefix(["dm", "示例"]);
        disabled.enabled = false;
        let links = ServicePolicy::new("Links").prefix(["url"]);
        let music = ServicePolicy::new("Music").prefix(["urlmusic"]);
        let dup_a = ServicePolicy::new("A").prefix(["ww", "WW"]);
        let dup_b = ServicePolicy::new("B").prefix(["WW"]);

        let configs = [disabled, links, music, dup_a, dup_b];
        let registry: HashMap<String, Arc<ServicePolicy>> = configs
            .iter()
            .cloned()
            .map(|cfg| (cfg.name.clone(), Arc::new(cfg)))
            .collect();
        let table = PrefixRouteTable::from_registry(&registry);

        for text in [
            "/ai 回答",
            "  URLmusic 播放 ",
            "url未声明",
            "dm帮助",
            "示例帮助",
            "ww帮助",
            "普通消息",
        ] {
            assert_eq!(
                table.resolve(text),
                resolve_message_route(text, configs.iter()),
                "路由文本不一致: {text}"
            );
        }
    }
}
