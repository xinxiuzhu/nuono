use super::*;
use crate::config::PluginConfigManager;
use crate::core::command::PermissionLevel;
use crate::core::plugin_service::PluginArea;
use crate::core::trigger::TriggerType;
use sea_orm::ConnectionTrait;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingTriggerHandler {
    count: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::core::command::CommandHandler for CountingTriggerHandler {
    async fn handle(
        &self,
        _bot: &Bot,
        _event: &Event<'_>,
        _match_data: MatchData,
    ) -> anyhow::Result<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct TriggerTestPlugin(String);

#[async_trait::async_trait]
impl crate::plugin::Plugin for TriggerTestPlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        nuono_plugin::PluginDescriptor::new(&self.0, "1.0.0", "群开关触发器测试插件")
            .area(PluginArea::All)
    }

    async fn mount(
        &self,
        _ctx: nuono_plugin::PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        Ok(nuono_plugin::MountedPlugin::new())
    }
}

struct PathBHarness {
    handler: EventHandler,
    host: Arc<crate::core::plugin_host::PluginHost>,
    db: Database,
    root: std::path::PathBuf,
    count: Arc<AtomicUsize>,
    tag: String,
    /// 逐用例唯一的插件名。
    plugin: String,
}

impl PathBHarness {
    /// path B 走的是完整的 `handle_event`，所以必须搭出真实的 handler + 宿主组合，
    /// 而不是直接调过滤块 —— 那个块没有独立入口，绕过它就等于没测。
    async fn new(name: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("nuono-pathb-{}-{}", name, id));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let db = crate::test_support::test_db(2).await;

        let event_bus = Arc::new(EventBus::new());
        let permission_manager = Arc::new(PermissionManager::new(db.clone()));
        let wait_manager = Arc::new(nuono_plugin::api::WaitManager::new());
        let host = crate::core::plugin_host::PluginHost::new(
            db.clone(),
            event_bus.clone(),
            permission_manager.clone(),
            crate::core::paths::Paths::with_root(&root),
            wait_manager.clone(),
            crate::core::FrameworkControl::new(),
            Arc::new(PluginConfigManager::with_database(
                root.join("plugin-config"),
                db.clone(),
            )),
        )
        .await
        .unwrap();

        let plugin = format!("TriggerGated{}", &id[..8]);
        host.init_with_plugins(vec![crate::plugin::LoadedPlugin::new(TriggerTestPlugin(
            plugin.clone(),
        ))])
        .await
        .unwrap();
        let mut cfg = ServicePolicy::new(&plugin);
        cfg.enabled = true;
        cfg.area = PluginArea::All;
        host.register_plugin_config(cfg).await;

        let count = Arc::new(AtomicUsize::new(0));
        let mut trigger = Trigger::new(
            TriggerType::FullMatch,
            "ping",
            "",
            true,
            false,
            Arc::new(CountingTriggerHandler {
                count: count.clone(),
            }),
        );
        trigger.plugin_name = Some(plugin.clone());
        host.trigger_registry().register(trigger);

        let mut handler = EventHandler::new(
            db.clone(),
            CommandDispatchServices {
                trigger_registry: host.trigger_registry(),
                cooldown: host.cooldown_tracker.clone(),
                stats: host.command_stats.clone(),
            },
            permission_manager,
            event_bus,
            wait_manager,
            Arc::new(crate::core::ApiClient::new()),
        );
        handler.set_plugin_host(host.clone());

        Self {
            handler,
            host,
            db,
            root,
            count,
            tag: format!("g{}", &id[..8]),
            plugin,
        }
    }

    fn group(&self, suffix: &str) -> String {
        format!("{}-{}", self.tag, suffix)
    }

    async fn matched_for(&self, group_id: Option<&str>) -> bool {
        let event = json!({
            "time": 1,
            "post_type": "message",
            "message_type": if group_id.is_some() { "group" } else { "private" },
            "sub_type": "normal",
            "self_id": 42,
            "user_id": 7,
            "group_id": group_id,
            "message_id": 1,
            "message": [{"type": "text", "data": {"text": "ping"}}],
            "raw_message": "ping",
            "sender": {"user_id": 7, "nickname": "tester"}
        });
        self.host
            .test_group_snapshot(
                group_id,
                self.handler
                    .handle_event(42, &event.to_string(), None, None),
            )
            .await
            .unwrap()
            .matched
    }

    async fn set_group_enabled(&self, group_id: &str, enabled: bool) {
        self.host
            .test_group_patch(
                group_id,
                &self.plugin,
                Some(enabled),
                serde_json::Map::new(),
            )
            .await
            .unwrap();
    }

    async fn cleanup(self) {
        let Self { host, db, root, .. } = self;
        drop(host);
        let _ = db.shutdown().await;
        let _ = tokio::fs::remove_dir_all(root).await;
    }
}

/// 2. path B：群 X 关掉 → 触发器不匹配；群 Y → 照常执行。
///
/// 与 path A 分开测：两条路径各有一段自己的插件级过滤，只补一边不会被另一边的用例发现。
#[tokio::test]
async fn trigger_path_respects_group_override() {
    let h = PathBHarness::new("scoped").await;
    let blocked = h.group("blocked");
    let other = h.group("other");
    h.set_group_enabled(&blocked, false).await;

    assert!(
        !h.matched_for(Some(&blocked)).await,
        "本群已关，命令不该响应"
    );
    assert_eq!(h.count.load(Ordering::SeqCst), 0);

    assert!(h.matched_for(Some(&other)).await, "别的群必须照常响应");
    assert_eq!(h.count.load(Ordering::SeqCst), 1);

    h.cleanup().await;
}

/// 3. path B 的私聊：没有群号，跟随全局。
#[tokio::test]
async fn trigger_path_private_message_follows_global() {
    let h = PathBHarness::new("private").await;
    h.set_group_enabled(&h.group("x"), false).await;

    assert!(h.matched_for(None).await, "私聊无群号，应当跟随全局启用");
    assert_eq!(h.count.load(Ordering::SeqCst), 1);

    h.cleanup().await;
}

/// 4. path B 的非数字群号。
#[tokio::test]
async fn trigger_path_handles_non_numeric_group_id() {
    let h = PathBHarness::new("textid").await;
    let feishu = format!("oc_chat_{}", h.tag);
    h.set_group_enabled(&feishu, false).await;

    assert!(
        !h.matched_for(Some(&feishu)).await,
        "飞书群号必须原样命中覆盖，不能被 stable_legacy_id 折成数字"
    );
    assert!(h.matched_for(Some(&h.group("plain"))).await);

    h.cleanup().await;
}

/// 5. path B：全局停用压住群级开启。
#[tokio::test]
async fn trigger_path_global_disable_beats_group_enable() {
    let h = PathBHarness::new("global").await;
    let group = h.group("eager");
    h.set_group_enabled(&group, true).await;

    crate::service::plugins::set_plugin_enabled(&h.db, &h.plugin, false)
        .await
        .unwrap();
    let mut cfg = ServicePolicy::new(&h.plugin);
    cfg.enabled = false;
    cfg.area = PluginArea::All;
    h.host.register_plugin_config(cfg).await;

    assert!(
        !h.matched_for(Some(&group)).await,
        "全局停用必须压住群级开启"
    );
    assert_eq!(h.count.load(Ordering::SeqCst), 0);

    h.cleanup().await;
}

/// 6. path B：解析出错 → 失败即拒绝，且 `handle_event` 仍正常返回。
#[tokio::test]
async fn trigger_path_resolution_error_fails_closed() {
    let h = PathBHarness::new("dberr").await;
    let group = h.group("broken");
    // 测试桩：通过显式 DDL 删除 `plugins` 表，模拟查询该表失败的场景。
    h.db.orm()
        .execute_raw(sea_orm::Statement::from_string(
            h.db.backend(),
            "ALTER TABLE nuono_plugins RENAME COLUMN config_json TO unavailable_config_json",
        ))
        .await
        .unwrap();

    assert!(
        !h.matched_for(Some(&group)).await,
        "解析失败时不该放行触发器"
    );
    assert_eq!(h.count.load(Ordering::SeqCst), 0);

    h.cleanup().await;
}

#[test]
fn onebot_identity_fields_accept_numbers_and_strings() {
    let event = json!({
        "user_id": 10001,
        "self_id": "20002",
        "group_id": 30003,
    });

    assert_eq!(get_identity(&event, "user_id").unwrap(), "10001");
    assert_eq!(get_identity(&event, "self_id").unwrap(), "20002");
    assert_eq!(
        get_identity_opt(&event, "group_id").unwrap().as_deref(),
        Some("30003")
    );
}

#[test]
fn onebot_identity_fields_do_not_silently_become_empty() {
    let missing = json!({});
    let empty = json!({"user_id": ""});
    let invalid = json!({"group_id": []});

    assert!(get_identity(&missing, "user_id").is_err());
    assert!(get_identity(&empty, "user_id").is_err());
    assert!(get_identity_opt(&invalid, "group_id").is_err());
    assert_eq!(get_identity_opt(&missing, "group_id").unwrap(), None);
}

/// 指令分发 harness：与 PathBHarness 同一套真实 host+handler，但登记 native
/// 命令并捕获 handler 实际收到的 `Event`（clone 出来断言字符串 ID / route / raw 保真）。
struct NativeHarness {
    handler: EventHandler,
    host: Arc<crate::core::plugin_host::PluginHost>,
    db: Database,
    manager: Arc<PluginConfigManager>,
    root: std::path::PathBuf,
    plugin: String,
    /// 每次 register_native 创建独立的捕获 handler。
    natives: std::sync::Mutex<Vec<(String, Arc<CaptureNativeHandler>)>>,
    order: Arc<std::sync::Mutex<Vec<String>>>,
    legacy_count: Arc<AtomicUsize>,
}

struct CaptureNativeHandler {
    label: String,
    order: Arc<std::sync::Mutex<Vec<String>>>,
    captured: std::sync::Mutex<Option<Value>>,
    args: std::sync::Mutex<Option<String>>,
    command_context: std::sync::Mutex<Option<(String, String)>>,
    err: bool,
}

#[async_trait::async_trait]
impl crate::core::command::CommandHandler for CaptureNativeHandler {
    async fn handle(
        &self,
        _bot: &Bot,
        event: &Event<'_>,
        match_data: MatchData,
    ) -> anyhow::Result<()> {
        self.order.lock().unwrap().push(self.label.clone());
        *self.captured.lock().unwrap() = Some(event.raw().clone());
        *self.args.lock().unwrap() = Some(match_data.args);
        *self.command_context.lock().unwrap() = Some((
            event.command_prefix().to_owned(),
            event.command_text().to_owned(),
        ));
        if self.err {
            anyhow::bail!("handler error");
        }
        Ok(())
    }
}

impl NativeHarness {
    async fn new(name: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("nuono-native-{}-{}", name, id));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let db = crate::test_support::test_db(2).await;

        let manager = Arc::new(PluginConfigManager::with_database(
            root.join("plugin-config"),
            db.clone(),
        ));
        let event_bus = Arc::new(EventBus::new());
        let permission_manager = Arc::new(PermissionManager::new(db.clone()));
        let wait_manager = Arc::new(nuono_plugin::api::WaitManager::new());
        let host = crate::core::plugin_host::PluginHost::new(
            db.clone(),
            event_bus.clone(),
            permission_manager.clone(),
            crate::core::paths::Paths::with_root(&root),
            wait_manager.clone(),
            crate::core::FrameworkControl::new(),
            manager.clone(),
        )
        .await
        .unwrap();

        let plugin = format!("Native{}", &id[..8]);
        db.sync_plugin(&plugin, "1.0.0", &serde_json::json!({}))
            .await
            .unwrap();
        manager
            .register_with_service_config(
                &plugin,
                Default::default(),
                Some(&ServicePolicy::new(&plugin)),
            )
            .await
            .unwrap();
        host.register_plugin_config(ServicePolicy::new(&plugin))
            .await;
        // 这些测试桩需要连续发送消息验证路由与触发匹配；触发准入限流已有专门的宿主集成测试覆盖，此处放开限流以免干扰捕获断言。
        host.set_unlimited_trigger_policy_for_test(&plugin);

        let mut handler = EventHandler::new(
            db.clone(),
            CommandDispatchServices {
                trigger_registry: host.trigger_registry(),
                cooldown: host.cooldown_tracker.clone(),
                stats: host.command_stats.clone(),
            },
            permission_manager,
            event_bus,
            wait_manager,
            Arc::new(crate::core::ApiClient::new()),
        );
        handler.set_plugin_host(host.clone());

        Self {
            handler,
            host,
            db,
            manager,
            root,
            plugin,
            natives: Default::default(),
            order: Arc::new(std::sync::Mutex::new(Vec::new())),
            legacy_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 注册本插件的运行时配置（决定 area/pm/黑白名单/前缀 门控）。
    async fn set_plugin_cfg(&self, cfg: impl FnOnce(ServicePolicy) -> ServicePolicy) {
        let mut c = ServicePolicy::new(&self.plugin);
        c.enabled = true;
        c.area = PluginArea::All;
        let c = cfg(c);
        self.manager
            .register_with_service_config(&self.plugin, Default::default(), Some(&c))
            .await
            .unwrap();
        self.host.register_plugin_config(c).await;
    }

    fn register_native(&self, pattern: &str, block: bool, err: bool) {
        self.register_native_perm(pattern, block, err, PermissionLevel::Everyone)
    }

    /// 登记带权限要求的 接收 Event 的指令（`register_native` 默认 Everyone）。
    fn register_native_perm(
        &self,
        pattern: &str,
        block: bool,
        err: bool,
        permission: PermissionLevel,
    ) {
        let handler = Arc::new(CaptureNativeHandler {
            label: pattern.to_string(),
            order: self.order.clone(),
            captured: std::sync::Mutex::new(None),
            args: std::sync::Mutex::new(None),
            command_context: Default::default(),
            err,
        });
        let cmd = crate::core::command::Command::new(pattern, handler.clone())
            .block(block)
            .priority(2)
            .plugin(&self.plugin)
            .permission(permission);
        self.host.trigger_registry().register_command(cmd);
        self.natives
            .lock()
            .unwrap()
            .push((pattern.to_string(), handler));
    }

    fn register_message_legacy(&self, block: bool, priority: i32) {
        let count = self.legacy_count.clone();
        let order = self.order.clone();
        let handler = std::sync::Arc::new(OrderMessageHandler { count, order });
        let mut trigger = Trigger::new(TriggerType::Message, "", "", block, false, handler);
        trigger.priority = priority;
        trigger.plugin_name = Some(self.plugin.clone());
        self.host.trigger_registry().register(trigger);
    }

    fn capture(&self, pattern: &str) -> Option<Value> {
        let natives = self.natives.lock().unwrap();
        natives
            .iter()
            .find(|(p, _)| p == pattern)
            .and_then(|(_, h)| h.captured.lock().unwrap().clone())
    }

    fn args(&self, pattern: &str) -> Option<String> {
        let natives = self.natives.lock().unwrap();
        natives
            .iter()
            .find(|(p, _)| p == pattern)
            .and_then(|(_, h)| h.args.lock().unwrap().clone())
    }

    async fn dispatch(&self, event: &Value) -> HandleResult {
        // 每次分发前清空上一条事件留下的捕获，避免跨事件读到「未命中但历史命中」的
        // 陈旧值（Event 处理器 是注册期创建的常驻 Arc，捕获字段跨 dispatch 累计）。
        self.clear_captures();
        let group = Event::new(event).group_id_str();
        self.host
            .test_group_snapshot(
                group.as_deref(),
                self.handler
                    .handle_event(42, &event.to_string(), None, None),
            )
            .await
            .unwrap()
    }

    fn clear_captures(&self) {
        let natives = self.natives.lock().unwrap();
        for (_, h) in natives.iter() {
            *h.captured.lock().unwrap() = None;
            *h.args.lock().unwrap() = None;
            *h.command_context.lock().unwrap() = None;
        }
    }

    async fn cleanup(self) {
        let Self { host, db, root, .. } = self;
        drop(host);
        let _ = db.shutdown().await;
        let _ = tokio::fs::remove_dir_all(root).await;
    }
}

struct OrderMessageHandler {
    count: Arc<AtomicUsize>,
    order: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::core::command::CommandHandler for OrderMessageHandler {
    async fn handle(&self, _bot: &Bot, _event: &Event<'_>, _data: MatchData) -> anyhow::Result<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.order.lock().unwrap().push("message".to_string());
        Ok(())
    }
}

fn native_private(
    platform: &str,
    self_id: &str,
    user_id: &str,
    message_id: &str,
    text: &str,
) -> Value {
    json!({
        "platform": platform,
        "post_type": "message",
        "message_type": "private",
        "sub_type": "friend",
        "self_id": self_id,
        "user_id": user_id,
        "message_id": message_id,
        "raw_message": text,
        "message": [{ "type": "text", "data": { "text": text } }],
        "sender": { "user_id": user_id, "nickname": "tester", "role": "member" },
        "route": { "platform": platform, "instance_id": platform, "bot_self_id": self_id },
        "raw": { "event_id": message_id, "platform": platform },
    })
}

/// 接收 Event 的指令的 handler 直接拿到原始 runtime JSON：Discord snowflake（远超 i64）、
/// QQ 数字串、飞书 oc_ openid 都保持字符串，route/raw 也能直接读，不被 OneBot 投影折叠。
#[tokio::test]
async fn native_dispatch_preserves_string_ids_route_raw() {
    let h = NativeHarness::new("ids").await;

    // > i64 的 Discord snowflake：数值投影会折成 0 / 哈希，native 必须保留原字符串。
    let snowflake = "4358232439484032348234234";
    let event = native_private(
        "discord",
        "bot-app-id",
        snowflake,
        "msg-snowflake-1",
        "ping",
    );
    h.register_native("ping", true, false);
    let result = h.dispatch(&event).await;
    assert!(result.matched);

    let captured = h.capture("ping").unwrap();
    assert_eq!(captured["platform"], "discord");
    assert_eq!(captured["user_id"], snowflake);
    assert_eq!(captured["message_id"], "msg-snowflake-1");
    assert_eq!(captured["raw_message"], "ping");
    assert_eq!(captured["route"]["bot_self_id"], "bot-app-id");
    assert_eq!(captured["raw"]["event_id"], "msg-snowflake-1");
    assert_eq!(
        Event::new(&captured).user_id_str().as_deref(),
        Some(snowflake)
    );
    assert_eq!(
        Event::new(&captured).message_id_str().as_deref(),
        Some("msg-snowflake-1")
    );
    assert_eq!(
        Event::new(&captured).route().unwrap().bot_self_id,
        "bot-app-id"
    );
    h.cleanup().await;
}

#[tokio::test]
async fn activity_counts_executed_commands_but_not_unmatched_or_disabled_commands() {
    use crate::core::platform::PlatformAdapter;
    let h = NativeHarness::new("activity-admission").await;
    h.register_native("ping", true, false);
    for (text, enabled, matched) in [
        ("ping", true, true),
        ("unknown", true, false),
        ("ping", false, false),
    ] {
        h.set_plugin_cfg(|mut config| {
            config.enabled = enabled;
            config
        })
        .await;
        let mut raw = native_private("onebot", "42", "7", "1", text);
        raw["self_id"] = json!(42);
        raw["user_id"] = json!(7);
        let incoming = nuono_adapter_fixture::FixtureAdapter
            .parse_incoming(&raw.to_string())
            .unwrap();
        let bot = crate::core::runtime_transport::route_identity(
            &crate::core::RuntimeBotRoute::new("onebot", "42", "42"),
        )
        .unwrap();
        let domain = crate::domain::DomainEventNormalizer::new(bot)
            .normalize(&incoming, crate::clock::db_now())
            .unwrap();
        let result = h
            .handler
            .handle_event_with_context(
                42,
                &raw.to_string(),
                None,
                None,
                None,
                Some(&domain),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.matched, matched);
    }
    let report = h.db.activity_report(Default::default()).await.unwrap();
    assert_eq!(report.totals.commands, 1);
    assert_eq!(report.totals.plugin_calls, 1);
    assert_eq!(report.plugins[0].label, h.plugin);
    assert_eq!(report.users[0].label, "7");
    // 入站消息总计数由管线入口统一负责，指令派发器内部不应重复累加消息数。
    assert_eq!(report.totals.messages, 0);
    h.cleanup().await;
}

/// Event 处理器 读到的 raw message segments 原样保留：reply/at 这类自定义消息段里的
/// 字符串 ID（reply id、at 目标）不参与 OneBot 数值投影 / 哈希，`Event::message()`
/// 返回的就是原始 JSON 段数组。
#[tokio::test]
async fn native_dispatch_preserves_raw_custom_segments() {
    let h = NativeHarness::new("segments").await;
    let reply_id = "reply-snowflake-88293";
    let at_target = "oc_at_openid_fei_shu_0001";

    let event = json!({
        "platform": "feishu",
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "self_id": "bot-app-id",
        "user_id": "oc_user_openid_0001",
        "group_id": "oc_group_openid_0001",
        "message_id": "msg-openid-1",
        "raw_message": "echo",
        "message": [
            { "type": "reply", "data": { "id": reply_id } },
            { "type": "at", "data": { "qq": at_target } },
            { "type": "text", "data": { "text": "echo" } },
        ],
        "sender": { "user_id": "oc_user_openid_0001", "nickname": "测试", "role": "member" },
        "route": {
            "platform": "feishu",
            "instance_id": "feishu",
            "bot_self_id": "bot-app-id",
        },
        "raw": { "event_id": "msg-openid-1", "platform": "feishu" },
    });

    h.register_native("echo", true, false);
    assert!(h.dispatch(&event).await.matched);

    let captured = h.capture("echo").unwrap();
    let event = Event::new(&captured);
    let segments = event.message().unwrap();
    // 三段原始消息段保真：reply.id / at.qq 仍是原字符串（未被折成 0 或哈希）。
    assert_eq!(segments[0]["type"], "reply");
    assert_eq!(segments[0]["data"]["id"], reply_id);
    assert_eq!(segments[1]["type"], "at");
    assert_eq!(segments[1]["data"]["qq"], at_target);
    assert_eq!(segments[2]["type"], "text");
    h.cleanup().await;
}

/// 无全局命令前缀；alias 和命令边界由插件自己的 prefix 语义决定。
#[tokio::test]
async fn command_alias_and_boundary() {
    let h = NativeHarness::new("boundary").await;

    h.register_native("ping", true, false);
    // alias 用 register_native 单独登记同 plugin，pattern=p，与 ping 共用捕获。
    h.register_native("p", true, false);

    // 未加前缀的功能命令直接匹配 pattern。
    assert!(
        h.dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
            .await
            .matched
    );
    assert_eq!(h.args("ping").as_deref(), Some(""));

    // 边界：/pingX 不在 ping 的边界内，不应命中。
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-2", "pingX"))
            .await
            .matched
    );
    assert!(h.capture("ping").is_none());

    // alias "p" 命中并保留 args="100"。
    assert!(
        h.dispatch(&native_private("qq", "bot", "u-1", "m-3", "p 100"))
            .await
            .matched
    );
    assert_eq!(h.args("p").as_deref(), Some("100"));

    h.cleanup().await;
}

#[tokio::test]
async fn plugin_prefix_is_the_only_command_prefix() {
    let h = NativeHarness::new("plugin-prefix").await;
    h.set_plugin_cfg(|config| config.prefix(["ww"])).await;
    h.register_native("查询", true, false);

    assert!(
        h.dispatch(&native_private("qq", "bot", "u-1", "m-1", "ww查询 123"))
            .await
            .matched
    );
    assert_eq!(h.args("查询").as_deref(), Some("123"));
    assert!(
        h.dispatch(&native_private("qq", "bot", "u-1", "m-2", "ww 查询 123"))
            .await
            .matched
    );
    assert_eq!(h.args("查询").as_deref(), Some("123"));
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-3", "/ww查询 123"))
            .await
            .matched
    );
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-4", "/查询 123"))
            .await
            .matched
    );
    h.cleanup().await;
}

#[tokio::test]
async fn every_rule_uses_the_plugin_gate_and_passes_routed_body_with_raw_event() {
    let h = NativeHarness::new("all-rule-prefixes").await;
    h.set_plugin_cfg(|config| config.prefix(["ww"])).await;
    for (kind, pattern) in [
        (TriggerType::Prefix, "查询"),
        (TriggerType::Suffix, "AbC"),
        (TriggerType::Keyword, "查询"),
        (TriggerType::FullMatch, "查询 AbC"),
        (TriggerType::Regex, "^查询 (?P<token>.+)$"),
        (TriggerType::Message, ""),
        (TriggerType::File, "json"),
    ] {
        let capture = Arc::new(CaptureNativeHandler {
            label: format!("{kind:?}"),
            order: h.order.clone(),
            captured: Default::default(),
            args: Default::default(),
            command_context: Default::default(),
            err: false,
        });
        h.host.trigger_registry().register(
            Trigger::new(kind, pattern, "", false, false, capture.clone()).plugin_name(&h.plugin),
        );
        for (text, expected) in [
            ("查询 AbC", false),
            ("url查询 AbC", false),
            ("WW查询 AbC", true),
        ] {
            let mut event = native_private("qq", "bot", "u-1", "m-1", text);
            event["message"] = json!([
                {"type":"text", "data":{"text":text}},
                {"type":"file", "data":{"file":"native-file-id", "name":"records.JSON"}}
            ]);
            assert_eq!(
                h.dispatch(&event).await.matched,
                expected,
                "{kind:?}: {text}"
            );
            if expected {
                assert_eq!(*capture.captured.lock().unwrap(), Some(event));
                assert_eq!(
                    *capture.command_context.lock().unwrap(),
                    Some(("WW".into(), "查询 AbC".into()))
                );
            } else {
                assert!(capture.captured.lock().unwrap().is_none());
            }
        }
        h.host.trigger_registry().unregister_by_plugin(&h.plugin);
    }
    h.cleanup().await;
}

#[tokio::test]
async fn message_rules_still_require_permission_and_at_me() {
    let h = NativeHarness::new("message-rule-gates").await;
    h.set_plugin_cfg(|config| config.prefix(["ww"])).await;
    let capture = Arc::new(CaptureNativeHandler {
        label: "message".into(),
        order: h.order.clone(),
        captured: Default::default(),
        args: Default::default(),
        command_context: Default::default(),
        err: false,
    });
    let rule = Trigger::new(TriggerType::Message, "", "", false, false, capture.clone())
        .plugin_name(&h.plugin)
        .permission(PermissionLevel::BotAdmin);
    h.host.trigger_registry().register(rule);
    let event = native_private("qq", "bot", "u-1", "m-1", "ww测试");
    assert!(!h.dispatch(&event).await.matched);
    h.host.trigger_registry().unregister_by_plugin(&h.plugin);
    h.host.trigger_registry().register(
        Trigger::new(TriggerType::Message, "", "", false, true, capture).plugin_name(&h.plugin),
    );
    let mut group = event;
    group["message_type"] = json!("group");
    group["group_id"] = json!("g-1");
    assert!(!h.dispatch(&group).await.matched);
    group["message"] = json!([
        {"type":"at", "data":{"qq":"bot"}},
        {"type":"text", "data":{"text":"ww测试"}}
    ]);
    assert!(h.dispatch(&group).await.matched);
    h.cleanup().await;
}

#[tokio::test]
async fn explicit_namespace_excludes_other_plugins_even_with_higher_rule_priority() {
    let h = NativeHarness::new("namespace-isolation").await;
    h.set_plugin_cfg(|config| config.prefix(["url"])).await;
    h.register_native("QQ音乐登录", false, false);
    let count = Arc::new(AtomicUsize::new(0));
    for (name, prefixes) in [("Ambient", vec![]), ("Short", vec!["u"])] {
        h.host
            .register_plugin_config(ServicePolicy::new(name).prefix(prefixes))
            .await;
        h.host.trigger_registry().register(
            Trigger::new(
                TriggerType::Message,
                "",
                "",
                true,
                false,
                Arc::new(CountingTriggerHandler {
                    count: count.clone(),
                }),
            )
            .plugin_name(name)
            .priority(-100),
        );
    }
    let result = h
        .dispatch(&native_private(
            "qq",
            "bot",
            "u-1",
            "m-1",
            "URLqq音乐登录 TokenAbC",
        ))
        .await;
    assert!(result.matched);
    assert!(!result.blocked);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(h.args("QQ音乐登录").as_deref(), Some("TokenAbC"));
    h.host
        .register_plugin_config(ServicePolicy::new("Conflict").prefix(["URL"]))
        .await;
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-2", "urlQQ音乐登录"))
            .await
            .matched
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    h.cleanup().await;
}

/// Dashboard/API 或配置禁用命令后，EventHandler 的生产分发路径必须跳过 Event 处理器。
#[tokio::test]
async fn command_toggle_disables_event_handler_dispatch() {
    let h = NativeHarness::new("toggle").await;
    h.register_native("ping", true, false);
    assert!(
        h.host
            .trigger_registry()
            .toggle_command_scoped(Some(&h.plugin), None, "ping", false,)
    );

    let result = h
        .dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
        .await;

    assert!(
        !result.matched,
        "被禁用的 接收 Event 的指令不应进入匹配结果"
    );
    assert!(h.capture("ping").is_none(), "被禁用的 handler 不应执行");
    h.cleanup().await;
}

#[tokio::test]
async fn native_prefix_and_regex_preserve_event_and_obey_command_toggle() {
    let h = NativeHarness::new("native-match-type").await;
    h.set_plugin_cfg(|config| config.prefix(["ww"])).await;
    for (kind, pattern, text) in [
        (TriggerType::Prefix, "设置阈值", "ww设置阈值235"),
        (TriggerType::Regex, "^(?P<name>.+)面板$", "ww今汐面板"),
    ] {
        let handler = Arc::new(CaptureNativeHandler {
            label: pattern.into(),
            order: h.order.clone(),
            captured: Default::default(),
            args: Default::default(),
            command_context: Default::default(),
            err: false,
        });
        let command = crate::core::command::Command::new(pattern, handler.clone())
            .match_type(kind)
            .plugin(&h.plugin);
        h.host.trigger_registry().register_command(command);
        h.natives.lock().unwrap().push((pattern.into(), handler));
        let event = native_private(
            "discord",
            "bot-native",
            "4358232439484032348234234",
            "message-native",
            text,
        );
        assert!(h.dispatch(&event).await.matched);
        assert_eq!(h.capture(pattern).unwrap(), event);
        if kind == TriggerType::Prefix {
            assert_eq!(h.args(pattern).as_deref(), Some("235"));
        }
        assert!(h.host.trigger_registry().toggle_command_scoped(
            Some(&h.plugin),
            None,
            pattern,
            false
        ));
        assert!(!h.dispatch(&event).await.matched);
        assert!(h.capture(pattern).is_none());
    }
    h.cleanup().await;
}

/// 命令权限（required_permission）关键路径：BotAdmin 对普通成员拒绝，Everyone 放行。
#[tokio::test]
async fn command_permission_gate() {
    let h = NativeHarness::new("perm").await;
    h.set_plugin_cfg(|c| c).await;

    h.register_native_perm("super", true, false, PermissionLevel::BotAdmin);
    h.register_native("everyone", true, false);
    // super 需要 BotAdmin；普通成员 Everyone 不够 → 不会命中。
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-1", "super"))
            .await
            .matched
    );
    assert!(h.capture("super").is_none());

    assert!(
        h.dispatch(&native_private("qq", "bot", "u-1", "m-2", "everyone"))
            .await
            .matched
    );
    assert!(h.capture("everyone").is_some());
    h.cleanup().await;
}

/// 跨平台非命令触发器（Keyword / Regex / Suffix）直接基于 Event 匹配，不依赖 OneBot 解析。
#[tokio::test]
async fn cross_platform_non_command_triggers_match_event_directly() {
    let h = NativeHarness::new("cross-platform-triggers").await;
    h.set_plugin_cfg(|c| c).await;
    let capture = Arc::new(CaptureNativeHandler {
        label: "kw".into(),
        order: h.order.clone(),
        captured: Default::default(),
        args: Default::default(),
        command_context: Default::default(),
        err: false,
    });
    h.host.trigger_registry().register(
        Trigger::new(
            TriggerType::Keyword,
            "活动公告",
            "",
            true,
            false,
            capture.clone(),
        )
        .plugin_name(&h.plugin),
    );
    h.natives.lock().unwrap().push(("kw".into(), capture));

    let event = native_private(
        "discord",
        "bot-discord",
        "discord-user-abc",
        "msg-discord-1",
        "刚看到活动公告更新了",
    );
    let outcome = h.dispatch(&event).await;
    assert!(outcome.matched);
    assert!(outcome.blocked);
    assert_eq!(h.capture("kw").unwrap(), event);
    h.cleanup().await;
}

/// 插件级准入范围与权限门控：命中前的 plugin 门控必须同样作用于接收 Event 的指令。
#[tokio::test]
async fn command_runtime_scope_and_permission_gate() {
    use nuono_app::plugin_scope::{PluginAccessScope, PluginScopeMode};

    // 私聊范围关闭（direct_scope=none）=> 私聊消息跳过。
    let h = NativeHarness::new("scope_gate").await;
    h.register_native("ping", true, false);
    h.db.save_plugin_access_scope(
        &h.plugin,
        &PluginAccessScope {
            group_scope: PluginScopeMode::Selected,
            direct_scope: PluginScopeMode::None,
            ..PluginAccessScope::default()
        },
    )
    .await
    .unwrap();
    let res = h
        .dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
        .await;
    assert!(!res.matched);
    assert!(h.capture("ping").is_none());

    // 群聊范围为定向开放且未加入该群 => 跳过；加入该群后放行。
    let mut group_evt = native_private("qq", "bot", "u-1", "m-2", "ping");
    group_evt["message_type"] = json!("group");
    group_evt["group_id"] = json!("g-scope-1");
    assert!(!h.dispatch(&group_evt).await.matched);
    assert!(h.capture("ping").is_none());

    let group =
        h.db.ensure_group(
            &nuono_storage::groups::GroupIdentity::onebot("g-scope-1"),
            "测试群",
        )
        .await
        .unwrap();
    h.db.save_plugin_access_scope(
        &h.plugin,
        &PluginAccessScope {
            group_scope: PluginScopeMode::Selected,
            direct_scope: PluginScopeMode::None,
            allowed_group_ids: vec![group.id],
            ..PluginAccessScope::default()
        },
    )
    .await
    .unwrap();
    assert!(h.dispatch(&group_evt).await.matched);
    assert!(h.capture("ping").is_some());
    h.cleanup().await;

    // 权限门槛高于调用者 => 跳过。
    let h = NativeHarness::new("perm_gate").await;
    h.set_plugin_cfg(|c| c.min_permission(PermissionLevel::BotAdmin))
        .await;
    h.register_native("ping", true, false);
    assert!(
        !h.dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
            .await
            .matched
    );
    assert!(h.capture("ping").is_none());
    h.cleanup().await;
}

/// Event 处理器 返回错误仍按 block 阻断：后续触发器（legacy Message）不得执行。
#[tokio::test]
async fn event_handler_error_still_blocks() {
    let h = NativeHarness::new("errblock").await;
    h.register_native("ping", true, true);
    h.register_message_legacy(true, 10);

    let result = h
        .dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
        .await;
    assert!(result.blocked, "block=true 的 Event 处理器 出错必须阻断");
    assert_eq!(
        h.legacy_count.load(Ordering::SeqCst),
        0,
        "阻断后 legacy 触发器不得执行"
    );
    h.cleanup().await;
}

/// native 与 legacy 触发器并存且按 priority 确定性执行。
#[tokio::test]
async fn native_and_legacy_dispatch_in_priority_order() {
    let h = NativeHarness::new("order").await;
    // Message 触发器（priority 1）先于 native（priority 2）执行。
    h.register_message_legacy(false, 1);
    h.register_native("ping", false, false);

    let result = h
        .dispatch(&native_private("qq", "bot", "u-1", "m-1", "ping"))
        .await;
    assert!(result.matched);
    let order = h.order.lock().unwrap().clone();
    assert_eq!(
        order,
        vec!["message", "ping"],
        "priority 小者先执行，native/legacy 可并存且顺序确定"
    );
    h.cleanup().await;
}

#[test]
fn rule_priority_order_preserves_prefix_signed_values_and_stable_ties() {
    let handler = Arc::new(CountingTriggerHandler {
        count: Arc::new(AtomicUsize::new(0)),
    });
    let mut matches: Vec<_> = [
        ("early-rule", "", -100),
        ("large-rule", "", 400),
        ("tie-first", "", 3),
        ("prefixed", "/", 400),
        ("negative-rule", "", -10),
        ("tie-second", "", 3),
    ]
    .into_iter()
    .map(|(name, prefix, rule_priority)| TriggerResult {
        trigger: Arc::new(
            Trigger::new(
                TriggerType::Command,
                name,
                prefix,
                false,
                false,
                handler.clone(),
            )
            .priority(rule_priority),
        ),
        match_data: MatchData::default(),
        command_text: String::new(),
    })
    .collect();

    matches.sort_by_key(TriggerResult::priority_key);
    assert_eq!(
        matches
            .iter()
            .map(|result| result.trigger.pattern.as_str())
            .collect::<Vec<_>>(),
        vec![
            "prefixed",
            "early-rule",
            "negative-rule",
            "tie-first",
            "tie-second",
            "large-rule"
        ]
    );
}

#[tokio::test]
async fn cross_plugin_dispatch_uses_rule_priority_and_preserves_block() {
    let h = NativeHarness::new("rule-priority").await;
    h.set_plugin_cfg(|config| config).await;
    let peer_name = format!("{}Peer", h.plugin);
    let peer_config = ServicePolicy::new(&peer_name).area(PluginArea::All);
    h.host.register_plugin_config(peer_config).await;

    for (plugin_name, label, rule_priority, block) in [
        (h.plugin.as_str(), "late", 400, false),
        (peer_name.as_str(), "early", -100, false),
        (h.plugin.as_str(), "middle", -10, true),
    ] {
        let handler = Arc::new(CaptureNativeHandler {
            label: label.into(),
            order: h.order.clone(),
            captured: Default::default(),
            args: Default::default(),
            command_context: Default::default(),
            err: false,
        });
        h.host.trigger_registry().register_command(
            crate::core::command::Command::new("ping", handler)
                .plugin(plugin_name)
                .priority(rule_priority)
                .block(block),
        );
    }

    let event = native_private("qq", "bot", "u-1", "m-1", "ping");
    let result = h.dispatch(&event).await;
    assert!(result.matched && result.blocked);
    assert_eq!(*h.order.lock().unwrap(), vec!["early", "middle"]);
    h.cleanup().await;
}

#[tokio::test]
async fn leading_bot_mention_is_stripped_for_command_routing_and_to_me_check() {
    let h = NativeHarness::new("leading-at-bot").await;
    h.set_plugin_cfg(|config| config.prefix(["/demo"])).await;
    let handler = Arc::new(CaptureNativeHandler {
        label: "ping".into(),
        order: h.order.clone(),
        captured: Default::default(),
        args: Default::default(),
        command_context: Default::default(),
        err: false,
    });
    h.host.trigger_registry().register_command(
        crate::core::command::Command::new("ping", handler.clone())
            .plugin(&h.plugin)
            .to_me(true),
    );

    // OneBot 群聊 @机器人 + 插件前缀 + 指令
    let onebot_at = serde_json::json!({
        "post_type": "message",
        "platform": "onebot",
        "message_type": "group",
        "self_id": 10000,
        "group_id": 200,
        "user_id": 42,
        "message_id": 1,
        "raw_message": "[CQ:at,qq=10000] /demo ping hello",
        "message": [
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": " /demo ping hello"}}
        ]
    });
    let matched = h.dispatch(&onebot_at).await;
    assert!(matched.matched);
    assert_eq!(handler.args.lock().unwrap().as_deref(), Some("hello"));

    // 纯文本伪造 @机器人ID（无真实 at 段）不能剥离也不能命中 to_me
    let spoofed = serde_json::json!({
        "post_type": "message",
        "platform": "onebot",
        "message_type": "group",
        "self_id": 10000,
        "group_id": 200,
        "user_id": 42,
        "message_id": 2,
        "raw_message": "@10000 /demo ping hello",
        "message": [
            {"type": "text", "data": {"text": "@10000 /demo ping hello"}}
        ]
    });
    assert!(!h.dispatch(&spoofed).await.matched);

    // QQ 官方 GROUP_AT_MESSAGE_CREATE（已补 bot At 段，正文带前导空格）
    let qq_at = serde_json::json!({
        "post_type": "message",
        "platform": "qq_official",
        "message_type": "group",
        "sub_type": "group_at_message_create",
        "self_id": 8447102277510368683_i64,
        "group_id": "GROUP_OPENID",
        "user_id": "USER_OPENID",
        "message_id": "qq-m-1",
        "route": {"platform": "qq_official", "instance_id": "qq-1", "bot_self_id": "102030"},
        "raw_message": " /demo ping qq",
        "message": [
            {"type": "at", "data": {"qq": "102030"}},
            {"type": "text", "data": {"text": " /demo ping qq"}}
        ]
    });
    let qq_matched = h.dispatch(&qq_at).await;
    assert!(qq_matched.matched);
    assert_eq!(handler.args.lock().unwrap().as_deref(), Some("qq"));
    assert_eq!(*h.order.lock().unwrap(), vec!["ping", "ping"]);

    h.cleanup().await;
}

#[tokio::test]
async fn command_chat_scope_and_live_permission_gate_dispatch() {
    use nuono_plugin::{CommandChatScope, CommandPolicyPatch};

    let h = NativeHarness::new("cmd_policy").await;
    h.set_plugin_cfg(|config| config).await;
    h.register_native("ping", true, false);

    let private_evt = native_private("onebot", "bot", "u-1", "m-1", "ping");
    let group_evt = json!({
        "platform": "onebot",
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "self_id": "bot",
        "group_id": "g-1",
        "user_id": "u-1",
        "message_id": "m-2",
        "raw_message": "ping",
        "message": [{ "type": "text", "data": { "text": "ping" } }],
        "sender": { "user_id": "u-1", "nickname": "tester", "role": "member" },
        "route": { "platform": "onebot", "instance_id": "onebot", "bot_self_id": "bot" },
        "raw": { "event_id": "m-2", "platform": "onebot" },
    });

    // 1. 默认 All 场景：群聊和私聊均可触发。
    assert!(h.dispatch(&private_evt).await.matched);
    assert!(h.dispatch(&group_evt).await.matched);

    // 2. 运行期热收窄为仅私聊：群聊跳过、私聊放行。
    h.host
        .trigger_registry()
        .update_command_policy_scoped(
            Some(&h.plugin),
            None,
            "ping",
            CommandPolicyPatch {
                enabled: None,
                permission: None,
                chat_scope: Some(CommandChatScope::PrivateOnly),
            },
        )
        .unwrap();
    assert!(!h.dispatch(&group_evt).await.matched);
    assert!(h.dispatch(&private_evt).await.matched);

    // 3. 运行期热切为仅群聊：私聊跳过、群聊放行。
    h.host
        .trigger_registry()
        .update_command_policy_scoped(
            Some(&h.plugin),
            None,
            "ping",
            CommandPolicyPatch {
                enabled: None,
                permission: None,
                chat_scope: Some(CommandChatScope::GroupOnly),
            },
        )
        .unwrap();
    assert!(!h.dispatch(&private_evt).await.matched);
    assert!(h.dispatch(&group_evt).await.matched);

    // 4. 运行期热提升指令权限为 BotAdmin：普通用户群聊也被拦截。
    h.host
        .trigger_registry()
        .update_command_policy_scoped(
            Some(&h.plugin),
            None,
            "ping",
            CommandPolicyPatch {
                enabled: None,
                permission: Some(PermissionLevel::BotAdmin),
                chat_scope: Some(CommandChatScope::All),
            },
        )
        .unwrap();
    assert!(!h.dispatch(&private_evt).await.matched);
    assert!(!h.dispatch(&group_evt).await.matched);

    h.cleanup().await;
}
