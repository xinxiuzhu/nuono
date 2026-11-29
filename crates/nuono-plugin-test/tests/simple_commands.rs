use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin_test::{TestBot, TestHost, group_event};

#[derive(Default)]
struct Hello;

async fn greeting(bot: Bot) -> CommandResult {
    bot.send("你好呀！").await?;
    Ok(())
}

async fn echo(bot: Bot, data: MatchData) -> CommandResult {
    bot.send(data.args).await?;
    Ok(())
}

async fn event_reply(bot: Bot, event: EventSnapshot) -> CommandResult {
    bot.send(event.text()).await?;
    Ok(())
}

#[async_trait]
impl Plugin for Hello {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("simple-commands", "0.1.0", "精简指令示例")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(MountedPlugin::new().with_group(
            CommandGroup::new()
                .command("问候", greeting)
                .command("回声", echo)
                .command("事件", event_reply),
        ))
    }
}

#[tokio::test]
async fn short_handlers_are_registered_and_receive_only_the_requested_arguments() {
    let host = TestHost::new().unwrap();
    let mounted = Hello
        .mount(host.context("simple-commands", json!({})).unwrap())
        .await
        .unwrap();
    let test = TestBot::new().in_group(123);
    let raw = group_event(123, 456, "事件");
    test.call_command(&mounted, "问候", &raw).await.unwrap();
    test.call_command_with(
        &mounted,
        "回声",
        &Event::new(&raw),
        MatchData::new("回声".into()).with_args("小明".into()),
    )
    .await
    .unwrap();
    test.call_command(&mounted, "事件", &raw).await.unwrap();
    test.assert_sent_texts(&["你好呀！", "小明", "事件"]);
}
