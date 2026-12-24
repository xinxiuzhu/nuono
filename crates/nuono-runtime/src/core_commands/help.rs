//! 系统帮助指令渲染：一级总菜单（`nuono帮助`）与单插件速查卡片。
//!
//! - 一级菜单按调用者权限与当前群聊/私聊准入范围严格过滤系统指令与插件目录，
//!   按插件当前生效前缀动态拼接二级帮助入口（如 `ww帮助`、`yh帮助`），
//!   并通过 `nuono-plugin` 共享的帮助卡片模板渲染成图；
//! - 支持控制台自定义深/浅皮肤、顶部横幅图与全局背景图；
//! - 若当前平台不支持发图或渲染失败，自动平滑回退为排版整洁的纯文本菜单。

use std::path::Path;
use std::time::Duration;

use nuono_app::localization::Locale;
use nuono_plugin::help::{
    HelpAppearance, HelpCard, HelpColumns, HelpIcon, HelpItem, HelpSection, HelpTheme,
    MAX_HELP_BACKDROP_BYTES, NUONO_BRAND_LOGO_SVG, NUONO_BRAND_WORDMARK_SVG,
    encode_help_card_cached, format_prefixed_trigger,
};

use super::{
    CoreCommandPermission, CoreCommands, ResolvedCoreCommand, localized, resolve_commands,
};
use crate::config::CoreCommandsConfig;
use crate::core::ServicePolicy;
use crate::core::event_kernel::RuntimeEventContext;
use crate::core::permission::{ActorPermission, PermissionLevel};
use crate::core::plugin_host::{PluginHost, PluginInfoView};
use crate::db::Database;
use crate::service::plugin_configuration::{
    ScopeTarget, is_plugin_visible_for_help, resolve_event_scope_target,
};

const MAX_PLUGIN_HELP_COMMANDS: usize = 20;

const ICON_HELP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9.5"/><path d="M9.1 9a3 3 0 0 1 5.8 1c0 2-2.9 2.6-2.9 3.8"/><path d="M12 17.2h.01"/></svg>"##;
const ICON_STATUS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M22 12h-3.5l-2.6 8-5.8-16-2.6 8H2"/></svg>"##;
const ICON_CLEAR: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 6h17"/><path d="M18.5 6v13a2 2 0 0 1-2 2h-9a2 2 0 0 1-2-2V6"/><path d="M8.5 6V4.5a1.5 1.5 0 0 1 1.5-1.5h4a1.5 1.5 0 0 1 1.5 1.5V6"/><path d="M10 10.5v6"/><path d="M14 10.5v6"/></svg>"##;
const ICON_BIND: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M10 13a5 5 0 0 0 7.54.54l2.5-2.5a5 5 0 0 0-7.07-7.07l-1.5 1.5"/><path d="M14 11a5 5 0 0 0-7.54-.54l-2.5 2.5a5 5 0 0 0 7.07 7.07l1.5-1.5"/></svg>"##;
const ICON_ACCOUNT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8" r="4.25"/><path d="M20 20.5a8 8 0 0 0-16 0"/></svg>"##;
const ICON_RESTART: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M20.5 12a8.5 8.5 0 1 1-8.5-8.5c2.4 0 4.6.96 6.2 2.55L20.5 8.3"/><path d="M20.5 3.5v4.8h-4.8"/></svg>"##;
const ICON_UPDATE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M20.5 15.5v3a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2v-3"/><path d="M7.5 10.5 12 15l4.5-4.5"/><path d="M12 15V3.5"/></svg>"##;

pub(super) async fn handle(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    query: &str,
    ctx: &RuntimeEventContext<'_>,
) {
    let locale = ctx.locale.locale;
    let scope_target = resolve_context_scope_target(commands, ctx).await;
    let query = query.trim();
    let card = if query.is_empty() {
        build_overview_card(commands, config, actor, locale, scope_target).await
    } else {
        match build_plugin_detail_card(commands, config, actor, locale, scope_target, query).await {
            Ok(card) => card,
            Err(message) => {
                ctx.send_reply_text(message, "CoreCommands").await;
                return;
            }
        }
    };
    send_card_or_text(commands, card, ctx).await;
}

async fn resolve_context_scope_target(
    commands: &CoreCommands,
    ctx: &RuntimeEventContext<'_>,
) -> ScopeTarget {
    let Some(db) = commands.database() else {
        return ScopeTarget::System;
    };
    match resolve_event_scope_target(db, ctx.domain_event.as_ref()).await {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(bot_id = ctx.bot_id, %error, "解析帮助指令会话准入目标失败，已按默认范围降级");
            ScopeTarget::System
        }
    }
}

async fn send_card_or_text(commands: &CoreCommands, card: HelpCard, ctx: &RuntimeEventContext<'_>) {
    let fallback_text = card.to_plain_text();
    let Ok(_permit) = commands.help_requests.clone().try_acquire_owned() else {
        ctx.send_reply_text(fallback_text, "CoreCommands").await;
        return;
    };
    let settings = commands.config.snapshot().await.image_output;
    let rendered = tokio::time::timeout(
        Duration::from_secs(15),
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

fn help_appearance(config: &CoreCommandsConfig) -> HelpAppearance {
    match config.help_card.effective_appearance() {
        "light" => HelpAppearance::Light,
        _ => HelpAppearance::Dark,
    }
}

pub(super) async fn load_help_card_asset(
    data_dir: &Path,
    filename: Option<&str>,
) -> Option<Vec<u8>> {
    let name = filename.map(str::trim).filter(|value| !value.is_empty())?;
    if !crate::config::is_safe_help_card_filename(name) {
        return None;
    }
    let path = crate::core::paths::help_card_assets_dir(data_dir).join(name);
    let bytes = tokio::fs::read(&path).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_HELP_BACKDROP_BYTES {
        return None;
    }
    Some(bytes)
}

async fn apply_brand_and_appearance(
    mut card: HelpCard,
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
) -> HelpCard {
    card = card
        .theme(HelpTheme::nuono())
        .appearance(help_appearance(config))
        .background_blur(config.help_card.background_blur)
        .logo(HelpIcon::svg(NUONO_BRAND_LOGO_SVG))
        .footer_logo(HelpIcon::svg(NUONO_BRAND_WORDMARK_SVG));

    if let Some(source) = &commands.status_source {
        if let Some(banner) =
            load_help_card_asset(&source.data_dir, config.help_card.banner_file.as_deref()).await
        {
            card = card.banner_bytes(banner);
        }
        if let Some(background) = load_help_card_asset(
            &source.data_dir,
            config.help_card.background_file.as_deref(),
        )
        .await
        {
            card = card.background_bytes(background);
        }
    }
    card
}

pub(super) async fn build_overview_card(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    locale: Locale,
    scope_target: ScopeTarget,
) -> HelpCard {
    let prefix = config.effective_prefix();
    let mut card = apply_brand_and_appearance(
        HelpCard::new(localized(
            locale,
            "nuono 帮助",
            "nuono Help",
            "nuono ヘルプ",
            "nuono 도움말",
        ))
        .badge(format!("v{}", env!("CARGO_PKG_VERSION"))),
        commands,
        config,
    )
    .await;

    let mut plugin_items = Vec::new();

    if let Some(source) = &commands.status_source {
        let entries =
            collect_visible_plugins(&source.host, &source.db, prefix, actor, scope_target).await;
        for entry in entries {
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
        let plugin_cols = match plugin_items.len() {
            1 => HelpColumns::Single,
            2 => HelpColumns::Double,
            _ => HelpColumns::Grid(3),
        };
        card = card.section(
            HelpSection::new(localized(
                locale,
                "已启用插件",
                "Enabled Plugins",
                "有効なプラグイン",
                "활성 플러그인",
            ))
            .subtitle(localized(
                locale,
                "发送下方指令进入对应插件菜单",
                "Send trigger below to open plugin menu",
                "下のコマンドで各プラグインメニューへ",
                "아래 명령으로 각 플러그인 메뉴 열기",
            ))
            .columns(plugin_cols)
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
                "nuono 框架内置功能",
                "Built-in nuono commands",
                "nuono 標準機能",
                "nuono 기본 기능",
            ))
            .columns(HelpColumns::Double)
            .items(core_items),
        );
    }

    card
}

pub(super) async fn build_plugin_detail_card(
    commands: &CoreCommands,
    config: &CoreCommandsConfig,
    actor: ActorPermission,
    locale: Locale,
    scope_target: ScopeTarget,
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
            || !is_plugin_visible_for_help(&source.db, &plugin.name, scope_target).await
        {
            continue;
        }
        let info = source.host.get_plugin_info(&plugin.name).await;
        if info.help.as_ref().is_some_and(|help| help.hidden) {
            continue;
        }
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
            &format!("未找到当前可用的插件「{query}」，请发送「{prefix} 帮助」查看插件目录。"),
            &format!(
                "Enabled plugin \"{query}\" was not found here. Send \"{prefix} help\" to view the plugin directory."
            ),
            &format!(
                "ここで利用可能なプラグイン「{query}」が見つかりません。「{prefix} help」で一覧を確認してください。"
            ),
            &format!(
                "현재 사용 가능한 플러그인 \"{query}\"을(를) 찾을 수 없습니다. \"{prefix} help\"로 목록을 확인하세요."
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

    let mut card = apply_brand_and_appearance(HelpCard::new(title), commands, config).await;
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
        &format!("发送「{prefix} 帮助」返回总目录"),
        &format!("Send \"{prefix} help\" to return"),
        &format!("「{prefix} help」で一覧へ戻る"),
        &format!("\"{prefix} help\"로 목록 돌아가기"),
    )))
}

struct VisiblePluginEntry {
    title: String,
    trigger: String,
    summary: Option<String>,
    category: Option<String>,
    icon: Option<HelpIcon>,
}

async fn collect_visible_plugins(
    host: &PluginHost,
    db: &Database,
    core_prefix: &str,
    actor: ActorPermission,
    scope_target: ScopeTarget,
) -> Vec<VisiblePluginEntry> {
    let mut configs = host.list_plugin_configs().await;
    configs.retain(|plugin| plugin.enabled && plugin.check_permission(actor));
    configs.sort_by(|a, b| a.name.cmp(&b.name));
    if configs.is_empty() {
        return Vec::new();
    }

    let all_commands = host.trigger_registry().get_all_commands();
    let mut entries = Vec::with_capacity(configs.len());

    for plugin in configs {
        if !is_plugin_visible_for_help(db, &plugin.name, scope_target).await {
            continue;
        }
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

        let trigger = match dedicated {
            Some(trigger) => trigger,
            None => {
                let lookup_key = primary_prefix.as_deref().unwrap_or(&plugin.name);
                format!("{core_prefix} 帮助 {lookup_key}")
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
        "account" => localized(locale, "账号管理", "Account", "アカウント管理", "계정 관리"),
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
            "查看系统指令与当前可用插件目录",
            "Show system commands and available plugins",
            "システムコマンドと利用可能なプラグイン一覧を表示",
            "시스템 명령과 사용 가능한 플러그인 목록 보기",
        ),
        "status" => localized(
            locale,
            "查看系统运行状态卡与插件统计",
            "Show nuono status card and plugin stats",
            "nuono のステータスカードとプラグイン統計を表示",
            "nuono 상태 카드 및 플러그인 통계 보기",
        ),
        "clear" => localized(
            locale,
            "清空当前会话的 AI 对话上下文（保留长期记忆）",
            "Clear AI context and summary for this chat (keeps long-term memories)",
            "現在のチャットの AI 会話コンテキストと要約をクリア（長期記憶は保持）",
            "현재 대화의 AI 컨텍스트와 요약을 비움(장기 기억 유지)",
        ),
        "bind" => localized(
            locale,
            "发起或确认跨平台账号绑定",
            "Start or confirm cross-platform account binding",
            "クロスプラットフォームのアカウント連携を開始・確認",
            "크로스 플랫폼 계정 연동 시작 또는 확인",
        ),
        "account" => localized(
            locale,
            "查看已绑定平台或安全解绑指定平台",
            "View bound platforms or safely unbind a platform",
            "連携済みプラットフォーム一覧の確認と解除",
            "연동된 플랫폼 목록 조회 및 해제",
        ),
        "restart" => localized(
            locale,
            "安全重启 nuono 服务进程",
            "Safely restart the nuono service",
            "nuono サービスを安全に再起動",
            "nuono 서비스를 안전하게 재시작",
        ),
        "update_all" => localized(
            locale,
            "检查并更新框架与已安装扩展",
            "Check and update nuono and installed extensions",
            "nuono 本体と導入済み拡張機能の更新を確認して適用",
            "nuono 본체와 설치된 확장 기능의 업데이트를 확인하고 적용",
        ),
        _ => String::new(),
    }
}
