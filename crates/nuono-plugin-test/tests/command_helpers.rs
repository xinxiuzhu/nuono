use std::sync::Arc;

use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin_test::{TestBot, TestHost, group_event, group_message};

#[derive(Default)]
struct State;

#[derive(Default)]
struct HelperPlugin;

async fn classic(bot: Bot, CmdState(_state): CmdState<Arc<State>>) -> CommandResult {
    bot.send(MessageBuilder::new().text("first").at(1).text("second"))
        .await?;
    Ok(())
}

async fn native(
    bot: Bot,
    event: EventSnapshot,
    CmdState(_state): CmdState<Arc<State>>,
) -> CommandResult {
    bot.send(event.raw["user_id"].as_str().unwrap_or("numeric"))
        .await?;
    Ok(())
}

async fn scoped(
    bot: Bot,
    event: EventSnapshot,
    data: MatchData,
    CmdState(_state): CmdState<Arc<State>>,
) -> CommandResult {
    let actor = event.domain.as_ref().unwrap().actor.as_ref().unwrap();
    bot.send(format!(
        "{}:{}:{}",
        actor.namespace().unwrap(),
        actor.value(),
        data.args
    ))
    .await?;
    Ok(())
}

#[async_trait]
impl Plugin for HelperPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("HelperPlugin", "0.1.0", "helper test")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let state = Arc::new(State);
        let group = CommandGroup::with_state(state)
            .command("helper-classic", classic)
            .command("helper-native", native)
            .command("helper-scoped", scoped);
        Ok(MountedPlugin::new().with_group(group))
    }
}

#[tokio::test]
async fn helpers_use_registered_handlers_and_keep_string_identity() {
    let host = TestHost::new().unwrap();
    let mounted = HelperPlugin
        .mount(host.context("HelperPlugin", json!({})).unwrap())
        .await
        .unwrap();
    let test = TestBot::new().in_group(123);
    test.call_command(
        &mounted,
        "helper-classic",
        &group_message(123, 456, "helper-classic"),
    )
    .await
    .unwrap();
    let mut event = group_event(123, 456, "helper-native");
    event["user_id"] = json!("18446744073709551615");
    test.call_command(&mounted, "helper-native", &event)
        .await
        .unwrap();
    test.assert_sent_texts(&["firstsecond", "18446744073709551615"]);
    test.clear();
    assert!(
        test.call_command(&mounted, "missing", &event)
            .await
            .is_err()
    );
    assert!(
        test.call_command(&mounted, "missing", &group_message(123, 456, "missing"))
            .await
            .is_err()
    );
    test.assert_no_actions();
}

#[tokio::test]
async fn explicit_call_keeps_domain_namespace_and_matching_arguments() {
    use nuono_plugin::domain::{BotIdentity, IdentityKind, IdentityRef, IdentityScheme, Platform};
    let identity = |kind, value| {
        IdentityRef::new(
            Platform::Feishu,
            kind,
            IdentityScheme::OpenId,
            value,
            Some("test-app"),
        )
        .unwrap()
    };
    let bot = BotIdentity::new("test-instance", identity(IdentityKind::Bot, "bot"), None).unwrap();
    let domain = nuono_plugin_test::native_private_event(
        bot,
        identity(IdentityKind::User, "opaque-user"),
        "helper-scoped arbitrary raw text",
    )
    .unwrap();
    let event = Event::with_domain(&domain.raw, Some(&domain));
    assert_eq!(
        event.message_target().unwrap().route.instance_id,
        "test-instance"
    );
    let host = TestHost::new().unwrap();
    let mounted = HelperPlugin
        .mount(host.context("HelperPlugin", json!({})).unwrap())
        .await
        .unwrap();
    let test = TestBot::new().in_private(1);
    test.call_command_with(
        &mounted,
        "helper-scoped",
        &event,
        MatchData::default().with_args("explicit args".into()),
    )
    .await
    .unwrap();
    test.assert_sent_texts(&["test-app:opaque-user:explicit args"]);
}

#[test]
fn native_event_rejects_mismatched_platforms() {
    use nuono_plugin::domain::{BotIdentity, IdentityKind, IdentityRef, IdentityScheme, Platform};
    let bot = BotIdentity::new(
        "test",
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::Bot,
            IdentityScheme::Numeric,
            "1",
            None::<String>,
        )
        .unwrap(),
        None,
    )
    .unwrap();
    let user = IdentityRef::new(
        Platform::Telegram,
        IdentityKind::User,
        IdentityScheme::Numeric,
        "2",
        None::<String>,
    )
    .unwrap();
    assert!(nuono_plugin_test::native_private_event(bot, user, "hi").is_err());
}
