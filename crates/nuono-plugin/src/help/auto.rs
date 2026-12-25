//! 「指令即帮助」自动二级帮助配置与命令处理器。

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use super::{
    CommandHelpOptions, DynamicButtonsFn, DynamicNoteFn, HelpAppearance, HelpCard, HelpColumns,
    HelpIcon, HelpIconSet, HelpSection, HelpTheme, MAX_HELP_BACKDROP_BYTES,
    format_prefixed_trigger,
};
#[cfg(feature = "image")]
use super::{send_help_card, send_help_card_with_buttons};
use crate::Bot;
use crate::api::button::ButtonOne;
use crate::core::command::{ActorPermission, Command, CommandHandler, PermissionLevel};
use crate::core::trigger::{MatchData, TriggerType};
use crate::plugin::{Event, PluginContext};

/// 搭配 [`MountedPlugin::with_auto_help`](crate::MountedPlugin::with_auto_help) 使用的自动二级帮助配置。
///
/// 只需在 `mount` 末尾挂载一次，即可自动从当前插件已注册的所有 `CommandGroup` 派生二级帮助图，
/// 支持实时前缀、调用者权限过滤、自定义皮肤、批量图标集、动态提示与快捷按钮。
#[derive(Clone)]
#[non_exhaustive]
pub struct AutoHelpConfig {
    pub title: String,
    pub trigger: String,
    pub aliases: Vec<String>,
    pub group: String,
    pub description: String,
    pub default_prefix: Option<String>,
    pub subtitle: Option<String>,
    pub badge: Option<String>,
    pub theme: HelpTheme,
    pub appearance: HelpAppearance,
    pub columns: HelpColumns,
    pub icons: HelpIconSet,
    pub banner: Option<Cow<'static, [u8]>>,
    pub background: Option<Cow<'static, [u8]>>,
    pub extra_sections: Vec<HelpSection>,
    pub notes: Vec<String>,
    pub dynamic_notes: Vec<DynamicNoteFn>,
    pub buttons: Option<DynamicButtonsFn>,
    pub footer: Option<String>,
    pub footer_logo: Option<HelpIcon>,
}

impl fmt::Debug for AutoHelpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoHelpConfig")
            .field("title", &self.title)
            .field("trigger", &self.trigger)
            .field("aliases", &self.aliases)
            .field("default_prefix", &self.default_prefix)
            .field("appearance", &self.appearance)
            .field("columns", &self.columns)
            .field("icons", &self.icons)
            .finish_non_exhaustive()
    }
}

impl AutoHelpConfig {
    /// 构造默认自动二级帮助配置（默认触发词 `"帮助"`，别名 `"help"`）。
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        let title = title.into();
        Self {
            description: format!("查看 {title} 全部功能帮助"),
            title,
            trigger: "帮助".to_owned(),
            aliases: vec!["help".to_owned()],
            group: "帮助".to_owned(),
            default_prefix: None,
            subtitle: None,
            badge: None,
            theme: HelpTheme::default(),
            appearance: HelpAppearance::Light,
            columns: HelpColumns::Auto,
            icons: HelpIconSet::new(),
            banner: None,
            background: None,
            extra_sections: Vec::new(),
            notes: Vec::new(),
            dynamic_notes: Vec::new(),
            buttons: None,
            footer: None,
            footer_logo: None,
        }
    }

    /// 设置二级帮助主触发词（不含前缀，默认 `"帮助"`）。
    #[must_use]
    pub fn trigger(mut self, trigger: impl Into<String>) -> Self {
        let value = trigger.into();
        if !value.trim().is_empty() {
            self.trigger = value;
        }
        self
    }

    /// 替换触发词别名列表（默认 `["help"]`）。
    #[must_use]
    pub fn aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    /// 设置该帮助指令在后台指令中心的分组名（默认 `"帮助"`）。
    #[must_use]
    pub fn group(mut self, group: impl Into<String>) -> Self {
        let value = group.into();
        if !value.trim().is_empty() {
            self.group = value;
        }
        self
    }

    /// 设置默认回退前缀（仅在调用事件无显式前缀时使用；运行时始终优先使用 `event.command_prefix()`）。
    #[must_use]
    pub fn default_prefix(mut self, prefix: impl Into<String>) -> Self {
        let value = prefix.into();
        self.default_prefix = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置帮助卡副标题。
    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let value = subtitle.into();
        self.subtitle = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 显式覆写右上角徽章（默认自动显示当前生效前缀）。
    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        let value = badge.into();
        self.badge = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置卡片配色主题。
    #[must_use]
    pub fn theme(mut self, theme: HelpTheme) -> Self {
        self.theme = theme;
        self
    }

    /// 设置明暗皮肤。
    #[must_use]
    pub fn appearance(mut self, appearance: HelpAppearance) -> Self {
        self.appearance = appearance;
        self
    }

    /// 设置分组网格列数（默认 `HelpColumns::Auto`）。
    #[must_use]
    pub fn columns(mut self, columns: HelpColumns) -> Self {
        self.columns = columns;
        self
    }

    /// 绑定批量图标集。
    #[must_use]
    pub fn icons(mut self, icons: HelpIconSet) -> Self {
        self.icons = icons;
        self
    }

    /// 设置顶部横幅插画。
    #[must_use]
    pub fn banner(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.banner = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 设置全局背景底图。
    #[must_use]
    pub fn background(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.background = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 追加不对应常规指令的补充功能分组（例如免前缀快捷触发表情说明）。
    #[must_use]
    pub fn extra_section(mut self, section: HelpSection) -> Self {
        self.extra_sections.push(section);
        self
    }

    /// 追加静态底部提示说明。
    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        let value = note.into();
        if !value.trim().is_empty() {
            self.notes.push(value);
        }
        self
    }

    /// 追加按当前运行配置动态生成的底部提示说明（例如展示当前每日次数上限）。
    #[must_use]
    pub fn dynamic_note<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> Option<String> + Send + Sync + 'static,
    {
        self.dynamic_notes.push(Arc::new(provider));
        self
    }

    /// 设置发送帮助卡时一并附带的跨平台快捷按钮生成闭包（参数为当前生效前缀）。
    #[must_use]
    pub fn buttons<F>(mut self, provider: F) -> Self
    where
        F: Fn(&str) -> Vec<ButtonOne> + Send + Sync + 'static,
    {
        self.buttons = Some(Arc::new(provider));
        self
    }

    /// 设置居中页脚文案。
    #[must_use]
    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        let value = footer.into();
        self.footer = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置页脚品牌文字 Logo（例如 `HelpIcon::svg(nuono_plugin::help::brand::NUONO_BRAND_WORDMARK_SVG)`）。
    #[must_use]
    pub fn footer_logo(mut self, logo: HelpIcon) -> Self {
        self.footer_logo = Some(logo);
        self
    }

    /// 按当前前缀、调用者权限与命令快照构造完整 [`HelpCard`]。
    #[must_use]
    pub fn build_card(
        &self,
        commands: &[Command],
        prefix: Option<&str>,
        actor: ActorPermission,
    ) -> HelpCard {
        let effective_prefix = prefix
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or(self.default_prefix.as_deref());
        let mut options = CommandHelpOptions::new()
            .actor(actor)
            .icons(self.icons.clone())
            .columns(self.columns);
        if let Some(p) = effective_prefix {
            options = options.prefix(p);
        }

        let mut card = HelpCard::from_commands(&self.title, commands, &options)
            .theme(self.theme)
            .appearance(self.appearance);
        if let Some(subtitle) = &self.subtitle {
            card = card.subtitle(subtitle.clone());
        }
        if let Some(badge) = &self.badge {
            card = card.badge(badge.clone());
        }
        if let Some(banner) = &self.banner {
            card.banner = Some(banner.clone());
        }
        if let Some(background) = &self.background {
            card.background = Some(background.clone());
        }
        for section in &self.extra_sections {
            card = card.section(section.clone());
        }
        for note in &self.notes {
            card = card.note(note.clone());
        }
        for provider in &self.dynamic_notes {
            if let Some(note) = provider() {
                card = card.note(note);
            }
        }
        if let Some(footer) = &self.footer {
            card = card.footer(footer.clone());
        }
        if let Some(footer_logo) = &self.footer_logo {
            card = card.footer_logo(footer_logo.clone());
        }
        card
    }
}

struct AutoHelpHandler {
    ctx: PluginContext,
    commands: Arc<[Command]>,
    config: AutoHelpConfig,
}

#[async_trait]
impl CommandHandler for AutoHelpHandler {
    async fn handle(&self, bot: &Bot, event: &Event<'_>, _data: MatchData) -> anyhow::Result<()> {
        let actor = self.ctx.permission_manager().evaluate(event.raw()).await;
        let live_prefix = event.command_prefix().trim();
        let prefix = if !live_prefix.is_empty() {
            Some(live_prefix)
        } else {
            self.config.default_prefix.as_deref()
        };
        let card = self.config.build_card(&self.commands, prefix, actor);
        let buttons = self
            .config
            .buttons
            .as_ref()
            .map(|provider| provider(prefix.unwrap_or("")))
            .unwrap_or_default();

        #[cfg(feature = "image")]
        {
            if buttons.is_empty() {
                send_help_card(bot, &self.ctx, card).await?;
            } else {
                send_help_card_with_buttons(bot, &self.ctx, card, buttons).await?;
            }
        }
        #[cfg(not(feature = "image"))]
        {
            let text = card.to_plain_text();
            if buttons.is_empty() || bot.send_options(text.clone(), buttons).await.is_err() {
                bot.send(text).await?;
            }
        }
        Ok(())
    }
}

pub(crate) fn build_auto_help_command(
    ctx: PluginContext,
    existing_commands: Vec<Command>,
    config: AutoHelpConfig,
) -> Command {
    let trigger = config.trigger.clone();
    let aliases = config.aliases.clone();
    let group = config.group.clone();
    let description = config.description.clone();
    let usage = format_prefixed_trigger(config.default_prefix.as_deref(), &trigger);
    let handler = Arc::new(AutoHelpHandler {
        ctx,
        commands: Arc::from(existing_commands),
        config,
    });
    Command::new(trigger, handler)
        .aliases(aliases)
        .group(group)
        .match_type(TriggerType::FullMatch)
        .description(description)
        .usage(usage)
        .hide_from_help()
}

pub(super) fn prepend_prefix_if_missing(primary_prefix: Option<&str>, usage: &str) -> String {
    let usage = usage.trim();
    let Some(prefix) = primary_prefix
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return usage.to_owned();
    };
    if usage
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        return usage.to_owned();
    }
    format_prefixed_trigger(Some(prefix), usage)
}

pub(super) fn command_permission_tag(level: PermissionLevel) -> Option<&'static str> {
    match level {
        PermissionLevel::Everyone => None,
        PermissionLevel::GroupAdmin => Some("群管理"),
        PermissionLevel::GroupOwner => Some("群主"),
        PermissionLevel::BotAdmin | PermissionLevel::BotOwner => Some("管理员"),
    }
}
