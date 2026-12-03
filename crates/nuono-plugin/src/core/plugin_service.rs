//! 插件级服务路由策略（作用区域、权限门槛、前缀与黑白名单）。

use crate::core::{ActorPermission, PermissionLevel};
use serde::{Deserialize, Serialize};

/// 插件允许响应的会话区域。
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
}

impl std::str::FromStr for PluginArea {
    type Err = !;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse_lossy(s))
    }
}

/// 单个插件的服务路由策略。
///
/// 统一声明插件级别的命令前缀、额外前缀、最低聊天权限门槛、作用区域与黑白名单。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServicePolicy {
    pub name: String,
    /// 调用本插件所需的最低聊天权限等级（默认 `Everyone`）。
    #[serde(default)]
    pub min_permission: PermissionLevel,
    /// 是否启用。
    pub enabled: bool,
    /// 作用区域。
    pub area: PluginArea,
    /// 黑名单（用户 ID 或群组 ID）。
    pub black_list: Vec<String>,
    /// 白名单（非空时只允许白名单中的用户/群组）。
    pub white_list: Vec<String>,
    /// 命令入口前缀；命令、规则和 `on_event` 共用，自动监听独立声明。
    pub prefix: Vec<String>,
    /// 自动消息监听默认开关；`None` 表示没有声明监听能力，由宿主校准。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_listen_enabled: Option<bool>,
    /// 与命令前缀并列的额外命令入口前缀。
    pub force_prefix: Vec<String>,
    /// 是否禁用额外前缀。
    pub disable_force_prefix: bool,
    /// 插件别名。
    pub alias: Vec<String>,
}

impl Default for ServicePolicy {
    fn default() -> Self {
        Self {
            name: String::new(),
            min_permission: PermissionLevel::Everyone,
            enabled: true,
            area: PluginArea::FollowPlugin,
            black_list: Vec::new(),
            white_list: Vec::new(),
            prefix: Vec::new(),
            auto_listen_enabled: None,
            force_prefix: Vec::new(),
            disable_force_prefix: false,
            alias: Vec::new(),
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

    /// 设置与主前缀并列的额外前缀列表。
    pub fn force_prefix(mut self, prefixes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.force_prefix = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// 设置是否禁用额外前缀。
    pub fn disable_force_prefix(mut self, disabled: bool) -> Self {
        self.disable_force_prefix = disabled;
        self
    }

    /// 设置允许响应的会话区域。
    pub fn area(mut self, area: PluginArea) -> Self {
        self.area = area;
        self
    }

    /// 设置黑名单列表。
    pub fn black_list(mut self, list: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.black_list = list.into_iter().map(Into::into).collect();
        self
    }

    /// 设置白名单列表。
    pub fn white_list(mut self, list: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.white_list = list.into_iter().map(Into::into).collect();
        self
    }

    /// 设置插件别名列表。
    pub fn alias(mut self, alias: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.alias = alias.into_iter().map(Into::into).collect();
        self
    }

    /// 获取所有生效的非空命令前缀（合并 `prefix` 与未禁用的 `force_prefix`）。
    pub fn effective_prefixes(&self) -> Vec<String> {
        let mut prefixes = self.prefix.clone();
        if !self.disable_force_prefix {
            prefixes.extend(self.force_prefix.clone());
        }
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

    /// 检查用户/群组是否在黑白名单中。
    pub fn check_access(&self, user_id: &str, group_id: Option<&str>) -> bool {
        let contains_user_or_group = |list: &[String]| {
            list.iter()
                .any(|id| (!user_id.is_empty() && id == user_id) || group_id == Some(id.as_str()))
        };
        if contains_user_or_group(&self.black_list) {
            return false;
        }
        self.white_list.is_empty() || contains_user_or_group(&self.white_list)
    }

    /// 检查会话区域是否匹配。
    pub fn check_area(&self, msg_type: &str) -> bool {
        match self.area {
            PluginArea::Group => msg_type == "group",
            PluginArea::Direct => msg_type == "private",
            PluginArea::All => true,
            PluginArea::FollowPlugin => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PluginArea, ServicePolicy};

    #[test]
    fn access_lists_match_opaque_user_and_group_ids_with_blacklist_precedence() {
        for (black, white, user, group, allowed) in [
            (vec![], vec![], "user", None, true),
            (vec!["user"], vec![], "user", None, false),
            (vec!["group"], vec![], "user", Some("group"), false),
            (vec![], vec!["user"], "user", None, true),
            (vec![], vec!["group"], "user", Some("group"), true),
            (vec![], vec!["group"], "user", None, false),
            (vec![], vec!["other"], "user", Some("group"), false),
            (vec!["user"], vec!["group"], "user", Some("group"), false),
            (vec!["group"], vec!["user"], "user", Some("group"), false),
            (vec!["user"], vec!["user"], "user", None, false),
            (vec!["001"], vec![], "1", None, true),
            (vec![], vec!["001"], "1", None, false),
            (vec![], vec!["001"], "001", None, true),
            (vec!["group"], vec!["user"], "user", None, true),
        ] {
            let policy = ServicePolicy::new("access")
                .black_list(black)
                .white_list(white);
            assert_eq!(
                policy.check_access(user, group),
                allowed,
                "black={:?}, white={:?}, user={user:?}, group={group:?}",
                policy.black_list,
                policy.white_list,
            );
        }
    }

    #[test]
    fn plugin_namespace_requires_longest_prefix_and_preserves_body() {
        let mut policy = ServicePolicy::new("links").prefix(["u", "url", ""]);
        assert_eq!(
            policy.message_text(" URLqq音乐登录 TokenAbC "),
            Some("qq音乐登录 TokenAbC")
        );
        assert_eq!(policy.message_text("QQ音乐登录"), None);
        assert_eq!(policy.message_text("url"), Some(""));
        assert_eq!(policy.message_text("你好"), None);
        policy.prefix = vec!["示例".into()];
        assert_eq!(policy.message_text("示例查询 123"), Some("查询 123"));
        assert_eq!(policy.message_text("示查询"), None);
    }

    #[test]
    fn additional_prefixes_and_unprefixed_plugins_share_the_same_gate() {
        let mut policy = ServicePolicy::new("p").force_prefix(["ww"]);
        assert_eq!(policy.message_text("查询"), None);
        assert_eq!(policy.message_text("Ww查询"), Some("查询"));
        policy.disable_force_prefix = true;
        assert_eq!(policy.message_text(" 查询 "), Some("查询"));
        assert_eq!(policy.message_text(""), Some(""));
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
