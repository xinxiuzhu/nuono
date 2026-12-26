use crate::api::Bot;
use crate::core::trigger::{MatchData, Trigger, TriggerType};
use crate::plugin::Event;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub use crate::extract::CommandGroup;
pub use nuono_app::permission::{ActorPermission, PermissionLevel};

/// 指令处理器，接收完整事件；平台字符串 ID 与路由保持原样。
#[async_trait]
pub trait CommandHandler: Send + Sync {
    async fn handle(&self, bot: &Bot, event: &Event<'_>, data: MatchData) -> anyhow::Result<()>;
}

/// 指令允许触发的聊天场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CommandChatScope {
    /// 群聊与私聊均可触发（默认）。
    #[default]
    All,
    /// 仅群聊可触发。
    GroupOnly,
    /// 仅私聊可触发。
    PrivateOnly,
}

impl CommandChatScope {
    /// 稳定的规范字符串标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::GroupOnly => "group_only",
            Self::PrivateOnly => "private_only",
        }
    }

    /// 解析聊天场景字符串。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "group" | "group_only" => Some(Self::GroupOnly),
            "private" | "private_only" | "direct" => Some(Self::PrivateOnly),
            _ => None,
        }
    }

    /// 判断当前事件是否允许触发该指令。
    pub const fn allows_event(self, is_private: bool) -> bool {
        match self {
            Self::All => true,
            Self::GroupOnly => !is_private,
            Self::PrivateOnly => is_private,
        }
    }

    /// 校验运行期策略是否合法：插件声明为 `All` 时允许自由收窄，
    /// 声明为 `GroupOnly` 或 `PrivateOnly` 时锁定为安全/上下文硬边界，不得放宽。
    pub const fn allows_override(self, target: Self) -> bool {
        match self {
            Self::All => true,
            Self::GroupOnly => matches!(target, Self::GroupOnly),
            Self::PrivateOnly => matches!(target, Self::PrivateOnly),
        }
    }
}

/// 持久化保存的单指令运行期策略覆写（仅记录偏离插件声明的字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPolicyOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_scope: Option<CommandChatScope>,
}

impl CommandPolicyOverride {
    pub const fn is_empty(&self) -> bool {
        self.permission.is_none() && self.chat_scope.is_none()
    }
}

/// 单指令运行期策略补丁，未提供的字段保持原值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandPolicyPatch {
    pub enabled: Option<bool>,
    pub permission: Option<PermissionLevel>,
    pub chat_scope: Option<CommandChatScope>,
}

/// 单指令策略更新失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandPolicyError {
    NotFound,
    PermissionBelowMinimum {
        requested: PermissionLevel,
        minimum: PermissionLevel,
    },
    ChatScopeLocked {
        requested: CommandChatScope,
        declared: CommandChatScope,
    },
}

impl std::fmt::Display for CommandPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "指令不存在"),
            Self::PermissionBelowMinimum { requested, minimum } => write!(
                f,
                "指令权限不能低于插件声明的最低要求（请求：{}，最低：{}）",
                requested.as_str(),
                minimum.as_str()
            ),
            Self::ChatScopeLocked {
                requested,
                declared,
            } => write!(
                f,
                "该指令已由插件锁定触发场景为 {}，不允许调整为 {}",
                declared.as_str(),
                requested.as_str()
            ),
        }
    }
}

impl std::error::Error for CommandPolicyError {}

/// 结构化指令定义
#[derive(Clone, Serialize, Deserialize)]
pub struct Command {
    /// 稳定的指令匹配模式与管理端唯一标识。
    pub name: String,
    /// 可选的管理端可读显示名称（仅用于界面展示，绝不参与指令匹配或作为配置存储键）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub aliases: Vec<String>,
    pub description: String,
    pub usage: String,
    pub permission: PermissionLevel,
    /// 插件声明的最低权限下限，运行期覆写不可低于该值。
    #[serde(default)]
    pub min_permission: PermissionLevel,
    /// 当前生效的触发聊天场景。
    #[serde(default)]
    pub chat_scope: CommandChatScope,
    /// 插件声明的触发聊天场景边界（`GroupOnly` / `PrivateOnly` 不得放宽）。
    #[serde(default)]
    pub declared_chat_scope: CommandChatScope,
    pub priority: i32,
    #[serde(default = "default_command_block")]
    pub block: bool,
    #[serde(default)]
    pub to_me: bool,
    #[serde(skip)]
    pub handler: Option<Arc<dyn CommandHandler>>,
    pub plugin_name: Option<String>,
    /// 可选的管理端功能分组名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 可选的帮助卡片图标键名（未设置时自动按 `display_name` 或 `name` 从图标集匹配）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 可选的帮助卡片状态角标（如 `"常用"`、`"需登录"`、`"免前缀"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_tag: Option<String>,
    /// 是否在自动派生的二级帮助卡片中隐藏该指令（适合内部调试或重复入口）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden_in_help: bool,
    #[serde(default)]
    pub trigger_type: TriggerType,
    pub enabled: bool,
    /// 是否在匹配前剥离插件命令前缀。
    pub strip_prefix: bool,
}

impl Command {
    pub fn new(pattern: impl Into<String>, handler: Arc<dyn CommandHandler>) -> Self {
        Self {
            name: pattern.into(),
            trigger_type: TriggerType::EventCommand,
            handler: Some(handler),
            ..Self::default()
        }
    }

    /// 设置管理界面中展示的可读名称，不影响实际的指令匹配模式。
    pub fn display_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.display_name = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// 设置指令功能说明。
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = desc.into();
        self
    }

    /// 设置文本匹配方式（与处理函数接收 `&Event` 还是 `&Message` 无关）。
    /// `Prefix` 允许参数紧跟在指令词后而无需空格分隔；`Regex` 则会向处理函数提供位置捕获组与具名捕获组。
    pub fn match_type(mut self, match_type: TriggerType) -> Self {
        self.trigger_type = match_type;
        self
    }

    /// 追加单个指令别名。
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    /// 批量追加指令别名。
    pub fn aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases.extend(aliases.into_iter().map(Into::into));
        self
    }

    /// 设置用法示例文本。
    pub fn usage(mut self, usage: impl Into<String>) -> Self {
        self.usage = usage.into();
        self
    }

    /// 设置指令最低权限等级（同时作为运行期不可下调的安全下限）。
    pub fn permission(mut self, level: PermissionLevel) -> Self {
        self.permission = level;
        self.min_permission = level;
        self
    }

    /// 设置指令允许触发的聊天场景（`GroupOnly` / `PrivateOnly` 将作为安全/上下文硬边界锁定）。
    pub fn chat_scope(mut self, scope: CommandChatScope) -> Self {
        self.chat_scope = scope;
        self.declared_chat_scope = scope;
        self
    }

    /// 设置指令优先级（数值越小越先执行）。
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// 设置命中后是否阻断后续低优先级规则。
    pub fn block(mut self, block: bool) -> Self {
        self.block = block;
        self
    }

    /// 设置是否要求 @ 机器人（私聊不受限制）。
    pub fn to_me(mut self, to_me: bool) -> Self {
        self.to_me = to_me;
        self
    }

    /// 设置所属插件名。
    pub fn plugin(mut self, name: impl Into<String>) -> Self {
        self.plugin_name = Some(name.into());
        self
    }

    /// 设置管理后台功能分组名；空白字符串视为未分组。
    pub fn group(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.group = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// 绑定帮助卡片图标键名（搭配 `HelpIconSet` 使用，例如 `.icon("panel")`）。
    pub fn icon(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.icon = (!key.trim().is_empty()).then_some(key);
        self
    }

    /// 设置展示在帮助卡片上的短状态角标（如 `"常用"`、`"需登录"`）。
    pub fn help_tag(mut self, tag: impl Into<String>) -> Self {
        let tag = tag.into();
        self.help_tag = (!tag.trim().is_empty()).then_some(tag);
        self
    }

    /// 将当前指令从自动生成的插件帮助卡片中隐藏（不影响正常指令匹配）。
    pub fn hide_from_help(mut self) -> Self {
        self.hidden_in_help = true;
        self
    }

    /// 设置匹配前是否剥离插件命令前缀（支持双向覆写组级默认值）。
    pub fn strip_prefix(mut self, strip: bool) -> Self {
        self.strip_prefix = strip;
        self
    }

    pub fn to_triggers(&self) -> Vec<Trigger> {
        let mut patterns = vec![self.name.clone()];
        patterns.extend(self.aliases.iter().cloned());

        patterns
            .into_iter()
            .map(|p| {
                let handler = self
                    .handler
                    .clone()
                    .unwrap_or_else(|| Arc::new(NoopCommandHandler));
                let mut t = Trigger::new(self.trigger_type, p, "", self.block, self.to_me, handler);
                t.priority = self.priority;
                t.plugin_name = self.plugin_name.clone();
                t.group = self.group.clone();
                t.required_permission = Some(self.permission);
                t
            })
            .collect()
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command")
            .field("name", &self.name)
            .field("group", &self.group)
            .field("aliases", &self.aliases)
            .field("permission", &self.permission)
            .field("min_permission", &self.min_permission)
            .field("chat_scope", &self.chat_scope)
            .field("declared_chat_scope", &self.declared_chat_scope)
            .field("enabled", &self.enabled)
            .finish()
    }
}

struct NoopCommandHandler;

#[async_trait]
impl CommandHandler for NoopCommandHandler {
    async fn handle(&self, _: &Bot, _: &Event<'_>, _: MatchData) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Default for Command {
    fn default() -> Self {
        Self {
            name: String::new(),
            display_name: None,
            aliases: vec![],
            description: String::new(),
            usage: String::new(),
            permission: PermissionLevel::Everyone,
            min_permission: PermissionLevel::Everyone,
            chat_scope: CommandChatScope::All,
            declared_chat_scope: CommandChatScope::All,
            priority: 0,
            block: true,
            to_me: false,
            handler: None,
            plugin_name: None,
            group: None,
            icon: None,
            help_tag: None,
            hidden_in_help: false,
            trigger_type: TriggerType::EventCommand,
            enabled: true,
            strip_prefix: true,
        }
    }
}

fn default_command_block() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestNativeHandler;

    #[async_trait]
    impl CommandHandler for TestNativeHandler {
        async fn handle(
            &self,
            _bot: &Bot,
            _event: &Event<'_>,
            _match_data: MatchData,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn display_metadata_does_not_change_patterns_aliases_or_serialization() {
        let command = Command::new("^面板(.+)$", Arc::new(TestNativeHandler))
            .group("角色")
            .alias("^card(.+)$")
            .display_name("角色面板");
        assert_eq!(command.display_name.as_deref(), Some("角色面板"));
        let triggers = command.to_triggers();
        assert_eq!(triggers[0].pattern, "^面板(.+)$");
        assert_eq!(triggers[1].pattern, "^card(.+)$");
        let mut raw = serde_json::to_value(&command).unwrap();
        raw.as_object_mut().unwrap().remove("display_name");
        let restored: Command = serde_json::from_value(raw).unwrap();
        assert!(restored.display_name.is_none());
        assert_eq!(restored.group.as_deref(), Some("角色"));
    }

    fn cmd() -> Command {
        Command::new("roll", Arc::new(TestNativeHandler))
            .alias("r")
            .description("掷骰子")
            .usage("roll [count]")
            .permission(PermissionLevel::GroupAdmin)
            .priority(3)
            .block(false)
            .to_me(true)
            .plugin("dice")
            .group("骰子服务")
    }

    #[test]
    fn to_triggers_preserves_pattern_aliases_and_permissions() {
        let triggers = cmd().to_triggers();
        assert_eq!(triggers.len(), 2);
        assert!(triggers.iter().all(|t| {
            t.trigger_type == TriggerType::EventCommand
                && t.required_permission == Some(PermissionLevel::GroupAdmin)
                && t.plugin_name.as_deref() == Some("dice")
                && t.group.as_deref() == Some("骰子服务")
                && t.priority == 3
                && !t.block
                && t.to_me
        }));
        // 主模式必须排在最前，别名紧随其后。
        assert_eq!(triggers[0].pattern, "roll");
        assert_eq!(triggers[1].pattern, "r");
    }

    #[test]
    fn serialization_preserves_ui_and_toggle_fields() {
        let meta: Command = serde_json::from_value(serde_json::to_value(cmd()).unwrap()).unwrap();
        assert_eq!(meta.name, "roll");
        assert_eq!(meta.aliases, vec!["r"]);
        assert_eq!(meta.description, "掷骰子");
        assert_eq!(meta.usage, "roll [count]");
        assert_eq!(meta.permission, PermissionLevel::GroupAdmin);
        assert_eq!(meta.priority, 3);
        assert!(!meta.block);
        assert!(meta.to_me);
        assert_eq!(meta.plugin_name.as_deref(), Some("dice"));
        assert_eq!(meta.group.as_deref(), Some("骰子服务"));
        assert_eq!(meta.trigger_type, TriggerType::EventCommand);
        assert!(meta.enabled);
        assert!(meta.handler.is_none());
    }

    fn text_message(text: &str) -> crate::onebot::Message {
        crate::onebot::parse_message(
            &serde_json::json!({
                "time": 0, "self_id": 1, "post_type": "message", "message_type": "private",
                "sub_type": "friend", "message_id": 1, "user_id": 1, "message": text,
                "raw_message": text, "font": 0, "sender": {"user_id": 1, "nickname": "test"}
            })
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn event_prefix_accepts_attached_arguments_while_default_keeps_command_boundary() {
        let command = Command::new("设置阈值", Arc::new(TestNativeHandler));
        assert!(
            command.to_triggers()[0]
                .matches(&text_message("设置阈值235"))
                .is_none()
        );
        let triggers = command
            .match_type(TriggerType::Prefix)
            .alias("阈值")
            .to_triggers();
        for (trigger, input) in triggers.iter().zip(["设置阈值235", "阈值 240"]) {
            assert_eq!(
                trigger.matches(&text_message(input)).unwrap().args,
                if input.ends_with("235") { "235" } else { "240" }
            );
        }
    }

    #[test]
    fn event_regex_compiles_captures_alias_patterns_and_rejects_invalid_regex() {
        let triggers = Command::new("^(?P<name>.+)面板$", Arc::new(TestNativeHandler))
            .alias("^(?P<name>.+)面包$")
            .match_type(TriggerType::Regex)
            .to_triggers();
        for (trigger, input) in triggers.iter().zip(["今汐面板", "今夕面包"]) {
            let matched = trigger.matches(&text_message(input)).unwrap();
            assert!(matched.regex_named_groups["name"].starts_with('今'));
            assert_eq!(matched.regex_groups.len(), 1);
        }
        let invalid = Command::new("[", Arc::new(TestNativeHandler))
            .match_type(TriggerType::Regex)
            .to_triggers();
        assert!(invalid[0].matches(&text_message("[")).is_none());
    }

    #[test]
    fn event_full_match_requires_the_entire_text() {
        let trigger = Command::new("面板", Arc::new(TestNativeHandler))
            .match_type(TriggerType::FullMatch)
            .to_triggers()
            .remove(0);
        assert!(trigger.matches(&text_message("面板")).is_some());
        assert!(trigger.matches(&text_message("面板 今汐")).is_none());
    }

    #[test]
    fn command_group_builder_shares_defaults_and_supports_bidirectional_overrides() {
        let direct = Command::new("状态", Arc::new(TestNativeHandler))
            .group("运维")
            .display_name("查看状态");
        assert_eq!(direct.group.as_deref(), Some("运维"));
        assert_eq!(direct.display_name.as_deref(), Some("查看状态"));

        let group = CommandGroup::named("群务管理")
            .permission(PermissionLevel::GroupAdmin)
            .priority(5)
            .block(false)
            .to_me(true)
            .strip_prefix(false);

        let dynamic = group
            .build_command("禁言", Arc::new(TestNativeHandler))
            .display_name("禁言成员");
        assert_eq!(dynamic.group.as_deref(), Some("群务管理"));
        assert_eq!(dynamic.permission, PermissionLevel::GroupAdmin);
        assert_eq!(dynamic.priority, 5);
        assert!(!dynamic.block);
        assert!(dynamic.to_me);
        assert!(!dynamic.strip_prefix);

        let built = group
            .raw_command("踢人", Arc::new(TestNativeHandler))
            .raw_command_with("解散", Arc::new(TestNativeHandler), |cmd| {
                cmd.group("高危操作")
                    .permission(PermissionLevel::GroupOwner)
                    .priority(1)
                    .block(true)
                    .to_me(false)
                    .strip_prefix(true)
            })
            .build();
        assert_eq!(built.len(), 2);
        assert_eq!(built[0].name, "踢人");
        assert_eq!(built[0].group.as_deref(), Some("群务管理"));
        assert_eq!(built[0].permission, PermissionLevel::GroupAdmin);
        assert_eq!(built[0].priority, 5);
        assert!(!built[0].block);
        assert!(built[0].to_me);
        assert!(!built[0].strip_prefix);

        assert_eq!(built[1].name, "解散");
        assert_eq!(built[1].group.as_deref(), Some("高危操作"));
        assert_eq!(built[1].permission, PermissionLevel::GroupOwner);
        assert_eq!(built[1].priority, 1);
        assert!(built[1].block);
        assert!(!built[1].to_me);
        assert!(built[1].strip_prefix);
    }
}
