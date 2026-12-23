//! 系统帮助指令渲染：一级总菜单（`nuono帮助`）与单插件速查卡片。
//!
//! - 一级菜单按调用者权限过滤系统指令与插件目录，按插件当前生效前缀动态拼接二级帮助入口
//!   （如 `ww帮助`、`yh帮助`），并通过 `nuono-plugin` 共享的帮助卡片模板渲染成图；
//! - 若当前平台不支持发图或渲染失败，自动平滑回退为排版整洁的纯文本菜单。

use std::time::Duration;

use nuono_app::localization::Locale;
use nuono_plugin::help::{
    HelpCard, HelpColumns, HelpIcon, HelpItem, HelpSection, HelpTheme, encode_help_card_cached,
    format_prefixed_trigger,
};

use super::{
    CoreCommandPermission, CoreCommands, ResolvedCoreCommand, localized, resolve_commands,
};
use crate::config::CoreCommandsConfig;
use crate::core::ServicePolicy;
use crate::core::event_kernel::RuntimeEventContext;
use crate::core::permission::{ActorPermission, PermissionLevel};
use crate::core::plugin_host::{PluginHost, PluginInfoView};

const MAX_PLUGIN_HELP_COMMANDS: usize = 20;

const ICON_HELP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M9.5 9.5a2.5 2.5 0 0 1 5 0c0 2-2.5 2-2.5 4"/><circle cx="12" cy="17" r="0.8" fill="#000"/></svg>"##;
const ICON_STATUS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12h4l2.5-6 4 12 2.5-6H21"/></svg>"##;
const ICON_CLEAR: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/><path d="M10 11v6"/><path d="M14 11v6"/></svg>"##;
const ICON_BIND: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10 13a5 5 0 0 0 7.07 0l2.12-2.12a5 5 0 0 0-7.07-7.07L10.5 5.43"/><path d="M14 11a5 5 0 0 0-7.07 0L4.81 13.12a5 5 0 1 0 7.07 7.07L13.5 18.57"/></svg>"##;
const ICON_ACCOUNT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8" r="4"/><path d="M5 20a7 7 0 0 1 14 0"/></svg>"##;
const ICON_RESTART: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>"##;
const ICON_UPDATE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M5 20h14"/></svg>"##;

pub(super) async fn handle(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    query: &str,
    ctx: &RuntimeEventContext<'_>,
) {
    let locale = ctx.locale.locale;
    let query = query.trim();
    let card = if query.is_empty() {
        build_overview_card(commands, config, actor, locale).await
    } else {
        match build_plugin_detail_card(commands, config, actor, locale, query).await {
            Ok(card) => card,
            Err(message) => {
                ctx.send_reply_text(message, "CoreCommands").await;
                return;
            }
        }
    };
    send_card_or_text(commands, card, ctx).await;
}

async fn send_card_or_text(commands: &CoreCommands, card: HelpCard, ctx: &RuntimeEventContext<'_>) {
    let fallback_text = card.to_plain_text();
    let Ok(_permit) = commands.help_requests.clone().try_acquire_owned() else {
        ctx.send_reply_text(fallback_text, "CoreCommands").await;
        return;
    };
    let settings = commands.config.snapshot().await.image_output;
    let rendered = tokio::time::timeout(
        Duration::from_secs(8),
        commands.status_render_scope.render("help-card", move || {
            Ok(encode_help_card_cached(&card, &settings)?)
        }),
    )
    .await;

    match rendered {
        Ok(Ok(bytes)) if ctx.send_reply_image(&bytes, "CoreCommands").await => {}
        Ok(Ok(_)) => {
            ctx.send_reply_text(fallback_text, "CoreCommands").await;
        }
        result => {
            tracing::warn!(bot_id = ctx.bot_id, error = ?result, "Nuono 帮助卡生成失败，已回退文字");
            ctx.send_reply_text(fallback_text, "CoreCommands").await;
        }
    }
}

pub(super) async fn build_overview_card(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    locale: Locale,
) -> HelpCard {
    let prefix = config.effective_prefix();
    let mut card = HelpCard::new(localized(
        locale,
        "Nuono 帮助",
        "Nuono Help",
        "Nuono ヘルプ",
        "Nuono 도움말",
    ))
    .badge(format!("v{}", env!("CARGO_PKG_VERSION")))
    .theme(HelpTheme::nuono());

    let mut plugin_items = Vec::new();
    let mut sample_plugin_trigger: Option<String> = None;

    if let Some(source) = &commands.status_source {
        let entries = collect_visible_plugins(&source.host, prefix, actor).await;
        for entry in entries {
            if sample_plugin_trigger.is_none() && entry.has_dedicated_help {
                sample_plugin_trigger = Some(entry.trigger.clone());
            }
            let mut item = HelpItem::new(entry.trigger, entry.title);
            if let Some(summary) = entry.summary {
                item = item.description(summary);
            }
            if let Some(category) = entry.category {
                item = item.tag(category);
            }
            if let Some(icon) = entry.icon {
                item = item.icon(icon);
            }
            plugin_items.push(item);
        }
    }

    if plugin_items.is_empty() {
        card = card.subtitle(localized(
            locale,
            "发送下方系统指令即可使用对应功能",
            "Send any command below to get started",
            "以下のコマンドを送信して利用できます",
            "아래 명령을 보내 기능을 사용할 수 있습니다",
        ));
    } else {
        card = card.subtitle(localized(
            locale,
            "发送插件对应指令即可进入二级功能菜单",
            "Send a plugin's help trigger below to open its menu",
            "プラグイン別のヘルプコマンドを送ると詳細メニューを開けます",
            "플러그인별 도움말 명령을 보내 상세 메뉴를 열 수 있습니다",
        ));
        card = card.section(
            HelpSection::new(localized(
                locale,
                "插件功能目录",
                "Plugin Directory",
                "プラグイン一覧",
                "플러그인 목록",
            ))
            .subtitle(localized(
                locale,
                "发送高亮指令进入对应插件菜单",
                "Send highlighted trigger for plugin menu",
                "ハイライトされたコマンドで各メニューへ",
                "강조된 명령으로 각 플러그인 메뉴 열기",
            ))
            .columns(HelpColumns::Double)
            .items(plugin_items),
        );
    }

    let core_items: Vec<HelpItem> = resolve_commands(config)
        .into_iter()
        .filter(|item| item.enabled && can_view_core_command(actor, item.permission))
        .map(|item| build_core_command_item(&item, prefix, locale))
        .collect();

    if !core_items.is_empty() {
        card = card.section(
            HelpSection::new(localized(
                locale,
                "系统指令",
                "System Commands",
                "システムコマンド",
                "시스템 명령",
            ))
            .subtitle(localized(
                locale,
                "Nuono 框架内置基础入口",
                "Built-in Nuono commands",
                "Nuono 標準コマンド",
                "Nuono 기본 제공 명령",
            ))
            .columns(HelpColumns::Single)
            .items(core_items),
        );
    }

    if let Some(sample) = sample_plugin_trigger {
        card = card.note(localized(
            locale,
            &format!(
                "发送插件卡片上的指令（如「{sample}」）可打开该插件专属菜单；也可发送「{prefix} 帮助 <插件名或前缀>」速查指令。"
            ),
            &format!(
                "Send a plugin trigger (e.g. \"{sample}\") to open its menu, or \"{prefix} help <plugin/prefix>\" for a quick list."
            ),
            &format!(
                "「{sample}」などで各プラグインのメニューを開けます。「{prefix} help <プラグイン名/接頭辞>」で簡易一覧も確認できます。"
            ),
            &format!(
                "\"{sample}\" 등으로 플러그인 메뉴를 열거나 \"{prefix} help <플러그인/접두사>\"로 명령을 조회할 수 있습니다."
            ),
        ));
    }

    card.footer(localized(
        locale,
        "Nuono · 一级功能目录与帮助入口",
        "Nuono · Command Directory",
        "Nuono · 機能ディレクトリ",
        "Nuono · 기능 디렉터리",
    ))
}

async fn build_plugin_detail_card(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    locale: Locale,
    query: &str,
) -> Result<HelpCard, String> {
    let prefix = config.effective_prefix();
    let Some(source) = &commands.status_source else {
        return Err(localized(
            locale,
            "当前运行模式未挂载插件目录。",
            "No plugin catalog is attached to this runtime.",
            "現在の実行環境にはプラグイン一覧が接続されていません。",
            "현재 런타임에는 플러그인 목록이 연결되어 있지 않습니다.",
        ));
    };

    let target = query.trim().to_lowercase();
    let configs = source.host.list_plugin_configs().await;
    let mut matched = None;
    for plugin in configs {
        if !plugin.enabled
            || !plugin.check_permission(actor)
            || nuono_plugin::config::runtime_configuration(&plugin.name)
                .is_some_and(|cfg| !cfg.enabled)
        {
            continue;
        }
        let info = source.host.get_plugin_info(&plugin.name).await;
        let matches_prefix = plugin
            .effective_prefixes()
            .iter()
            .any(|p| !p.trim().is_empty() && p.trim().to_lowercase() == target);
        if plugin.name.to_lowercase() == target
            || info.display_name.to_lowercase() == target
            || matches_prefix
        {
            matched = Some((plugin, info));
            break;
        }
    }

    let Some((plugin, info)) = matched else {
        return Err(localized(
            locale,
            &format!("未找到已启用的插件「{query}」，请发送「{prefix} 帮助」查看插件目录。"),
            &format!(
                "Enabled plugin \"{query}\" was not found. Send \"{prefix} help\" to view the plugin directory."
            ),
            &format!(
                "有効なプラグイン「{query}」が見つかりません。「{prefix} help」で一覧を確認してください。"
            ),
            &format!(
                "활성화된 플러그인 \"{query}\"을(를) 찾을 수 없습니다. \"{prefix} help\"로 목록을 확인하세요."
            ),
        ));
    };

    let title = if info.display_name.trim().is_empty() || info.display_name == plugin.name {
        plugin.name.clone()
    } else {
        info.display_name.clone()
    };

    let prefixes: Vec<String> = plugin
        .effective_prefixes()
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect();
    let primary_prefix = prefixes.first().map(String::as_str);

    let all_commands = source.host.trigger_registry().get_all_commands();
    let mut plugin_commands: Vec<_> = all_commands
        .into_iter()
        .filter(|cmd| {
            cmd.enabled
                && cmd.plugin_name.as_deref() == Some(plugin.name.as_str())
                && actor.has_permission(cmd.permission)
        })
        .collect();
    plugin_commands.sort_by(|a, b| a.name.cmp(&b.name));

    let dedicated_help = resolve_dedicated_help_trigger(&info, primary_prefix, &plugin_commands);

    let mut card = HelpCard::new(title);
    if !prefixes.is_empty() {
        let joined = prefixes.join(" / ");
        card = card.badge(localized(
            locale,
            &format!("前缀 {joined}"),
            &format!("Prefix {joined}"),
            &format!("接頭辞 {joined}"),
            &format!("접두사 {joined}"),
        ));
    } else if !info.version.trim().is_empty() {
        card = card.badge(format!("v{}", info.version.trim()));
    }

    let summary = info
        .help
        .as_ref()
        .and_then(|help| help.summary.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let desc = info.description.trim();
            (!desc.is_empty()).then_some(desc)
        });
    if let Some(summary) = summary {
        card = card.subtitle(summary);
    }

    if let Some(help_trigger) = dedicated_help {
        card = card.note(localized(
            locale,
            &format!("发送「{help_trigger}」可打开该插件自带完整帮助菜单。"),
            &format!("Send \"{help_trigger}\" to open this plugin's own full help menu."),
            &format!("「{help_trigger}」でプラグイン独自の完全メニューを開けます。"),
            &format!("\"{help_trigger}\"을(를) 보내 플러그인 전용 전체 메뉴를 열 수 있습니다."),
        ));
    }

    let total = plugin_commands.len();
    let items: Vec<HelpItem> = plugin_commands
        .into_iter()
        .take(MAX_PLUGIN_HELP_COMMANDS)
        .map(|command| {
            let raw_trigger = if !command.usage.trim().is_empty() {
                command.usage.trim().to_owned()
            } else {
                command.name.clone()
            };
            let trigger = if command.strip_prefix {
                prepend_prefix_if_missing(primary_prefix, &raw_trigger)
            } else {
                raw_trigger
            };
            let item_title = command
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(&command.name)
                .to_owned();
            let mut item = HelpItem::new(trigger, item_title);
            if !command.description.trim().is_empty() {
                item = item.description(command.description.trim());
            }
            if let Some(group) = command
                .group
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                item = item.tag(group);
            }
            item
        })
        .collect();

    if items.is_empty() {
        card = card.note(localized(
            locale,
            "该插件暂未声明可展示的已启用指令。",
            "This plugin has no enabled commands listed.",
            "このプラグインには表示可能な有効コマンドがありません。",
            "이 플러그인에 표시할 활성 명령이 없습니다.",
        ));
    } else {
        card = card.section(
            HelpSection::new(localized(
                locale,
                "指令列表",
                "Commands",
                "コマンド一覧",
                "명령 목록",
            ))
            .columns(HelpColumns::Single)
            .items(items),
        );
        if total > MAX_PLUGIN_HELP_COMMANDS {
            let remaining = total - MAX_PLUGIN_HELP_COMMANDS;
            card = card.note(localized(
                locale,
                &format!("另有 {remaining} 条指令，可在控制台「指令中心」查看完整列表。"),
                &format!("{remaining} more commands are listed in the web Command Center."),
                &format!("他 {remaining} 件のコマンドは管理画面のコマンドセンターで確認できます。"),
                &format!("외 {remaining}개 명령은 웹 명령 센터에서 확인할 수 있습니다."),
            ));
        }
    }

    Ok(card.footer(localized(
        locale,
        &format!("Nuono · 发送「{prefix} 帮助」返回总目录"),
        &format!("Nuono · Send \"{prefix} help\" to return"),
        &format!("Nuono · 「{prefix} help」で一覧へ戻る"),
        &format!("Nuono · \"{prefix} help\"로 목록 돌아가기"),
    )))
}

struct VisiblePluginEntry {
    title: String,
    trigger: String,
    summary: Option<String>,
    category: Option<String>,
    icon: Option<HelpIcon>,
    has_dedicated_help: bool,
}

async fn collect_visible_plugins(
    host: &PluginHost,
    core_prefix: &str,
    actor: ActorPermission,
) -> Vec<VisiblePluginEntry> {
    let mut configs = host.list_plugin_configs().await;
    configs.retain(|plugin| {
        plugin.enabled
            && plugin.check_permission(actor)
            && nuono_plugin::config::runtime_configuration(&plugin.name)
                .is_none_or(|cfg| cfg.enabled)
    });
    configs.sort_by(|a, b| a.name.cmp(&b.name));
    if configs.is_empty() {
        return Vec::new();
    }

    let all_commands = host.trigger_registry().get_all_commands();
    let mut entries = Vec::with_capacity(configs.len());

    for plugin in configs {
        let info = host.get_plugin_info(&plugin.name).await;
        if info.help.as_ref().is_some_and(|help| help.hidden) {
            continue;
        }
        let plugin_commands: Vec<_> = all_commands
            .iter()
            .filter(|cmd| {
                cmd.enabled
                    && cmd.plugin_name.as_deref() == Some(plugin.name.as_str())
                    && actor.has_permission(cmd.permission)
            })
            .cloned()
            .collect();

        let primary_prefix = primary_prefix(&plugin);
        let dedicated =
            resolve_dedicated_help_trigger(&info, primary_prefix.as_deref(), &plugin_commands);

        // 未显式声明帮助入口且没有任何可展示聊天指令的纯后台插件，默认不占用普通用户一级菜单版面。
        if dedicated.is_none() && info.help.is_none() && plugin_commands.is_empty() {
            continue;
        }

        let (trigger, has_dedicated_help) = match dedicated {
            Some(trigger) => (trigger, true),
            None => {
                let lookup_key = primary_prefix.as_deref().unwrap_or(&plugin.name);
                (format!("{core_prefix} 帮助 {lookup_key}"), false)
            }
        };

        let title = if info.display_name.trim().is_empty() {
            plugin.name.clone()
        } else {
            info.display_name.trim().to_owned()
        };

        let summary = info
            .help
            .as_ref()
            .and_then(|help| help.summary.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let desc = info.description.trim();
                (!desc.is_empty()).then_some(desc)
            })
            .map(str::to_owned);

        let category = info
            .help
            .as_ref()
            .and_then(|help| help.category.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        let icon = info.help.as_ref().and_then(|help| help.icon.clone());

        entries.push(VisiblePluginEntry {
            title,
            trigger,
            summary,
            category,
            icon,
            has_dedicated_help,
        });
    }

    entries
}

fn primary_prefix(plugin: &ServicePolicy) -> Option<String> {
    plugin
        .effective_prefixes()
        .into_iter()
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

fn resolve_dedicated_help_trigger(
    info: &PluginInfoView,
    primary_prefix: Option<&str>,
    plugin_commands: &[std::sync::Arc<crate::core::command::Command>],
) -> Option<String> {
    if let Some(entry) = info
        .help
        .as_ref()
        .and_then(|help| help.entry.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(format_prefixed_trigger(primary_prefix, entry));
    }

    // 存量插件零改造兜底：若插件已启用名为「帮助 / help / 菜单」的指令，自动拼出 `<前缀>帮助`。
    for candidate in ["帮助", "菜单", "help"] {
        if let Some(found) = plugin_commands.iter().find(|cmd| {
            cmd.name.trim().eq_ignore_ascii_case(candidate)
                || cmd
                    .aliases
                    .iter()
                    .any(|alias| alias.trim().eq_ignore_ascii_case(candidate))
        }) {
            let sub = if found.name.trim().eq_ignore_ascii_case(candidate) {
                found.name.trim()
            } else {
                candidate
            };
            let prefix = found.strip_prefix.then_some(primary_prefix).flatten();
            return Some(format_prefixed_trigger(prefix, sub));
        }
    }

    None
}

fn prepend_prefix_if_missing(primary_prefix: Option<&str>, usage: &str) -> String {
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

fn can_view_core_command(actor: ActorPermission, required: CoreCommandPermission) -> bool {
    match required {
        CoreCommandPermission::Everyone => true,
        CoreCommandPermission::GroupAdmin => actor.has_permission(PermissionLevel::GroupAdmin),
        CoreCommandPermission::BotAdmin => actor.has_permission(PermissionLevel::BotAdmin),
    }
}

fn build_core_command_item(item: &ResolvedCoreCommand, prefix: &str, locale: Locale) -> HelpItem {
    let sub = match locale {
        Locale::ZhCn => item.definition.name,
        Locale::En | Locale::Ja | Locale::Ko => item.definition.english,
    };
    let mut trigger = match item.definition.arg_hint {
        Some(hint) if locale == Locale::ZhCn => format!("{prefix} {sub} {hint}"),
        _ => format!("{prefix} {sub}"),
    };
    if !item.aliases.is_empty() {
        let joined = item.aliases.join(" / ");
        trigger.push_str(&format!(" ({joined})"));
    }

    let title = localized_title(item.definition.key, locale);
    let description = localized_description(item.definition.key, locale);
    let mut help_item = HelpItem::new(trigger, title)
        .description(description)
        .icon(core_command_icon(item.definition.key));

    if let Some(tag) = permission_tag(item.permission, locale) {
        help_item = help_item.tag(tag);
    }
    help_item
}

fn core_command_icon(key: &str) -> HelpIcon {
    match key {
        "help" => HelpIcon::svg(ICON_HELP),
        "status" => HelpIcon::svg(ICON_STATUS),
        "clear" => HelpIcon::svg(ICON_CLEAR),
        "bind" => HelpIcon::svg(ICON_BIND),
        "account" => HelpIcon::svg(ICON_ACCOUNT),
        "restart" => HelpIcon::svg(ICON_RESTART),
        "update_all" => HelpIcon::svg(ICON_UPDATE),
        _ => HelpIcon::svg(ICON_HELP),
    }
}

fn permission_tag(permission: CoreCommandPermission, locale: Locale) -> Option<String> {
    match permission {
        CoreCommandPermission::Everyone => None,
        CoreCommandPermission::GroupAdmin => Some(localized(
            locale,
            "群管理员",
            "Group Admin",
            "グループ管理",
            "그룹 관리자",
        )),
        CoreCommandPermission::BotAdmin => {
            Some(localized(locale, "管理员", "Bot Admin", "管理者", "관리자"))
        }
    }
}

fn localized_title(key: &str, locale: Locale) -> String {
    match key {
        "help" => localized(locale, "系统帮助", "Help", "ヘルプ", "도움말"),
        "status" => localized(locale, "运行状态", "Status", "ステータス", "실행 상태"),
        "clear" => localized(
            locale,
            "清空 AI 上下文",
            "Clear AI Context",
            "AI 会話をクリア",
            "AI 컨텍스트 비우기",
        ),
        "bind" => localized(
            locale,
            "账号绑定",
            "Account Bind",
            "アカウント連携",
            "계정 연동",
        ),
        "account" => localized(
            locale,
            "账号与解绑",
            "Account",
            "アカウント管理",
            "계정 관리",
        ),
        "restart" => localized(locale, "重启服务", "Restart", "再起動", "서비스 재시작"),
        "update_all" => localized(
            locale,
            "全部更新",
            "Update All",
            "一括更新",
            "전체 업데이트",
        ),
        _ => key.to_owned(),
    }
}

fn localized_description(key: &str, locale: Locale) -> String {
    match key {
        "help" => localized(
            locale,
            "查看系统核心指令与已启用插件目录",
            "Show system commands and enabled plugin directory",
            "システムコマンドと有効なプラグイン一覧を表示",
            "시스템 명령과 활성화된 플러그인 목록 보기",
        ),
        "status" => localized(
            locale,
            "查看 Nuono 图片状态卡与插件公开统计",
            "Show Nuono status card and public plugin stats",
            "Nuono のステータスカードと公開プラグイン統計を表示",
            "Nuono 상태 카드 및 공개 플러그인 통계 보기",
        ),
        "clear" => localized(
            locale,
            "清空当前群聊或私聊的 AI 对话上下文与滚动摘要（保留长期记忆）",
            "Clear AI conversation context and rolling summary for this chat (keeps long-term memories)",
            "現在のチャットの AI 会話コンテキストと要約をクリア（長期記憶は保持）",
            "현재 대화의 AI 컨텍스트와 요약을 비움(장기 기억 유지)",
        ),
        "bind" => localized(
            locale,
            "发起或确认跨平台账号绑定（支持 Web 与多聊天平台）",
            "Start or confirm cross-platform account binding (Web & chat platforms)",
            "クロスプラットフォームのアカウント連携を開始・確認",
            "크로스 플랫폼 계정 연동 시작 또는 확인",
        ),
        "account" => localized(
            locale,
            "查看当前账号已绑定平台或安全解绑指定平台",
            "View bound platforms or safely unbind a platform identity",
            "連携済みプラットフォーム一覧の確認と安全な解除",
            "연동된 플랫폼 목록 조회 및 안전한 연동 해제",
        ),
        "restart" => localized(
            locale,
            "安全重启 Nuono 服务进程",
            "Safely restart the Nuono service",
            "Nuono サービスを安全に再起動",
            "Nuono 서비스를 안전하게 재시작",
        ),
        "update_all" => localized(
            locale,
            "检查并更新 Nuono 框架与已安装扩展（插件与适配器）",
            "Check and update Nuono and all installed extensions",
            "Nuono 本体と導入済み拡張機能の更新を確認して適用",
            "Nuono 본체와 설치된 확장 기능의 업데이트를 확인하고 적용",
        ),
        _ => String::new(),
    }
}
