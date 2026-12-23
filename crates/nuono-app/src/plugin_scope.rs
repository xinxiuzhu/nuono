//! 插件准入范围模型（由站点管理员维护，与群/个人自助覆盖严格分层）。

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// 群聊或私聊维度的插件开放策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginScopeMode {
    /// 默认全部开放；名单中登记的对象被排除。
    #[default]
    All,
    /// 仅名单中登记的指定对象开放；其余及后续新增对象默认关闭。
    Selected,
    /// 全部禁止。
    None,
}

impl PluginScopeMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Selected => "selected",
            Self::None => "none",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "selected" => Some(Self::Selected),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// 准入名单条目的规则类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginScopeRule {
    /// 在 `selected` 模式下放行目标。
    Allow,
    /// 在 `all` 模式下排除目标。
    Deny,
}

impl PluginScopeRule {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// 单个插件的完整站点级准入范围配置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PluginAccessScope {
    pub group_scope: PluginScopeMode,
    pub direct_scope: PluginScopeMode,
    /// `group_scope == Selected` 时放行的规范群对象 ID 列表。
    pub allowed_group_ids: Vec<i64>,
    /// `group_scope == All` 时排除的规范群对象 ID 列表。
    pub denied_group_ids: Vec<i64>,
    /// `direct_scope == Selected` 时放行的站内账号 ID 列表。
    pub allowed_user_ids: Vec<i64>,
    /// `direct_scope == All` 时排除的站内账号 ID 列表。
    pub denied_user_ids: Vec<i64>,
}

impl PluginAccessScope {
    #[must_use]
    pub fn allows_group(&self, group_id: i64) -> bool {
        match self.group_scope {
            PluginScopeMode::All => !self.denied_group_ids.contains(&group_id),
            PluginScopeMode::Selected => self.allowed_group_ids.contains(&group_id),
            PluginScopeMode::None => false,
        }
    }

    #[must_use]
    pub fn allows_direct(&self, user_id: Option<i64>) -> bool {
        match self.direct_scope {
            PluginScopeMode::All => user_id.is_none_or(|id| !self.denied_user_ids.contains(&id)),
            PluginScopeMode::Selected => {
                user_id.is_some_and(|id| self.allowed_user_ids.contains(&id))
            }
            PluginScopeMode::None => false,
        }
    }

    /// 是否存在任何非默认全开放的限制。
    #[must_use]
    pub fn is_restricted(&self) -> bool {
        self.group_scope != PluginScopeMode::All
            || self.direct_scope != PluginScopeMode::All
            || !self.denied_group_ids.is_empty()
            || !self.denied_user_ids.is_empty()
    }

    /// 归一化并去重排序各目标列表。
    pub fn normalize(&mut self) {
        for list in [
            &mut self.allowed_group_ids,
            &mut self.denied_group_ids,
            &mut self.allowed_user_ids,
            &mut self.denied_user_ids,
        ] {
            list.sort_unstable();
            list.dedup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PluginAccessScope, PluginScopeMode};

    #[test]
    fn group_scope_modes_enforce_allow_deny_and_none() {
        let mut scope = PluginAccessScope::default();
        assert!(scope.allows_group(10));

        scope.denied_group_ids = vec![10];
        assert!(!scope.allows_group(10));
        assert!(scope.allows_group(20));

        scope.group_scope = PluginScopeMode::Selected;
        scope.allowed_group_ids = vec![20];
        assert!(!scope.allows_group(10));
        assert!(scope.allows_group(20));
        assert!(!scope.allows_group(30));

        scope.group_scope = PluginScopeMode::None;
        assert!(!scope.allows_group(20));
    }

    #[test]
    fn direct_scope_modes_handle_unregistered_and_registered_users() {
        let mut scope = PluginAccessScope::default();
        assert!(scope.allows_direct(None));
        assert!(scope.allows_direct(Some(1)));

        scope.denied_user_ids = vec![1];
        assert!(scope.allows_direct(None));
        assert!(!scope.allows_direct(Some(1)));
        assert!(scope.allows_direct(Some(2)));

        scope.direct_scope = PluginScopeMode::Selected;
        scope.allowed_user_ids = vec![2];
        assert!(!scope.allows_direct(None));
        assert!(!scope.allows_direct(Some(1)));
        assert!(scope.allows_direct(Some(2)));

        scope.direct_scope = PluginScopeMode::None;
        assert!(!scope.allows_direct(None));
        assert!(!scope.allows_direct(Some(2)));
    }
}
