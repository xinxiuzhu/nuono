//! 端到端验证第三波 DX 能力：强类型提取器、直接返回值、`CommandChatScope` 路由拦截、
//! 挂载期契约诊断与 `TestEventBuilder`。

use std::sync::Arc;

use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin_test::{TestBot, TestEventBuilder, TestHost};

#[derive(Debug, Clone, ConfigSchema)]
struct DxConfig {
    /// 回复前缀
    #[config(default = "DX")]
    prefix: String,
}

#[derive(Clone)]
struct DxState {
    config: LiveConfig<DxConfig>,
}

impl HasLiveConfig<DxConfig> for DxState {
    fn live_config(&self) -> &LiveConfig<DxConfig> {
        &self.config
    }
}

#[derive(Default)]
struct DxPlugin;

async fn ping() -> &'static str {
    "pong!"
}

async fn retro(
    CmdConfig(cfg): CmdConfig<DxConfig>,
    sender: Sender,
    group: Group,
    ParsedArgs((day, count, note)): ParsedArgs<(u32, u32, Option<Rest>)>,
) -> CommandResult<String> {
    let identity = sender.require_identity()?;
    let note = note.as_deref().unwrap_or("无备注");
    Ok(format!(
        "[{}] {}({}) @群{}({}): 第{day}日+{count} ({note})",
        cfg.prefix,
        sender.display_name,
        identity.value(),
        group.id,
        group.bot_scope,
        note = note
    ))
}

async fn inspect_media(
    mentions: MentionedUsers,
    reply: Option<ReplyMessage>,
    images: InboundImages,
    files: InboundFiles,
    locale: nuono_plugin::Locale,
) -> CommandResult<String> {
    let target = mentions
        .first()
        .map(|id| id.value().as_str())
        .unwrap_or("none");
    let quoted = reply
        .as_ref()
        .and_then(|r| r.text.as_deref())
        .unwrap_or("none");
    let quoted_imgs = reply
        .as_ref()
        .map(|r| r.inbound_images().len())
        .unwrap_or(0);
    let file_ext = files.first().and_then(|f| f.extension()).unwrap_or("none");
    Ok(format!(
        "lang={}|at={target}|q={quoted}|qi={quoted_imgs}|img={}|file={file_ext}",
        locale.as_str(),
        images.len()
    ))
}

#[async_trait]
impl Plugin for DxPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("DxPlugin", "0.1.0", "DX 端到端测试插件")
            .prefix(["/"])
            .help_entry("帮助")
            .config::<DxConfig>()
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let state = Arc::new(DxState {
            config: ctx.live_config::<DxConfig>()?,
        });
        Ok(MountedPlugin::new()
            .with_group(
                CommandGroup::new()
                    .command("ping", ping)
                    .command("帮助", || async { "帮助菜单" }),
            )
            .with_group(
                CommandGroup::with_state(state)
                    .group("群务")
                    .chat_scope(CommandChatScope::GroupOnly)
                    .command("补签", retro)
                    .command("检查", inspect_media),
            ))
    }
}

#[tokio::test]
async fn dx_extractors_direct_return_and_chat_scope_work_end_to_end() {
    let host = TestHost::new().unwrap();
    let mounted = host
        .mount(&DxPlugin, json!({ "prefix": "测试" }))
        .await
        .unwrap();
    mounted.assert_healthy();

    let bot = TestBot::new().in_group(20001);

    // 1. 直接返回 &'static str 的零样板指令
    let res = mounted
        .dispatch_group(&bot, 20001, 1001, "/ping", PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(res.matched && res.is_ok());
    bot.assert_sent_texts(&["pong!"]);

    // 2. GroupOnly 指令在私聊中应被路由层直接拦截，不会触发
    bot.clear();
    let private_res = mounted
        .dispatch_private(&bot, 1001, "/补签 5 2", PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(!private_res.matched);
    bot.assert_no_actions();

    // 3. 使用 TestEventBuilder 测完整提取器链（CmdConfig + Sender(Domain) + Group + ParsedArgs）
    bot.clear();
    let ev = TestEventBuilder::group("20001", "1001", "/补签 5 2 忘记打卡")
        .sender_card("阿诺名片")
        .with_domain()
        .build();
    let res = mounted
        .dispatch_test_event(&bot, &ev, PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(res.matched && res.is_ok());
    bot.assert_last_reply_contains(
        "[测试] 阿诺名片(1001) @群20001(onebot:test-bot:10000): 第5日+2 (忘记打卡)",
    );

    // 4. 测试 @提及 + 引用消息（含图片）+ 顶层图片 + 文件附件 + Locale
    bot.clear();
    let media_ev = TestEventBuilder::group("20001", "1001", "/检查")
        .locale(nuono_plugin::Locale::Ja)
        .mention("30009")
        .image("https://example.com/a.png")
        .file("report.json", "base64://e30=")
        .reply_snapshot(ReplySnapshot {
            message_id: "m-88".into(),
            text: Some("原消息内容".into()),
            sender_id: Some("1002".into()),
            images: vec![nuono_plugin::domain::FileSource::from_wire(
                "https://example.com/quoted.png",
            )],
        })
        .build();
    let res = mounted
        .dispatch_test_event(&bot, &media_ev, PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(res.matched && res.is_ok());
    bot.assert_sent_texts(&["lang=ja|at=30009|q=原消息内容|qi=1|img=1|file=json"]);
}

#[derive(Default)]
struct BrokenRegexPlugin;

#[async_trait]
impl Plugin for BrokenRegexPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("BrokenRegexPlugin", "0.1.0", "非法正则测试插件")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(
            MountedPlugin::new().with_group(CommandGroup::new().command_with(
                "[unclosed",
                ping,
                |c| c.match_type(TriggerType::Regex),
            )),
        )
    }
}

#[derive(Default)]
struct MissingHelpPlugin;

#[async_trait]
impl Plugin for MissingHelpPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("MissingHelpPlugin", "0.1.0", "缺失帮助入口告警测试")
            .help_entry("帮助")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(MountedPlugin::new().with_group(CommandGroup::new().command("ping", ping)))
    }
}

#[tokio::test]
async fn mount_rejects_broken_regex_and_reports_help_warning() {
    let host = TestHost::new().unwrap();
    let err = host
        .mount(&BrokenRegexPlugin, json!({}))
        .await
        .expect_err("非法正则应在挂载期即刻失败并给出提示");
    let msg = err.to_string();
    assert!(msg.contains("BrokenRegexPlugin"), "unexpected: {msg}");
    assert!(msg.contains("invalid_command_regex"), "unexpected: {msg}");

    let mounted = host.mount(&MissingHelpPlugin, json!({})).await.unwrap();
    assert_eq!(mounted.diagnostics().len(), 1);
    assert_eq!(mounted.diagnostics()[0].code, "help_entry_missing_command");
    assert!(mounted.diagnostics()[0].is_warning());
}

#[derive(Default)]
struct MinimalLiveConfigPlugin;

async fn echo_with_live_config(
    CmdConfig(cfg): CmdConfig<DxConfig>,
    args: Args,
) -> CommandResult<String> {
    let repeat: usize = args.required(0, "次数")?;
    let sep = args
        .optional::<String>(1, "分隔符")?
        .unwrap_or_else(|| "-".into());
    let tail = args.rest(2);
    Ok(format!(
        "{}:{}",
        cfg.prefix,
        vec![tail.as_str(); repeat].join(&sep)
    ))
}

#[async_trait]
impl Plugin for MinimalLiveConfigPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("MinimalLiveConfigPlugin", "0.1.0", "免 AppState 极简插件")
            .config::<DxConfig>()
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(MountedPlugin::new().with_group(
            CommandGroup::with_state(ctx.live_config::<DxConfig>()?)
                .command("repeat", echo_with_live_config),
        ))
    }
}

#[tokio::test]
async fn minimal_plugin_uses_live_config_directly_and_args_helpers() {
    let host = TestHost::new().unwrap();
    let mounted = host
        .mount(&MinimalLiveConfigPlugin, json!({ "prefix": "MIN" }))
        .await
        .unwrap();
    mounted.assert_healthy();

    let bot = TestBot::new().in_private(42);
    let ok = mounted
        .dispatch_private(&bot, 42, "repeat 3 / hi nuono", PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(ok.matched && ok.is_ok());
    bot.assert_sent_texts(&["MIN:hi nuono/hi nuono/hi nuono"]);

    bot.clear();
    let bad = mounted
        .dispatch_private(&bot, 42, "repeat abc", PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(bad.matched && bad.is_ok());
    bot.assert_last_reply_contains("参数「次数」格式无效");
}
