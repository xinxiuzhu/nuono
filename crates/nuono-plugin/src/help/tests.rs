use super::*;

struct DummyHandler;

#[async_trait]
impl CommandHandler for DummyHandler {
    async fn handle(&self, _: &Bot, _: &Event<'_>, _: MatchData) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn format_prefixed_trigger_joins_cjk_directly_and_separates_ascii_words() {
    assert_eq!(format_prefixed_trigger(Some("ww"), "帮助"), "ww帮助");
    assert_eq!(format_prefixed_trigger(Some("yh"), "帮助"), "yh帮助");
    assert_eq!(format_prefixed_trigger(Some("今日"), "帮助"), "今日帮助");
    assert_eq!(format_prefixed_trigger(Some("ww"), "help"), "ww help");
    assert_eq!(format_prefixed_trigger(Some("/"), "help"), "/help");
    assert_eq!(format_prefixed_trigger(None, "帮助"), "帮助");
    assert_eq!(format_prefixed_trigger(Some("  "), "帮助"), "帮助");
}

#[test]
fn plugin_help_validates_lengths_control_chars_and_icons() {
    let valid = PluginHelp::new("帮助")
        .summary("角色面板与抽卡分析")
        .category("游戏")
        .icon(HelpIcon::svg(
            b"<svg viewBox='0 0 24 24'><circle cx='12' cy='12' r='8'/></svg>",
        ));
    assert!(valid.validate().is_ok());
    assert!(PluginHelp::hidden().validate().is_ok());

    assert!(PluginHelp::new("  ").validate().is_err());
    assert!(PluginHelp::new("帮\n助").validate().is_err());
    assert!(
        PluginHelp::new("x".repeat(MAX_HELP_ENTRY_CHARS + 1))
            .validate()
            .is_err()
    );
    assert!(
        PluginHelp::new("帮助")
            .summary("字".repeat(MAX_HELP_SUMMARY_CHARS + 1))
            .validate()
            .is_err()
    );
    assert!(
        PluginHelp::new("帮助")
            .category("类".repeat(MAX_HELP_CATEGORY_CHARS + 1))
            .validate()
            .is_err()
    );
    assert!(
        PluginHelp::new("帮助")
            .icon(HelpIcon::svg(b""))
            .validate()
            .is_err()
    );
    assert!(
        PluginHelp::new("帮助")
            .icon(HelpIcon::image_bytes(vec![0u8; MAX_HELP_ICON_BYTES + 1]))
            .validate()
            .is_err()
    );
}

#[test]
fn from_commands_groups_filters_permissions_resolves_icons_and_rewrites_prefix() {
    let h = Arc::new(DummyHandler);
    let commands = vec![
        Command::new("面板", h.clone())
            .group("角色查询")
            .display_name("角色面板")
            .usage("面板 <角色>")
            .description("查询声骸评分")
            .icon("panel")
            .help_tag("常用"),
        Command::new("重载资源", h.clone())
            .group("运维")
            .description("仅管理员可用")
            .permission(PermissionLevel::BotAdmin),
        Command::new("隐藏调试", h)
            .group("角色查询")
            .hide_from_help(),
    ];

    let icons = HelpIconSet::new().svg(
        "panel",
        b"<svg viewBox='0 0 24 24'><circle cx='12' cy='12' r='8'/></svg>",
    );
    let member_card = HelpCard::from_commands(
        "鸣潮助手",
        &commands,
        &CommandHelpOptions::new()
            .prefix("mc")
            .actor(ActorPermission::everyone())
            .icons(icons.clone()),
    );
    assert_eq!(member_card.sections.len(), 1);
    assert_eq!(member_card.sections[0].title, "角色查询");
    assert_eq!(member_card.sections[0].items.len(), 1);
    let item = &member_card.sections[0].items[0];
    assert_eq!(item.trigger, "mc面板 <角色>");
    assert_eq!(item.tag.as_deref(), Some("常用"));
    assert!(item.icon.is_some());

    let admin_card = HelpCard::from_commands(
        "鸣潮助手",
        &commands,
        &CommandHelpOptions::new()
            .prefix("mc")
            .actor(ActorPermission::Allowed(PermissionLevel::BotAdmin))
            .icons(icons),
    );
    assert_eq!(admin_card.sections.len(), 2);
    assert_eq!(
        admin_card.sections[1].items[0].tag.as_deref(),
        Some("管理员")
    );

    // 指纹随前缀与权限变化立即区分。
    let settings = ImageOutputSettings::default();
    assert_ne!(
        member_card.content_fingerprint(&settings),
        admin_card.content_fingerprint(&settings)
    );
}

#[test]
fn icon_set_scans_directory_and_prefers_svg_over_raster() {
    let dir = std::env::temp_dir().join(format!("nuono-iconset-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("抽卡.svg"),
        b"<svg viewBox='0 0 24 24'><rect width='20' height='20'/></svg>",
    )
    .unwrap();
    std::fs::write(dir.join("抽卡.png"), b"fake-png").unwrap();
    std::fs::write(dir.join("面板.png"), b"fake-panel").unwrap();

    let set = HelpIconSet::from_dir(&dir).unwrap();
    assert_eq!(set.len(), 2);
    assert!(set.resolve(None, Some("抽卡"), "gacha").is_some());
    assert!(set.resolve(None, None, "面板").is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_card_plain_text_renders_sections_triggers_and_notes() {
    let card = HelpCard::new("Nuono 帮助")
        .subtitle("发送对应指令查看详情")
        .badge("v0.0.16")
        .section(
            HelpSection::new("插件功能").item(
                HelpItem::new("ww帮助", "鸣潮助手")
                    .description("角色面板与抽卡记录")
                    .tag("游戏"),
            ),
        )
        .note("发送「nuono 帮助 <插件名>」可速查指令");

    let text = card.to_plain_text();
    assert!(text.contains("Nuono 帮助 (v0.0.16)"));
    assert!(text.contains("【插件功能】"));
    assert!(text.contains("· [游戏] 鸣潮助手：ww帮助 — 角色面板与抽卡记录"));
    assert!(text.contains("提示：发送「nuono 帮助 <插件名>」可速查指令"));
}
