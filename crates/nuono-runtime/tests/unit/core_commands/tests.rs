use super::*;
use crate::config::NuonoConfig;
use crate::core::event_kernel::RuntimeActionSink;
use nuono_app::permission::{PermissionSettings, PermissionStore};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct TestPermissions {
    fail: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl PermissionStore for TestPermissions {
    async fn permission_settings(&self) -> std::result::Result<PermissionSettings, String> {
        if self.fail.load(Ordering::Relaxed) {
            return Err("permission store unavailable".into());
        }
        Ok(PermissionSettings {
            banned_users: Some(json!(["banned"])),
        })
    }

    async fn bound_account_role(
        &self,
        _platform: Option<&str>,
        _namespace: Option<&str>,
        user_id: &str,
    ) -> std::result::Result<Option<nuono_app::auth::Role>, String> {
        Ok(match user_id {
            "master" | "9999" | "opaque-private-user" => Some(nuono_app::auth::Role::Owner),
            "superuser" => Some(nuono_app::auth::Role::Admin),
            _ => None,
        })
    }
}

#[derive(Default)]
struct Replies(Mutex<Vec<Value>>);

#[async_trait::async_trait]
impl RuntimeActionSink for Replies {
    async fn send_action(&self, action: Value) -> Result<()> {
        self.0.lock().unwrap().push(action);
        Ok(())
    }
}

fn sink_transport(
    platform: &str,
    instance_id: &str,
    bot_id: &str,
    sink: Arc<dyn RuntimeActionSink>,
) -> Arc<dyn crate::core::transport::ActionTransport> {
    let route = crate::core::RuntimeBotRoute::new(platform, instance_id, bot_id);
    Arc::new(crate::core::runtime_transport::SinkTransport::new(&route, 0, sink).unwrap())
}

impl Replies {
    fn extract_text(item: &Value) -> String {
        let message = &item["params"]["message"];
        if let Some(text) = message.as_str() {
            return text.to_owned();
        }
        message
            .as_array()
            .map(|segments| {
                segments
                    .iter()
                    .filter(|seg| seg["type"] == "text")
                    .filter_map(|seg| seg["data"]["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default()
    }

    fn all_texts(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(Self::extract_text)
            .collect()
    }

    fn last_text(&self) -> String {
        let replies = self.0.lock().unwrap();
        Self::extract_text(replies.last().unwrap())
    }

    fn last_image(&self) -> nuono_canvas::Image {
        let replies = self.0.lock().unwrap();
        let last = replies.last().unwrap();
        let image_seg = last["params"]["message"]
            .as_array()
            .unwrap()
            .iter()
            .find(|seg| seg["type"] == "image")
            .expect("回复应包含图片消息段");
        let source = image_seg["data"]["file"].as_str().unwrap();
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(source.strip_prefix("base64://").unwrap())
            .unwrap();
        nuono_canvas::Image::decode(&bytes).unwrap()
    }
}

#[derive(Default)]
struct TestRestart {
    calls: AtomicUsize,
    fail: AtomicBool,
    fail_commit: AtomicBool,
    will_prebuild: AtomicBool,
    targets: Mutex<Vec<Option<RestartReplyTarget>>>,
}

#[async_trait::async_trait]
impl RestartService for TestRestart {
    async fn prepare_restart(
        &self,
        _: &str,
        reply: Option<RestartReplyTarget>,
    ) -> std::result::Result<PreparedRestart, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.targets.lock().unwrap().push(reply);
        if self.fail.load(Ordering::Relaxed) {
            Err("源码构建进行中".into())
        } else {
            let fail = self.fail_commit.load(Ordering::Relaxed);
            let prebuild = self.will_prebuild.load(Ordering::Relaxed);
            Ok(PreparedRestart::new_with_prebuild(
                prebuild,
                move || async move {
                    if fail {
                        Err("保存重启完成通知失败".into())
                    } else {
                        Ok(())
                    }
                },
            ))
        }
    }
}

struct Fixture {
    commands: CoreCommands,
    config: Arc<ConfigManager>,
    permission_failure: Arc<AtomicBool>,
    restart: Arc<TestRestart>,
    replies: Arc<Replies>,
}

impl Fixture {
    fn new() -> Self {
        let config = Arc::new(ConfigManager::for_test(
            NuonoConfig::default(),
            "unused-core-command-test.toml".into(),
        ));
        let permission_failure = Arc::new(AtomicBool::new(false));
        let permissions = Arc::new(PermissionManager::new(TestPermissions {
            fail: permission_failure.clone(),
        }));
        let commands = CoreCommands::new(config.clone(), permissions, SystemMonitor::new());
        let restart = Arc::new(TestRestart::default());
        commands.set_restart_service(restart.clone());
        Self {
            commands,
            config,
            permission_failure,
            restart,
            replies: Arc::new(Replies::default()),
        }
    }

    fn context(&self, user: &str, text: &str) -> RuntimeEventContext {
        RuntimeEventContext {
            locale: nuono_app::localization::LocaleContext::default(),
            bot_id: 1,
            event: json!({
                "post_type": "message",
                "message_type": "group",
                "raw_message": text,
                "user_id": user,
                "group_id": "oc_group",
                "message_id": "message-string-id",
                "sender": {"role": "member"}
            }),
            action_transport: Some(sink_transport("onebot", "1", "1", self.replies.clone())),
            domain_event: None,
            resolved_user_id: None,
            resolved_identity_id: None,
            web_chat_account_id: None,
            blocked: false,
            is_message: true,
            is_notice: false,
            service_only: false,
            quote_reply: true,
            command_quote_reply: true,
            markdown_reply: false,
            reply_attempts: AtomicUsize::new(0),
            reply_ok: AtomicUsize::new(0),
            cached_message_route: None,
            cached_actor_permission: None,
            resolved_group_id: None,
        }
    }
}

#[tokio::test]
async fn normalized_text_controls_dispatch_and_reply_keeps_string_identity() {
    let fixture = Fixture::new();
    let mut unrelated = fixture.context("master", "普通消息");
    fixture.commands.handle(&mut unrelated).await.unwrap();
    assert!(!unrelated.blocked);
    assert!(fixture.replies.0.lock().unwrap().is_empty());
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 0);

    // `nuono 状态` 默认仅限管理员，普通成员被拦截；管理员正常返回状态图。
    let mut denied_status = fixture.context("member", "  nuono状态\n");
    fixture.commands.handle(&mut denied_status).await.unwrap();
    assert!(denied_status.blocked);
    assert!(fixture.replies.last_text().contains("仅限机器人管理员"));
    fixture.replies.0.lock().unwrap().clear();

    let mut status = fixture.context("master", "  nuono状态\n");
    fixture.commands.handle(&mut status).await.unwrap();
    assert!(status.blocked);
    let replies = fixture.replies.0.lock().unwrap();
    let image_seg = replies[0]["params"]["message"]
        .as_array()
        .unwrap()
        .iter()
        .find(|seg| seg["type"] == "image")
        .expect("应返回图片段");
    let source = image_seg["data"]["file"].as_str().unwrap();
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(source.strip_prefix("base64://").unwrap())
        .unwrap();
    let image = nuono_canvas::Image::decode(&bytes).unwrap();
    assert_eq!(image.width(), 1720);
    assert!(image.height() > 1300);
    assert_eq!(replies[0]["params"]["group_id"], "oc_group");
    assert_eq!(replies[0]["params"]["message_id"], "message-string-id");
    assert_eq!(status.reply_ok.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn casual_chat_and_removed_language_commands_are_not_intercepted() {
    let fixture = Fixture::new();
    for text in [
        "nuono",
        "nuono今天怎么这么慢",
        "nuono未知",
        "nuono重启现在",
        "nuono重启 extra",
        "nuono帮助看看",
        "nuono语言",
        "nuono语言 en",
        "nuono群语言",
        "nuono group language en",
        "请发送nuono重启",
    ] {
        assert!(!is_core_command(text), "unexpected claim: {text}");
        let mut ctx = fixture.context("master", text);
        fixture.commands.handle(&mut ctx).await.unwrap();
        assert!(!ctx.blocked, "unexpected block: {text}");
    }
    assert!(fixture.replies.0.lock().unwrap().is_empty());
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn custom_prefix_aliases_and_permission_floor_work() {
    let fixture = Fixture::new();
    let mut config = fixture.config.get().await;
    config.core_commands = CoreCommandsConfig {
        prefix: "小助手".into(),
        policies: vec![
            CoreCommandPolicy {
                id: "help".into(),
                enabled: true,
                permission: Some(CoreCommandPermission::Everyone),
                aliases: vec!["菜单".into()],
            },
            CoreCommandPolicy {
                id: "status".into(),
                enabled: true,
                permission: Some(CoreCommandPermission::BotAdmin),
                aliases: vec!["/status".into()],
            },
            CoreCommandPolicy {
                id: "restart".into(),
                enabled: true,
                permission: Some(CoreCommandPermission::BotAdmin),
                aliases: vec![],
            },
        ],
        help_card: Default::default(),
    };
    fixture.config.replace_runtime(config).await.unwrap();

    // 旧前缀不再生效，不拦截消息。
    let mut old_prefix = fixture.context("member", "nuono帮助");
    fixture.commands.handle(&mut old_prefix).await.unwrap();
    assert!(!old_prefix.blocked);

    // 新前缀 + 中文/英文/自定义别名均可正常命中并生成帮助图片卡。
    for trigger in ["小助手 帮助", "小助手帮助", "/小助手 help", "菜单"] {
        let mut ctx = fixture.context("member", trigger);
        fixture.commands.handle(&mut ctx).await.unwrap();
        assert!(ctx.blocked, "expected match for {trigger}");
        let image = fixture.replies.last_image();
        assert_eq!(image.width(), 1720);
        assert!(image.height() > 400);
    }
    let snapshot = fixture.config.snapshot().await;
    let member_card = help::build_overview_card(
        &fixture.commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await;
    let member_text = member_card.to_plain_text();
    assert!(member_text.contains("小助手 帮助"), "{member_text}");
    assert!(member_text.contains("菜单"), "{member_text}");
    assert!(!member_text.contains("小助手 状态"), "{member_text}");
    assert!(!member_text.contains("小助手 重启"), "{member_text}");

    // 上调 status 权限为 BotAdmin 后，普通成员被拦截。
    let mut denied_status = fixture.context("member", "/status");
    fixture.commands.handle(&mut denied_status).await.unwrap();
    assert!(denied_status.blocked);
    assert!(fixture.replies.last_text().contains("仅限机器人管理员"));

    // 重启与运行状态权限均不可低于 BotAdmin 安全下限。
    for key in ["restart", "status"] {
        let invalid = CoreCommandsConfig {
            prefix: "nuono".into(),
            policies: vec![CoreCommandPolicy {
                id: key.into(),
                enabled: true,
                permission: Some(CoreCommandPermission::Everyone),
                aliases: vec![],
            }],
            help_card: Default::default(),
        };
        assert!(
            invalid.validate().is_err(),
            "{key} 权限不应允许低于 BotAdmin"
        );
    }
}

#[test]
fn unified_bind_and_account_commands_claim_prefixed_triggers_without_touching_ordinary_text() {
    let token = "0123456789abcdef0123456789abcdef";
    for command in [
        "nuono 绑定",
        "nuono绑定",
        "/nuono 绑定 ABCD2345",
        "nuono 绑定 确认 K7M9P2",
        "nuono 绑定 取消",
        &format!(" nuono 绑定 {token}\n"),
        "nuono 账号",
        "nuono 账号 解绑 2",
    ] {
        assert!(is_core_command(command), "expected core command: {command}");
    }
    for text in [
        "绑定",
        "绑定 小明",
        "绑定 012345",
        &format!("绑定 {token}"),
        "账号 123",
        "请绑定 0123456789abcdef0123456789abcdef",
    ] {
        assert!(!is_core_command(text), "ordinary text was reserved: {text}");
    }
}

#[tokio::test]
async fn restart_allows_master_and_superuser_but_not_members_or_banned() {
    let fixture = Fixture::new();
    for (user, expected) in [
        ("member", "仅限机器人管理员及以上"),
        ("banned", "当前账号无权使用"),
    ] {
        let mut ctx = fixture.context(user, "nuono重启");
        ctx.event["sender"]["role"] = json!("owner");
        fixture.commands.handle(&mut ctx).await.unwrap();
        assert!(ctx.blocked);
        let reply = fixture.replies.last_text();
        assert!(reply.contains(expected), "{user}: {reply}");
    }
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 0);

    for user in ["master", "superuser"] {
        let mut ctx = fixture.context(user, "nuono重启");
        fixture.commands.handle(&mut ctx).await.unwrap();
        assert!(ctx.blocked);
        assert_eq!(fixture.replies.last_text(), "已安排 Nuono 重启。");
    }
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 2);

    // 当服务端检测到源码变更并启用后台预编译时，应明确告知用户期间服务保持在线。
    fixture.restart.will_prebuild.store(true, Ordering::Relaxed);
    let mut ctx = fixture.context("master", "nuono重启");
    fixture.commands.handle(&mut ctx).await.unwrap();
    assert!(ctx.blocked);
    assert!(fixture.replies.last_text().contains("后台预编译"));
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 3);
    fixture
        .restart
        .will_prebuild
        .store(false, Ordering::Relaxed);
}

#[tokio::test]
async fn disabled_command_uses_latest_snapshot_and_never_calls_handler() {
    let fixture = Fixture::new();
    let mut config = fixture.config.get().await;
    config.core_commands.policies = vec![CoreCommandPolicy {
        id: "restart".into(),
        enabled: false,
        permission: Some(CoreCommandPermission::BotAdmin),
        aliases: vec!["紧急重启".into()],
    }];
    fixture.config.replace_runtime(config).await.unwrap();

    // 显式系统前缀触发禁用指令：拦截并提示已禁用。
    let mut ctx = fixture.context("master", "nuono重启");
    fixture.commands.handle(&mut ctx).await.unwrap();
    assert!(ctx.blocked);
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 0);
    assert_eq!(fixture.replies.last_text(), "nuono 重启 已禁用。");

    // 禁用指令的自定义别名不再劫持消息，留给插件或普通聊天处理。
    let mut alias_ctx = fixture.context("master", "紧急重启");
    fixture.commands.handle(&mut alias_ctx).await.unwrap();
    assert!(!alias_ctx.blocked);

    let mut help_ctx = fixture.context("master", "nuono帮助");
    fixture.commands.handle(&mut help_ctx).await.unwrap();
    assert_eq!(fixture.replies.last_image().width(), 1720);
    let snapshot = fixture.config.snapshot().await;
    let master_card = help::build_overview_card(
        &fixture.commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::Allowed(PermissionLevel::BotOwner),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await;
    assert!(!master_card.to_plain_text().contains("nuono 重启"));

    let mut config = fixture.config.get().await;
    config.core_commands.policies.clear();
    fixture.config.replace_runtime(config).await.unwrap();
    let mut ctx = fixture.context("master", "nuono重启");
    fixture.commands.handle(&mut ctx).await.unwrap();
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn permission_and_restart_failures_remain_consumed() {
    let fixture = Fixture::new();
    fixture.permission_failure.store(true, Ordering::Relaxed);
    let mut denied = fixture.context("master", "nuono重启");
    assert!(fixture.commands.handle(&mut denied).await.is_err());
    assert!(denied.blocked);
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 0);
    assert!(fixture.replies.last_text().contains("无法验证权限"));

    fixture.permission_failure.store(false, Ordering::Relaxed);
    fixture.restart.fail.store(true, Ordering::Relaxed);
    let mut failed = fixture.context("master", "nuono重启");
    assert!(fixture.commands.handle(&mut failed).await.is_err());
    assert!(failed.blocked);
    assert_eq!(fixture.restart.calls.load(Ordering::Relaxed), 1);
    assert!(fixture.replies.last_text().contains("源码构建进行中"));
    assert!(!fixture.replies.last_text().contains("已安排"));
}

#[tokio::test]
async fn completion_target_preserves_native_route_and_channel_and_commit_failure_is_reported() {
    use crate::domain::{
        BotIdentity, ConversationRef, DomainEvent, DomainEventKind, DomainMessage, IdentityKind,
        IdentityRef, IdentityScheme, MessageSegment, Platform,
    };
    let fixture = Fixture::new();
    let identity = |kind, scheme, value: &str| {
        IdentityRef::new(Platform::Discord, kind, scheme, value, None::<String>).unwrap()
    };
    let bot = BotIdentity::new(
        "exact-instance",
        identity(
            IdentityKind::Bot,
            IdentityScheme::Native,
            "12345678901234567890",
        ),
        None,
    )
    .unwrap();
    let conversation = ConversationRef::channel(
        identity(
            IdentityKind::Channel,
            IdentityScheme::Snowflake,
            "12345678901234567891",
        ),
        Some(identity(
            IdentityKind::Organization,
            IdentityScheme::Snowflake,
            "12345678901234567892",
        )),
    )
    .unwrap();
    let actor = identity(IdentityKind::User, IdentityScheme::Native, "master");
    let mut ctx = fixture.context("master", "nuono重启");
    let route =
        crate::core::RuntimeBotRoute::new("discord", "exact-instance", "12345678901234567890");
    ctx.event["route"] = json!(route);
    ctx.action_transport = Some(sink_transport(
        "discord",
        "exact-instance",
        "12345678901234567890",
        fixture.replies.clone(),
    ));
    ctx.domain_event = Some(
        DomainEvent::new(
            "event",
            chrono::Utc::now(),
            chrono::Utc::now(),
            bot.clone(),
            Some(actor.clone()),
            Some(conversation.clone()),
            DomainEventKind::Message(
                DomainMessage::new(
                    "message",
                    vec![MessageSegment::text("nuono重启")],
                    actor,
                    Value::Null,
                )
                .unwrap(),
            ),
            Value::Null,
        )
        .unwrap(),
    );
    fixture.commands.handle(&mut ctx).await.unwrap();
    let reply = fixture.restart.targets.lock().unwrap()[0].clone().unwrap();
    assert_eq!(reply.route, route);
    assert_eq!(reply.bot, bot);
    assert_eq!(reply.conversation, conversation);

    ctx.event["route"]["instance_id"] = json!("wrong-instance");
    ctx.blocked = false;
    fixture.restart.fail_commit.store(true, Ordering::Relaxed);
    assert!(fixture.commands.handle(&mut ctx).await.is_err());
    assert!(fixture.replies.last_text().contains("重启未执行"));
    assert!(fixture.restart.targets.lock().unwrap()[1].is_none());
}

struct GatedReply {
    entered: Arc<tokio::sync::Notify>,
    released: Arc<tokio::sync::Notify>,
    completed: Arc<AtomicBool>,
    fail: bool,
}

#[async_trait::async_trait]
impl RuntimeActionSink for GatedReply {
    async fn send_action(&self, _: Value) -> Result<()> {
        self.entered.notify_one();
        if self.fail {
            return Err(NuonoError::Internal("transport unavailable".into()));
        }
        self.released.notified().await;
        self.completed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct ObservedRestart {
    commits: Arc<AtomicUsize>,
    reply_completed: Arc<AtomicBool>,
    committed_after_reply: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl RestartService for ObservedRestart {
    async fn prepare_restart(
        &self,
        _: &str,
        _: Option<RestartReplyTarget>,
    ) -> std::result::Result<PreparedRestart, String> {
        let commits = self.commits.clone();
        let reply_completed = self.reply_completed.clone();
        let committed_after_reply = self.committed_after_reply.clone();
        Ok(PreparedRestart::new(move || async move {
            committed_after_reply.store(reply_completed.load(Ordering::SeqCst), Ordering::SeqCst);
            commits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }))
    }
}

fn observed_restart(fixture: &Fixture, fail: bool) -> (Arc<ObservedRestart>, Arc<GatedReply>) {
    let reply = Arc::new(GatedReply {
        entered: Arc::new(tokio::sync::Notify::new()),
        released: Arc::new(tokio::sync::Notify::new()),
        completed: Arc::new(AtomicBool::new(false)),
        fail,
    });
    let service = Arc::new(ObservedRestart {
        commits: Arc::new(AtomicUsize::new(0)),
        reply_completed: reply.completed.clone(),
        committed_after_reply: Arc::new(AtomicBool::new(false)),
    });
    fixture.commands.set_restart_service(service.clone());
    (service, reply)
}

#[tokio::test]
async fn restart_waits_for_acknowledgement_and_cancelled_handler_does_not_commit() {
    for cancel in [false, true] {
        let fixture = Fixture::new();
        let (service, reply) = observed_restart(&fixture, false);
        let mut ctx = fixture.context("master", "nuono重启");
        ctx.action_transport = Some(sink_transport("onebot", "1", "1", reply.clone()));
        let mut handling = Box::pin(fixture.commands.handle(&mut ctx));
        tokio::select! {
            _ = reply.entered.notified() => {},
            result = &mut handling => panic!("handler finished before the reply: {result:?}"),
        }
        assert_eq!(service.commits.load(Ordering::SeqCst), 0);
        if cancel {
            drop(handling);
            reply.released.notify_one();
            assert_eq!(service.commits.load(Ordering::SeqCst), 0);
        } else {
            reply.released.notify_one();
            handling.await.unwrap();
            assert_eq!(service.commits.load(Ordering::SeqCst), 1);
            assert!(service.committed_after_reply.load(Ordering::SeqCst));
        }
    }
}

#[tokio::test]
async fn failed_or_stuck_acknowledgement_cannot_prevent_an_accepted_restart() {
    for fail in [true, false] {
        let fixture = Fixture::new();
        let (service, reply) = observed_restart(&fixture, fail);
        let mut ctx = fixture.context("master", "nuono重启");
        ctx.action_transport = Some(sink_transport("onebot", "1", "1", reply));
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.commands.handle(&mut ctx),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(service.commits.load(Ordering::SeqCst), 1);
        assert!(!service.committed_after_reply.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn failed_persistence_does_not_publish_a_disabled_snapshot() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .commands
            .set_enabled("restart", false)
            .await
            .is_err()
    );
    let (_, resolved) = fixture.commands.resolved().await;
    assert!(
        resolved
            .iter()
            .find(|item| item.definition.key == "restart")
            .unwrap()
            .enabled
    );
    assert!(matches!(
        fixture.commands.set_enabled("unknown", false).await,
        Err(NuonoError::Validation(_))
    ));
}

#[test]
fn status_does_not_report_unavailable_metrics_as_zero() {
    assert!(status::render(&Default::default()).contains("采集中"));
    let status = crate::core::system_monitor::SystemStatus {
        cpu_percent: 12.5,
        total_memory_mb: 4096,
        used_memory_mb: 1024,
        process_memory_mb: 64,
        process_physical_memory_mb: None,
        timestamp_secs: 1,
    };
    let rendered = status::render(&status);
    assert!(rendered.contains("CPU：12.5%"));
    assert!(rendered.contains("1024 / 4096 MiB"));
    assert!(rendered.contains("进程内存：64 MiB"));
}

#[tokio::test]
async fn status_image_uses_current_jpeg_policy_and_preserves_private_identity() {
    let fixture = Fixture::new();
    let mut config = fixture.config.get().await;
    config.image_output.format = nuono_app::image_output::ImageOutputFormat::Jpeg;
    config.image_output.jpeg_quality = 70;
    fixture.config.replace_runtime(config).await.unwrap();
    let mut ctx = fixture.context("opaque-private-user", "nuono状态");
    ctx.event["message_type"] = json!("private");
    fixture.commands.handle(&mut ctx).await.unwrap();
    let replies = fixture.replies.0.lock().unwrap();
    assert_eq!(replies[0]["params"]["user_id"], "opaque-private-user");
    let image_seg = replies[0]["params"]["message"]
        .as_array()
        .unwrap()
        .iter()
        .find(|seg| seg["type"] == "image")
        .expect("应返回图片段");
    let source = image_seg["data"]["file"].as_str().unwrap();
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(source.strip_prefix("base64://").unwrap())
        .unwrap();
    assert_eq!(
        nuono_canvas::detect_format(&bytes),
        Some(nuono_canvas::ImageFormat::Jpeg)
    );
    assert!(ctx.blocked);
    assert_eq!(ctx.reply_ok.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn status_image_failure_falls_back_to_text_and_keeps_message_consumed() {
    #[derive(Default)]
    struct RejectImages(Mutex<Vec<Value>>);
    #[async_trait::async_trait]
    impl RuntimeActionSink for RejectImages {
        async fn send_action(&self, action: Value) -> Result<()> {
            if action["params"]["message"]
                .as_array()
                .is_some_and(|segments| segments.iter().any(|seg| seg["type"] == "image"))
            {
                return Err(NuonoError::Platform("fixture rejects images".into()));
            }
            self.0.lock().unwrap().push(action);
            Ok(())
        }
    }
    let fixture = Fixture::new();
    let sink = Arc::new(RejectImages::default());
    let mut ctx = fixture.context("master", "nuono状态");
    ctx.action_transport = Some(sink_transport("onebot", "1", "1", sink.clone()));
    fixture.commands.handle(&mut ctx).await.unwrap();
    let replies = sink.0.lock().unwrap();
    let text = replies[0]["params"]["message"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|seg| seg["type"] == "text")
        .filter_map(|seg| seg["data"]["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    assert!(text.starts_with("nuono 运行状态"));
    assert!(text.contains("回退文字"));
    assert!(ctx.blocked);
    assert_eq!(ctx.reply_attempts.load(Ordering::Relaxed), 2);
    assert_eq!(ctx.reply_ok.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn update_all_requires_bot_admin_matches_triggers_and_reports_progress() {
    #[derive(Default)]
    struct TestUpdateAll {
        calls: AtomicUsize,
        fail: AtomicBool,
        follow_up: Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl UpdateAllService for TestUpdateAll {
        async fn start_update_all(
            &self,
            reporter: UpdateProgressReporter,
            _restart_reply: Option<RestartReplyTarget>,
        ) -> std::result::Result<String, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail.load(Ordering::Relaxed) {
                return Err("已有源码构建正在运行".into());
            }
            let follow_up = self.follow_up.lock().unwrap().clone();
            if let Some(text) = follow_up {
                reporter.send(text).await;
            }
            Ok("正在检查 Nuono 框架与已安装扩展的更新，请稍候…".into())
        }
    }

    let fixture = Fixture::new();
    let cfg = CoreCommandsConfig::default();
    for trigger in [
        "nuono全部更新",
        "nuono 全部更新",
        "/nuono全部更新",
        "nuono update-all",
    ] {
        let matched = match_command(trigger, &cfg).expect(trigger);
        assert_eq!(matched.resolved.definition.id, CoreCommandId::UpdateAll);
    }
    assert!(match_command("nuono全部更新 现在", &cfg).is_none());

    // 权限下限不可低于 BotAdmin。
    let lowered = CoreCommandsConfig {
        prefix: "nuono".into(),
        policies: vec![CoreCommandPolicy {
            id: "update_all".into(),
            enabled: true,
            permission: Some(CoreCommandPermission::GroupAdmin),
            aliases: vec![],
        }],
        help_card: Default::default(),
    };
    assert!(lowered.validate().is_err());

    // 非管理员被拦截且不触发服务。
    let mut member = fixture.context("member", "nuono全部更新");
    fixture.commands.handle(&mut member).await.unwrap();
    assert!(member.blocked);
    assert_eq!(
        fixture.replies.last_text(),
        "该指令仅限机器人管理员及以上使用。"
    );

    // 未挂载更新服务时给出明确提示。
    let mut unavailable = fixture.context("master", "nuono全部更新");
    fixture.commands.handle(&mut unavailable).await.unwrap();
    assert_eq!(
        fixture.replies.last_text(),
        "当前运行方式暂不支持在线全部更新。"
    );

    // 挂载服务后，管理员触发成功并支持异步进度回报。
    let service = Arc::new(TestUpdateAll::default());
    *service.follow_up.lock().unwrap() = Some("检查完成：均已是最新版本。".into());
    fixture.commands.set_update_all_service(service.clone());

    let mut admin = fixture.context("superuser", "nuono 全部更新");
    fixture.commands.handle(&mut admin).await.unwrap();
    assert_eq!(service.calls.load(Ordering::Relaxed), 1);
    let messages = fixture.replies.all_texts();
    assert!(
        messages
            .iter()
            .any(|text| text.contains("正在检查 Nuono 框架"))
    );
    assert!(messages.iter().any(|text| text.contains("均已是最新版本")));

    // 服务前置校验失败时返回清晰报错。
    service.fail.store(true, Ordering::Relaxed);
    let mut conflict = fixture.context("master", "nuono update-all");
    assert!(fixture.commands.handle(&mut conflict).await.is_err());
    assert!(fixture.replies.last_text().contains("已有源码构建正在运行"));

    // 管理员帮助卡片包含「全部更新」，普通成员视图则自动隐藏管理指令。
    let mut help_ctx = fixture.context("master", "nuono 帮助");
    fixture.commands.handle(&mut help_ctx).await.unwrap();
    assert_eq!(fixture.replies.last_image().width(), 1720);
    let snapshot = fixture.config.snapshot().await;
    let master_text = help::build_overview_card(
        &fixture.commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::Allowed(PermissionLevel::BotOwner),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await
    .to_plain_text();
    let member_text = help::build_overview_card(
        &fixture.commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await
    .to_plain_text();
    assert!(master_text.contains("nuono 全部更新"), "{master_text}");
    assert!(master_text.contains("nuono 状态"), "{master_text}");
    assert!(!member_text.contains("nuono 全部更新"), "{member_text}");
    assert!(!member_text.contains("nuono 状态"), "{member_text}");
}

#[tokio::test]
async fn chat_bind_and_account_commands_complete_cross_platform_handshake_and_webui_binding() {
    let db = nuono_storage::test_support::test_db(4).await;
    let config = Arc::new(ConfigManager::for_test(
        NuonoConfig::default(),
        "unused-bind-command-test.toml".into(),
    ));
    let permissions = Arc::new(PermissionManager::new(TestPermissions {
        fail: Arc::new(AtomicBool::new(false)),
    }));
    let commands = CoreCommands::new(config.clone(), permissions, SystemMonitor::new())
        .with_database(db.clone());
    let replies = Arc::new(Replies::default());

    let make_domain_ctx = |platform: nuono_domain::Platform,
                           bot_id: &str,
                           user_id: &str,
                           scheme: nuono_domain::IdentityScheme,
                           namespace: Option<&str>,
                           text: &str|
     -> RuntimeEventContext {
        let transport = sink_transport(platform.as_str(), "inst-1", bot_id, replies.clone());
        let sender = nuono_domain::IdentityRef::new(
            platform.clone(),
            nuono_domain::IdentityKind::User,
            scheme.clone(),
            user_id,
            namespace,
        )
        .unwrap();
        let bot = nuono_domain::BotIdentity::new(
            "inst-1",
            nuono_domain::IdentityRef::new(
                platform.clone(),
                nuono_domain::IdentityKind::Bot,
                nuono_domain::IdentityScheme::Native,
                bot_id,
                None::<String>,
            )
            .unwrap(),
            None,
        )
        .unwrap();
        let conversation = nuono_domain::ConversationRef::Group {
            group: nuono_domain::IdentityRef::new(
                platform,
                nuono_domain::IdentityKind::Group,
                scheme,
                "group-1",
                namespace,
            )
            .unwrap(),
        };
        let domain_event = nuono_domain::DomainEvent {
            event_id: nuono_domain::NativeId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
            bot,
            occurred_at: chrono::Utc::now(),
            received_at: chrono::Utc::now(),
            actor: Some(sender.clone()),
            target: None,
            conversation: Some(conversation),
            kind: nuono_domain::DomainEventKind::Message(
                nuono_domain::DomainMessage::new(
                    "m1",
                    vec![nuono_domain::MessageSegment::Text {
                        text: text.to_owned(),
                    }],
                    sender,
                    json!({}),
                )
                .unwrap(),
            ),
            raw: json!({}),
        };
        RuntimeEventContext {
            locale: nuono_app::localization::LocaleContext::default(),
            bot_id: 1,
            event: json!({
                "post_type": "message",
                "message_type": "group",
                "raw_message": text,
                "user_id": user_id,
                "group_id": "group-1",
                "message_id": "m1",
                "sender": {"role": "member", "nickname": "测试用户"}
            }),
            action_transport: Some(transport),
            domain_event: Some(domain_event),
            resolved_user_id: None,
            resolved_identity_id: None,
            web_chat_account_id: None,
            blocked: false,
            is_message: true,
            is_notice: false,
            service_only: false,
            quote_reply: true,
            command_quote_reply: false,
            markdown_reply: false,
            reply_attempts: AtomicUsize::new(0),
            reply_ok: AtomicUsize::new(0),
            cached_message_route: None,
            cached_actor_permission: None,
            resolved_group_id: None,
        }
    };

    // 1. 平台 A（OneBot）发起绑定。
    let mut ctx_a1 = make_domain_ctx(
        nuono_domain::Platform::OneBot,
        "10001",
        "123456789",
        nuono_domain::IdentityScheme::Native,
        None,
        "nuono 绑定",
    );
    commands.handle(&mut ctx_a1).await.unwrap();
    assert!(ctx_a1.blocked);
    let issued_reply = replies.last_text();
    let bind_line = issued_reply
        .lines()
        .find(|line| line.starts_with("nuono 绑定 "))
        .expect("应返回可直接复制的绑定指令")
        .to_owned();
    assert!(issued_reply.contains("群聊也可放心使用"));

    // 2. 平台 B（QQ 官方）复制发送绑定指令。
    let mut ctx_b = make_domain_ctx(
        nuono_domain::Platform::QqOfficial,
        "app-100",
        "OPENID_USER_0001",
        nuono_domain::IdentityScheme::OpenId,
        Some("app-100"),
        &bind_line,
    );
    commands.handle(&mut ctx_b).await.unwrap();
    let claim_reply = replies.last_text();
    assert!(claim_reply.contains("OneBot (QQ)"));
    assert!(claim_reply.contains("1234****6789"));
    let confirm_line = claim_reply
        .lines()
        .find(|line| line.starts_with("nuono 绑定 确认 "))
        .expect("应返回可直接复制的确认指令")
        .to_owned();

    // 3. 平台 A 发送确认指令完成原子合并。
    let mut ctx_a2 = make_domain_ctx(
        nuono_domain::Platform::OneBot,
        "10001",
        "123456789",
        nuono_domain::IdentityScheme::Native,
        None,
        &confirm_line,
    );
    commands.handle(&mut ctx_a2).await.unwrap();
    let confirmed_reply = replies.last_text();
    assert!(confirmed_reply.contains("跨平台账号绑定完成"));
    assert!(confirmed_reply.contains("共绑定 2 个平台身份"));

    // 4. 查询账号与解绑。
    let mut ctx_overview = make_domain_ctx(
        nuono_domain::Platform::OneBot,
        "10001",
        "123456789",
        nuono_domain::IdentityScheme::Native,
        None,
        "nuono 账号",
    );
    commands.handle(&mut ctx_overview).await.unwrap();
    let overview_reply = replies.last_text();
    assert!(overview_reply.contains("已绑定平台（共 2 个）"));
    assert!(overview_reply.contains("QQ 官方"));

    let mut ctx_unbind = make_domain_ctx(
        nuono_domain::Platform::OneBot,
        "10001",
        "123456789",
        nuono_domain::IdentityScheme::Native,
        None,
        "nuono 账号 解绑 2",
    );
    commands.handle(&mut ctx_unbind).await.unwrap();
    let unbind_reply = replies.last_text();
    assert!(unbind_reply.contains("已解除绑定：QQ 官方"));
    assert!(unbind_reply.contains("剩余 1 个"));

    // 5. 统一承接 Web 控制台 32 位十六进制绑定口令（与 nuono 绑定 同一入口）。
    let web_user = db
        .create_user(nuono_storage::db::NewUser {
            username: "web_unify_user".into(),
            email: None,
            password: "web-unify-password".into(),
            role: "user".into(),
            status: "active".into(),
            email_verified: false,
        })
        .await
        .unwrap();
    let session_token = "web-unify-session";
    let session_key = format!(
        "auth_session_{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            session_token.as_bytes()
        ))
    );
    db.create_session_for_verified_user(
        &web_user,
        &session_key,
        (nuono_storage::clock::db_now() + chrono::Duration::hours(1)).into(),
    )
    .await
    .unwrap();
    let web_issued = db
        .begin_platform_binding(web_user.id, None, session_token, None)
        .await
        .unwrap();
    assert!(web_issued.command.starts_with("nuono 绑定 "));
    assert!(commands.is_webui_binding_message(&web_issued.command).await);

    let mut ctx_web = make_domain_ctx(
        nuono_domain::Platform::OneBot,
        "20002",
        "987654321",
        nuono_domain::IdentityScheme::Native,
        None,
        &web_issued.command,
    );
    commands.handle(&mut ctx_web).await.unwrap();
    assert_eq!(
        replies.last_text(),
        "已收到身份验证，请回到发起绑定的控制台核对并确认。"
    );
    let view = db
        .platform_binding(web_user.id, &web_issued.request.id, session_token)
        .await
        .unwrap();
    assert_eq!(view.state, "candidate");
    let _ = db.shutdown().await;
}

#[tokio::test]
async fn help_card_renders_plugin_level2_entries_prefix_changes_and_permissions() {
    use nuono_plugin::help::{HelpIcon, PluginHelp};
    use nuono_plugin::prelude::*;

    const MINI_SVG: &[u8] =
        br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="8" fill="#000"/></svg>"##;

    #[derive(Default)]
    struct WavesPlugin;
    #[async_trait]
    impl Plugin for WavesPlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("waves", "1.0.0", "鸣潮游戏数据助手")
                .display_name("鸣潮助手")
                .prefix(["ww"])
                .help(
                    PluginHelp::new("帮助")
                        .summary("角色面板、抽卡记录与深塔战绩")
                        .category("游戏")
                        .icon(HelpIcon::svg(MINI_SVG)),
                )
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            let group = CommandGroup::new().command_with(
                "面板",
                |bot: Bot| async move {
                    bot.send("panel").await?;
                    Ok::<(), CommandRejection>(())
                },
                |c| {
                    c.display_name("角色面板")
                        .description("查询指定角色声骸评分")
                        .usage("面板 <角色>")
                },
            );
            Ok(MountedPlugin::new().with_group(group))
        }
    }

    #[derive(Default)]
    struct YuanheLegacyPlugin;
    #[async_trait]
    impl Plugin for YuanheLegacyPlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("yuanhe", "1.0.0", "原核战绩与配装工具")
                .display_name("原核工具")
                .prefix(["yh"])
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            let group = CommandGroup::new().command_with(
                "帮助",
                |bot: Bot| async move {
                    bot.send("yh help").await?;
                    Ok::<(), CommandRejection>(())
                },
                |c| c.description("查看原核全部指令"),
            );
            Ok(MountedPlugin::new().with_group(group))
        }
    }

    #[derive(Default)]
    struct HiddenInternalPlugin;
    #[async_trait]
    impl Plugin for HiddenInternalPlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("internal_bg", "1.0.0", "内部后台组件")
                .prefix(["bg"])
                .hide_from_help()
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            Ok(MountedPlugin::new())
        }
    }

    #[derive(Default)]
    struct AdminOnlyPlugin;
    #[async_trait]
    impl Plugin for AdminOnlyPlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("admin_ops", "1.0.0", "仅站长可用的运维面板")
                .display_name("运维工具")
                .prefix(["ops"])
                .min_permission(PermissionLevel::BotAdmin)
                .help_entry("帮助")
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            Ok(MountedPlugin::new())
        }
    }

    let root = std::env::temp_dir().join(format!("nuono-help-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let db = nuono_storage::test_support::test_db(4).await;
    let config = Arc::new(ConfigManager::for_test(
        NuonoConfig::default(),
        root.join("nuono.toml"),
    ));
    let event_bus = Arc::new(crate::core::event_bus::EventBus::new());
    let permissions = Arc::new(PermissionManager::new(TestPermissions {
        fail: Arc::new(AtomicBool::new(false)),
    }));
    let wait_manager = Arc::new(nuono_plugin::api::waiter::WaitManager::new());
    let plugin_config_manager = Arc::new(crate::config::PluginConfigManager::with_database(
        root.join("plugin-config"),
        db.clone(),
    ));
    let host = crate::core::plugin_host::PluginHost::new(
        db.clone(),
        event_bus,
        permissions.clone(),
        crate::core::paths::Paths::with_root(&root),
        wait_manager,
        crate::core::framework_control::FrameworkControl::new(),
        plugin_config_manager,
    )
    .await
    .unwrap();

    host.init_with_plugins(vec![
        crate::plugin::LoadedPlugin::new(WavesPlugin),
        crate::plugin::LoadedPlugin::new(YuanheLegacyPlugin),
        crate::plugin::LoadedPlugin::new(HiddenInternalPlugin),
        crate::plugin::LoadedPlugin::new(AdminOnlyPlugin),
    ])
    .await
    .unwrap();

    let commands = CoreCommands::new(config.clone(), permissions, SystemMonitor::new())
        .with_status_source(db.clone(), host.clone(), root.join("data"));
    let replies = Arc::new(Replies::default());
    let make_ctx = |user: &str, text: &str| RuntimeEventContext {
        locale: nuono_app::localization::LocaleContext::default(),
        bot_id: 1,
        event: json!({
            "post_type": "message",
            "message_type": "group",
            "raw_message": text,
            "user_id": user,
            "group_id": "g_help",
            "message_id": "m_help",
            "sender": {"role": "member"}
        }),
        action_transport: Some(sink_transport("onebot", "1", "1", replies.clone())),
        domain_event: None,
        resolved_user_id: None,
        resolved_identity_id: None,
        web_chat_account_id: None,
        blocked: false,
        is_message: true,
        is_notice: false,
        service_only: false,
        quote_reply: true,
        command_quote_reply: false,
        markdown_reply: false,
        reply_attempts: AtomicUsize::new(0),
        reply_ok: AtomicUsize::new(0),
        cached_message_route: None,
        cached_actor_permission: None,
        resolved_group_id: None,
    };

    // 1. 普通成员查看一级菜单：可见 ww帮助 与自动识别的 yh帮助，不可见隐藏插件、管理员插件与默认管理员系统指令（nuono 状态/重启）。
    let snapshot = config.snapshot().await;
    let member_card = help::build_overview_card(
        &commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await;
    let member_text = member_card.to_plain_text();
    assert!(member_text.contains("ww帮助"), "{member_text}");
    assert!(member_text.contains("yh帮助"), "{member_text}");
    assert!(
        member_text.contains("角色面板、抽卡记录与深塔战绩"),
        "{member_text}"
    );
    assert!(!member_text.contains("bg帮助"), "{member_text}");
    assert!(!member_text.contains("ops帮助"), "{member_text}");
    assert!(!member_text.contains("nuono 状态"), "{member_text}");

    // 2. 管理员视图额外可见运维插件与管理员核心指令。
    let master_card = help::build_overview_card(
        &commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::Allowed(PermissionLevel::BotOwner),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await;
    let master_text = master_card.to_plain_text();
    assert!(master_text.contains("ops帮助"), "{master_text}");
    assert!(master_text.contains("nuono 状态"), "{master_text}");
    assert!(master_text.contains("nuono 重启"), "{master_text}");

    // 3. 管理员把 waves 前缀改成 mc 后，一级菜单实时跟随变为 mc帮助，且支持 `nuono帮助 mc` 反查。
    host.register_plugin_config(ServicePolicy::new("waves").prefix(["mc"]))
        .await;
    let updated_text = help::build_overview_card(
        &commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::System,
    )
    .await
    .to_plain_text();
    assert!(updated_text.contains("mc帮助"), "{updated_text}");
    assert!(!updated_text.contains("ww帮助"), "{updated_text}");

    // 3.5 将 waves 限制为仅对群 A 开放后，群 B 在一级菜单与单插件速查中均不可见该插件（含无 schema 插件）。
    let group_a = db
        .ensure_group(
            &nuono_storage::groups::GroupIdentity::native_group("onebot", "group_a"),
            "群 A",
        )
        .await
        .unwrap();
    let group_b = db
        .ensure_group(
            &nuono_storage::groups::GroupIdentity::native_group("onebot", "group_b"),
            "群 B",
        )
        .await
        .unwrap();
    let waves_scope = nuono_app::plugin_scope::PluginAccessScope {
        group_scope: nuono_app::plugin_scope::PluginScopeMode::Selected,
        allowed_group_ids: vec![group_a.id],
        ..Default::default()
    };
    db.save_plugin_access_scope("waves", &waves_scope)
        .await
        .unwrap();

    let group_a_text = help::build_overview_card(
        &commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::Group(group_a.id),
    )
    .await
    .to_plain_text();
    let group_b_text = help::build_overview_card(
        &commands,
        &snapshot.core_commands,
        crate::core::permission::ActorPermission::everyone(),
        Locale::ZhCn,
        crate::service::plugin_configuration::ScopeTarget::Group(group_b.id),
    )
    .await
    .to_plain_text();
    assert!(group_a_text.contains("mc帮助"), "{group_a_text}");
    assert!(!group_b_text.contains("mc帮助"), "{group_b_text}");
    assert!(
        help::build_plugin_detail_card(
            &commands,
            &snapshot.core_commands,
            crate::core::permission::ActorPermission::everyone(),
            Locale::ZhCn,
            crate::service::plugin_configuration::ScopeTarget::Group(group_b.id),
            "mc",
        )
        .await
        .is_err()
    );
    // 恢复 waves 为全部群开放，以便后续步骤 4 验收。
    db.save_plugin_access_scope(
        "waves",
        &nuono_app::plugin_scope::PluginAccessScope::default(),
    )
    .await
    .unwrap();

    // 4. 实际触发 `nuono帮助` 与 `nuono帮助 mc`，两者均返回有效 2x Retina (1720px) 图片卡。
    let mut overview_ctx = make_ctx("member", "nuono帮助");
    commands.handle(&mut overview_ctx).await.unwrap();
    assert!(overview_ctx.blocked);
    let overview_img = replies.last_image();
    assert_eq!(overview_img.width(), 1720);
    assert!(overview_img.height() > 800);

    let mut detail_ctx = make_ctx("member", "nuono帮助 mc");
    commands.handle(&mut detail_ctx).await.unwrap();
    assert!(detail_ctx.blocked);
    let detail_img = replies.last_image();
    assert_eq!(detail_img.width(), 1720);
    assert!(detail_img.height() > 500);

    let _ = db.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn clear_command_clears_private_and_admin_group_sessions_only() {
    let root = std::env::temp_dir().join(format!("nuono-clear-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let db = nuono_storage::test_support::test_db(4).await;
    db.ensure_ai_module().await.unwrap();
    let config = Arc::new(ConfigManager::for_test(
        NuonoConfig::default(),
        root.join("nuono.toml"),
    ));
    let permissions = Arc::new(PermissionManager::new(TestPermissions {
        fail: Arc::new(AtomicBool::new(false)),
    }));
    let commands = CoreCommands::new(config.clone(), permissions, SystemMonitor::new())
        .with_database(db.clone());
    let replies = Arc::new(Replies::default());

    let snapshot = config.snapshot().await;
    for trigger in ["nuono 清空", "nuono清空", "nuono clear"] {
        let matched = match_command(trigger, &snapshot.core_commands).expect(trigger);
        assert_eq!(matched.resolved.definition.id, CoreCommandId::Clear);
    }

    let private_event = json!({
        "post_type": "message",
        "message_type": "private",
        "raw_message": "nuono 清空",
        "user_id": 1001,
        "message_id": "m_priv_clear",
    });
    let private_sid = nuono_app::agent::AgentContext::from_runtime_event(1, &private_event)
        .unwrap()
        .session_id();
    db.save_ai_conversation(&private_sid, "user", "旧私聊消息")
        .await
        .unwrap();

    let group_event = json!({
        "post_type": "message",
        "message_type": "group",
        "raw_message": "nuono clear",
        "user_id": 9999,
        "group_id": 2002,
        "message_id": "m_grp_clear",
    });
    let group_sid = nuono_app::agent::AgentContext::from_runtime_event(1, &group_event)
        .unwrap()
        .session_id();
    db.save_ai_conversation(&group_sid, "user", "旧群聊消息")
        .await
        .unwrap();

    let make_ctx = |event: Value| RuntimeEventContext {
        locale: nuono_app::localization::LocaleContext::default(),
        bot_id: 1,
        event,
        action_transport: Some(sink_transport("onebot", "1", "1", replies.clone())),
        domain_event: None,
        resolved_user_id: None,
        resolved_identity_id: None,
        web_chat_account_id: None,
        blocked: false,
        is_message: true,
        is_notice: false,
        service_only: false,
        quote_reply: true,
        command_quote_reply: false,
        markdown_reply: false,
        reply_attempts: AtomicUsize::new(0),
        reply_ok: AtomicUsize::new(0),
        cached_message_route: None,
        cached_actor_permission: None,
        resolved_group_id: None,
    };

    // 1. 私聊普通用户可直接清空自己的会话，不影响群聊会话。
    let mut priv_ctx = make_ctx(private_event);
    commands.handle(&mut priv_ctx).await.unwrap();
    assert!(priv_ctx.blocked);
    assert!(replies.last_text().contains("已清空当前会话"));
    assert!(
        db.recent_ai_conversations(&private_sid, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.recent_ai_conversations(&group_sid, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // 2. 群聊机器人管理员可直接清空群聊会话。
    let mut grp_ctx = make_ctx(group_event);
    commands.handle(&mut grp_ctx).await.unwrap();
    assert!(grp_ctx.blocked);
    assert!(replies.last_text().contains("已清空当前会话"));
    assert!(
        db.recent_ai_conversations(&group_sid, 10)
            .await
            .unwrap()
            .is_empty()
    );

    let _ = db.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
