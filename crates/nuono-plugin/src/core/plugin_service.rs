//! 插件级服务路由策略（命令前缀、最低聊天权限门槛与声明期默认会话区域）。

use crate::core::{ActorPermission, PermissionLevel};
use nuono_app::plugin_scope::PluginScopeMode;
use serde::{Deserialize, Serialize};

/// 插件在源码声明中给出的初始默认会话区域提示。
///
/// 仅在插件首次写入数据库时映射为初始 `(group_scope, direct_scope)`；
/// 实际运行时生效范围完全由站点级准入策略与目标名单决定。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PluginArea {
    /// 仅群聊
    Group,
    /// 仅私聊
    Direct,
    /// 所有类型
    #[default]
    All,
    /// 跟随插件级别设置
    FollowPlugin,
}

impl PluginArea {
    /// 解析宽松的文本配置值；未识别值视为跟随插件级别设置。
    pub fn parse_lossy(s: &str) -> Self {
        match s.to_uppercase().as_str() {
            "GROUP" => Self::Group,
            "DIRECT" | "PRIVATE" => Self::Direct,
            "ALL" => Self::All,
            _ => Self::FollowPlugin,
        }
    }

    /// 映射为首次安装时写入数据库的 `(群聊范围, 私聊范围)` 默认策略。
    #[must_use]
    pub const fn default_scopes(self) -> (PluginScopeMode, PluginScopeMode) {
        match self {
            Self::Group => (PluginScopeMode::All, PluginScopeMode::None),
            Self::Direct => (PluginScopeMode::None, PluginScopeMode::All),
            Self::All | Self::FollowPlugin => (PluginScopeMode::All, PluginScopeMode::All),
        }
    }
}

impl std::str::FromStr for PluginArea {
    type Err = !;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse_lossy(s))
    }
}

/// 单个插件的服务路由策略。
///
/// 统一声明插件级别的命令前缀、最低聊天权限门槛、自动监听开关与初始区域提示。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServicePolicy {
    pub name: String,
    /// 调用本插件所需的最低聊天权限等级（默认 `Everyone`）。
    #[serde(default)]
    pub min_permission: PermissionLevel,
    /// 是否启用。
    pub enabled: bool,
    /// 初始会话区域提示（仅用于首次注册映射默认范围）。
    pub area: PluginArea,
    /// 命令入口前缀；命令、规则和 `on_event` 共用，自动监听独立声明。
    pub prefix: Vec<String>,
    /// 自动消息监听默认开关；`None` 表示没有声明监听能力，由宿主校准。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_listen_enabled: Option<bool>,
}

impl Default for ServicePolicy {
    fn default() -> Self {
        Self {
            name: String::new(),
            min_permission: PermissionLevel::Everyone,
            enabled: true,
            area: PluginArea::FollowPlugin,
            prefix: Vec::new(),
            auto_listen_enabled: None,
        }
    }
}

impl ServicePolicy {
    /// 构造指定插件的默认服务策略。
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// 设置调用本插件所需的最低聊天权限等级。
    pub fn min_permission(mut self, level: PermissionLevel) -> Self {
        self.min_permission = level;
        self
    }

    /// 设置命令入口前缀列表。
    pub fn prefix(mut self, prefix: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.prefix = prefix.into_iter().map(Into::into).collect();
        self
    }

    /// 设置已声明自动监听入口的默认开关；不授予额外权限或绕过插件总开关。
    pub fn auto_listen_enabled(mut self, enabled: bool) -> Self {
        self.auto_listen_enabled = Some(enabled);
        self
    }

    /// 设置初始会话区域提示。
    pub fn area(mut self, area: PluginArea) -> Self {
        self.area = area;
        self
    }

    /// 返回首次注册时映射出的 `(群聊范围, 私聊范围)` 默认策略。
    #[must_use]
    pub const fn default_scopes(&self) -> (PluginScopeMode, PluginScopeMode) {
        self.area.default_scopes()
    }

    /// 获取所有生效的非空命令前缀。
    pub fn effective_prefixes(&self) -> Vec<String> {
        let mut prefixes = self.prefix.clone();
        prefixes.dedup();
        prefixes
    }

    /// 匹配插件消息入口，返回去掉前缀后的正文。
    ///
    /// 非空前缀存在时必须命中；无非空前缀的插件可以接收普通消息。
    /// 前缀按最长优先、ASCII 大小写不敏感匹配，正文大小写原样保留。
    pub fn message_text<'a>(&self, text: &'a str) -> Option<&'a str> {
        let text = text.trim();
        let prefixes = self.effective_prefixes();
        let mut has_prefix = false;
        let mut matched_len = None;
        for prefix in prefixes.iter().filter(|prefix| !prefix.is_empty()) {
            has_prefix = true;
            if text
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            {
                matched_len = Some(matched_len.unwrap_or(0).max(prefix.len()));
            }
        }
        match matched_len {
            Some(len) => Some(text[len..].trim()),
            None if !has_prefix => Some(text),
            None => None,
        }
    }

    /// 检查参与者是否满足此插件的最低权限门槛（封禁态一律拒绝）。
    pub fn check_permission(&self, actor: ActorPermission) -> bool {
        actor.has_permission(self.min_permission)
    }
}

#[cfg(test)]
mod tests {
    use super::{PluginArea, ServicePolicy};
    use nuono_app::plugin_scope::PluginScopeMode;

    #[test]
    fn longest_non_empty_prefix_wins_case_insensitively() {
        let mut policy = ServicePolicy::new("links").prefix(["u", "url", ""]);
        assert_eq!(policy.message_text("URL https://a"), Some("https://a"));
        assert_eq!(policy.message_text("u https://a"), Some("https://a"));
        assert_eq!(policy.message_text("plain"), None);

        policy.prefix = vec!["".into()];
        assert_eq!(policy.message_text("plain"), Some("plain"));
    }

    #[test]
    fn effective_prefixes_reads_configured_prefixes() {
        let mut policy = ServicePolicy::new("p").prefix(["ww"]);
        assert_eq!(policy.effective_prefixes(), vec!["ww"]);
        policy.prefix.clear();
        assert!(policy.effective_prefixes().is_empty());
    }

    #[test]
    fn area_maps_to_initial_scopes() {
        assert_eq!(
            PluginArea::Group.default_scopes(),
            (PluginScopeMode::All, PluginScopeMode::None)
        );
        assert_eq!(
            PluginArea::Direct.default_scopes(),
            (PluginScopeMode::None, PluginScopeMode::All)
        );
        assert_eq!(
            PluginArea::All.default_scopes(),
            (PluginScopeMode::All, PluginScopeMode::All)
        );
    }

    #[test]
    fn standard_parsing_maps_area_labels_and_fallbacks() {
        for (value, expected) in [
            ("GROUP", PluginArea::Group),
            ("group", PluginArea::Group),
            ("GrOuP", PluginArea::Group),
            ("DIRECT", PluginArea::Direct),
            ("direct", PluginArea::Direct),
            ("PRIVATE", PluginArea::Direct),
            ("private", PluginArea::Direct),
            ("All", PluginArea::All),
            ("FOLLOW_PLUGIN", PluginArea::FollowPlugin),
            ("unknown", PluginArea::FollowPlugin),
            ("", PluginArea::FollowPlugin),
            (" group ", PluginArea::FollowPlugin),
            ("跟随插件", PluginArea::FollowPlugin),
        ] {
            assert_eq!(PluginArea::parse_lossy(value), expected);
            assert_eq!(value.parse::<PluginArea>().unwrap(), expected);
        }
    }
}
