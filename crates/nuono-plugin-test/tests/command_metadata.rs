use nuono_plugin::TriggerRegistry;
use nuono_plugin::prelude::*;

async fn weather(_bot: Bot) -> CommandResult {
    Ok(())
}

async fn cleanup(_bot: Bot) -> CommandResult {
    Ok(())
}

#[test]
fn metadata_reaches_the_registry_and_each_alias_keeps_permissions() {
    let commands = CommandGroup::new()
        .command_with("天气", weather, |c| {
            c.aliases(["weather", "查天气"])
                .description("查询城市天气")
                .usage("天气 北京")
                .permission(PermissionLevel::GroupAdmin)
        })
        .command_with("清理", cleanup, |c| {
            c.aliases(["clean"])
                .description("清理记录")
                .usage("清理")
                .permission(PermissionLevel::BotAdmin)
        })
        .build();

    let weather_cmd = commands.iter().find(|c| c.name == "天气").unwrap();
    assert_eq!(weather_cmd.aliases, ["weather", "查天气"]);
    assert_eq!(weather_cmd.description, "查询城市天气");
    assert_eq!(weather_cmd.usage, "天气 北京");
    let triggers = weather_cmd.to_triggers();
    assert_eq!(triggers.len(), 3);
    assert!(
        triggers
            .iter()
            .all(|t| t.required_permission == Some(PermissionLevel::GroupAdmin))
    );

    let registry = TriggerRegistry::new();
    for command in commands {
        registry.register_command(command);
    }

    let projected = registry
        .get_all_commands()
        .into_iter()
        .find(|c| c.name == "天气")
        .unwrap();
    assert_eq!(projected.description, "查询城市天气");
    assert_eq!(projected.usage, "天气 北京");
    assert_eq!(projected.aliases, ["weather", "查天气"]);
    assert_eq!(projected.permission, PermissionLevel::GroupAdmin);

    let cleanup_cmd = registry
        .get_all_commands()
        .into_iter()
        .find(|c| c.name == "清理")
        .unwrap();
    assert_eq!(cleanup_cmd.aliases, ["clean"]);
    assert_eq!(cleanup_cmd.permission, PermissionLevel::BotAdmin);
    assert_eq!(cleanup_cmd.description, "清理记录");
    assert_eq!(cleanup_cmd.usage, "清理");

    let filtered = registry.get_triggers_by_type("command");
    assert_eq!(filtered.len(), 5);
    assert!(filtered.iter().any(|trigger| trigger.pattern == "查天气"));
    assert!(filtered.iter().any(|trigger| trigger.pattern == "clean"));
}
