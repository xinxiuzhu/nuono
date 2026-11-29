//! 验证纯 Rust 两段式 `Plugin`、`CommandGroup` 与 `TypedTool` 组合注册契约。

use std::sync::Arc;

use nuono_plugin::prelude::*;

#[derive(Default)]
struct DemoPlugin;

struct AppState {
    label: String,
}

async fn ping(bot: Bot, CmdState(state): CmdState<Arc<AppState>>) -> CommandResult {
    bot.send(format!("pong:{}", state.label)).await?;
    Ok(())
}

async fn mute(_bot: Bot) -> CommandResult {
    Ok(())
}

async fn unmute(_bot: Bot) -> CommandResult {
    Ok(())
}

async fn link_watch(_bot: Bot, _data: MatchData) -> CommandResult {
    Ok(())
}

#[async_trait]
impl Plugin for DemoPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("DemoPlugin", "0.1.0", "纯 Rust 组合式插件测试")
            .display_name("示例插件")
            .prefix(["demo"])
            .event_filter(PluginEventFilter::MESSAGES)
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let state = Arc::new(AppState { label: "ok".into() });
        let moderation = CommandGroup::with_state(state.clone())
            .group("群务管理")
            .permission(PermissionLevel::GroupAdmin)
            .priority(4)
            .block(false)
            .to_me(true)
            .command_with("禁言", mute, |c| c.display_name("成员禁言"))
            .command_with("解禁", unmute, |c| {
                c.permission(PermissionLevel::GroupOwner)
                    .priority(1)
                    .block(true)
                    .to_me(false)
            });

        let watchers = CommandGroup::named("监听规则")
            .priority(2)
            .to_me(true)
            .regex("^https?://", link_watch);

        let basic = CommandGroup::with_state(state)
            .group("诊断")
            .command_with("ping", ping, |c| {
                c.display_name("连通测试")
                    .aliases(["p"])
                    .priority(7)
                    .block(false)
            });

        Ok(MountedPlugin::new()
            .with_group(basic)
            .with_group(moderation)
            .with_group(watchers))
    }
}

register_plugin!(DemoPlugin);

#[test]
fn plugin_describe_builds_descriptor_and_service_policy() {
    let plugin = nuono_create_plugin();
    let desc = plugin.describe();
    assert_eq!(desc.id, "DemoPlugin");
    assert_eq!(desc.effective_display_name(), "示例插件");
    assert_eq!(desc.version, "0.1.0");
    assert_eq!(desc.effective_service_policy().prefix, vec!["demo"]);
    assert!(desc.event_filter.accepts("message"));
    assert!(!desc.event_filter.accepts("notice"));
}

#[test]
fn mounted_groups_preserve_group_defaults_and_overrides() {
    let state = Arc::new(AppState { label: "ok".into() });
    let mounted = MountedPlugin::new()
        .with_group(
            CommandGroup::with_state(state)
                .group("群务管理")
                .permission(PermissionLevel::GroupAdmin)
                .priority(4)
                .block(false)
                .to_me(true)
                .command_with("禁言", mute, |c| c.display_name("成员禁言"))
                .command_with("解禁", unmute, |c| {
                    c.permission(PermissionLevel::GroupOwner)
                        .priority(1)
                        .block(true)
                        .to_me(false)
                }),
        )
        .with_group(
            CommandGroup::named("监听规则")
                .priority(2)
                .to_me(true)
                .regex("^https?://", link_watch),
        );

    assert_eq!(mounted.commands.len(), 2);
    let mute_cmd = mounted.commands.iter().find(|c| c.name == "禁言").unwrap();
    assert_eq!(mute_cmd.display_name.as_deref(), Some("成员禁言"));
    assert_eq!(mute_cmd.group.as_deref(), Some("群务管理"));
    assert_eq!(mute_cmd.permission, PermissionLevel::GroupAdmin);
    assert_eq!(mute_cmd.priority, 4);
    assert!(!mute_cmd.block);
    assert!(mute_cmd.to_me);

    let unmute_cmd = mounted.commands.iter().find(|c| c.name == "解禁").unwrap();
    assert_eq!(unmute_cmd.permission, PermissionLevel::GroupOwner);
    assert_eq!(unmute_cmd.priority, 1);
    assert!(unmute_cmd.block);
    assert!(!unmute_cmd.to_me);

    assert_eq!(mounted.triggers.len(), 1);
    let link = &mounted.triggers[0];
    assert_eq!(link.pattern, "^https?://");
    assert_eq!(link.group.as_deref(), Some("监听规则"));
    assert_eq!(link.priority, 2);
    assert!(link.to_me);
    assert_eq!(link.trigger_type, TriggerType::Regex);
}
