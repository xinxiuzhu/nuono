//! 通知事件分流、老插件默认防误触与事件总线派发的端到端契约测试。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use nuono_adapter_fixture::FixtureAdapter;
use nuono_plugin::api::waiter::{WaitManager, WaitScope};
use nuono_plugin::{
    MountedLifecycle, MountedPlugin, Plugin, PluginContext, PluginDescriptor, PluginEventFilter,
    PluginResponse,
};
use nuono_runtime::config::PluginConfigManager;
use nuono_runtime::core::event_bus::{
    Event as BusEvent, EventBus, EventHandler as BusEventHandler, EventResult, EventType,
};
use nuono_runtime::core::paths::Paths;
use nuono_runtime::core::plugin_host::PluginHost;
use nuono_runtime::core::{
    ApiClient, CommandDispatchServices, EventHandler, EventKernel, EventKernelPipeline,
    FilterHandler, FrameworkControl, PermissionManager, RuntimeBotRoute, TaskExecutor,
};
use nuono_runtime::domain::{ConversationRef, NoticeKind};
use nuono_runtime::plugin::{Event as PluginEvent, LoadedPlugin};
use nuono_runtime::{ConfigManager, Database};
use serde_json::json;
use tokio::sync::mpsc;

struct RecordingNoticeBus {
    notices: Arc<AtomicUsize>,
    messages: Arc<AtomicUsize>,
}

#[async_trait]
impl BusEventHandler for RecordingNoticeBus {
    async fn handle(&self, event: &BusEvent) -> anyhow::Result<EventResult> {
        match event.event_type {
            EventType::NoticeReceived => {
                self.notices.fetch_add(1, Ordering::SeqCst);
            }
            EventType::MessageReceived => {
                self.messages.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(EventResult::Continue)
    }

    fn event_types(&self) -> Vec<EventType> {
        vec![EventType::NoticeReceived, EventType::MessageReceived]
    }
}

#[derive(Debug, Clone)]
struct CapturedNotice {
    kind: Option<NoticeKind>,
    actor: Option<String>,
    target: Option<String>,
    group: Option<String>,
}

struct MessageOnlyPlugin {
    calls: Arc<AtomicUsize>,
}

struct MessageOnlyLifecycle(Arc<AtomicUsize>);

#[async_trait]
impl MountedLifecycle for MessageOnlyLifecycle {
    async fn on_event(&self, _event: &PluginEvent) -> nuono_runtime::error::Result<PluginResponse> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(PluginResponse::Continue)
    }
}

#[async_trait]
impl Plugin for MessageOnlyPlugin {
    fn describe(&self) -> PluginDescriptor {
        // 不显式配置 event_filter：必须默认仅接收 MESSAGES，绝不误收 Notice。
        PluginDescriptor::new("legacy-message-only", "1.0.0", "默认纯消息插件")
    }

    async fn mount(&self, _ctx: PluginContext) -> nuono_runtime::error::Result<MountedPlugin> {
        Ok(MountedPlugin::new().with_lifecycle(MessageOnlyLifecycle(self.calls.clone())))
    }
}

struct NoticeSubscriberPlugin {
    captured: Arc<Mutex<Vec<CapturedNotice>>>,
}

struct NoticeSubscriberLifecycle(Arc<Mutex<Vec<CapturedNotice>>>);

#[async_trait]
impl MountedLifecycle for NoticeSubscriberLifecycle {
    async fn on_event(&self, event: &PluginEvent) -> nuono_runtime::error::Result<PluginResponse> {
        let group = match event.conversation_ref() {
            Some(ConversationRef::Group { group }) => Some(group.value().as_str().to_owned()),
            _ => event.group_id_str(),
        };
        self.0.lock().unwrap().push(CapturedNotice {
            kind: event.notice_kind().cloned(),
            actor: event.operator_id_str(),
            target: event.target_id_str(),
            group,
        });
        Ok(PluginResponse::Continue)
    }
}

#[async_trait]
impl Plugin for NoticeSubscriberPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("notice-subscriber", "1.0.0", "显式订阅通知插件")
            .event_filter(PluginEventFilter::NOTICES)
    }

    async fn mount(&self, _ctx: PluginContext) -> nuono_runtime::error::Result<MountedPlugin> {
        Ok(MountedPlugin::new().with_lifecycle(NoticeSubscriberLifecycle(self.captured.clone())))
    }
}

struct TestHarness {
    kernel: EventKernel,
    event_bus: Arc<EventBus>,
    wait_manager: Arc<WaitManager>,
    plugin_host: Arc<PluginHost>,
    db: Database,
    root: std::path::PathBuf,
}

impl TestHarness {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("nuono-notice-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let db = nuono_runtime::test_support::test_db(1).await;
        let config = Arc::new(
            ConfigManager::load(Some(root.join("nuono.toml")))
                .await
                .unwrap(),
        );
        let event_bus = Arc::new(EventBus::new());
        let permission_manager = Arc::new(PermissionManager::new(db.clone()));
        let wait_manager = Arc::new(WaitManager::new());
        let plugin_config_manager = Arc::new(PluginConfigManager::with_database(
            root.join("plugin-config"),
            db.clone(),
        ));
        let plugin_host = PluginHost::new(
            db.clone(),
            event_bus.clone(),
            permission_manager.clone(),
            Paths::with_root(&root),
            wait_manager.clone(),
            FrameworkControl::new(),
            plugin_config_manager,
        )
        .await
        .unwrap();
        let filter_handler = Arc::new(FilterHandler::new(db.clone()));
        let mut event_handler = EventHandler::new(
            db.clone(),
            CommandDispatchServices {
                trigger_registry: plugin_host.trigger_registry(),
                cooldown: plugin_host.cooldown_tracker.clone(),
                stats: plugin_host.command_stats.clone(),
            },
            permission_manager.clone(),
            event_bus.clone(),
            wait_manager.clone(),
            Arc::new(ApiClient::new()),
        );
        event_handler.set_plugin_host(plugin_host.clone());
        let core_commands = Arc::new(
            nuono_runtime::core_commands::CoreCommands::new(
                config.clone(),
                permission_manager.clone(),
                nuono_runtime::SystemMonitor::new(),
            )
            .with_status_source(db.clone(), plugin_host.clone(), root.join("data")),
        );
        let kernel = EventKernel::new(
            db.clone(),
            event_bus.clone(),
            permission_manager,
            plugin_host.clone(),
            Arc::new(TaskExecutor::new(1)),
            config,
            EventKernelPipeline {
                filter_handler,
                wait_manager: wait_manager.clone(),
                event_handler: Arc::new(event_handler),
                adapter: Arc::new(FixtureAdapter),
                core_commands,
            },
        );
        Self {
            kernel,
            event_bus,
            wait_manager,
            plugin_host,
            db,
            root,
        }
    }

    async fn cleanup(self) {
        drop(self.kernel);
        let _ = self.db.shutdown().await;
        let _ = tokio::fs::remove_dir_all(&self.root).await;
    }
}

#[tokio::test]
async fn notice_pipeline_dispatches_to_opt_in_plugins_and_protects_default_message_plugins() {
    let h = TestHarness::new().await;
    let legacy_calls = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let bus_notices = Arc::new(AtomicUsize::new(0));
    let bus_messages = Arc::new(AtomicUsize::new(0));

    h.event_bus.subscribe(Arc::new(RecordingNoticeBus {
        notices: bus_notices.clone(),
        messages: bus_messages.clone(),
    }));
    h.plugin_host
        .init_with_plugins(vec![
            LoadedPlugin::new(MessageOnlyPlugin {
                calls: legacy_calls.clone(),
            }),
            LoadedPlugin::new(NoticeSubscriberPlugin {
                captured: captured.clone(),
            }),
        ])
        .await
        .unwrap();
    let sub_cfg = h
        .plugin_host
        .get_plugin_config("notice-subscriber")
        .await
        .expect("notice-subscriber config registered");
    assert!(sub_cfg.enabled, "notice-subscriber should be enabled");

    // 预先在同群登记一个等待会话，确认 Notice 不会抢占或消费用户的等待回复。
    let wait_rx = h
        .wait_manager
        .try_register_scoped_wait(
            "wait-session-1".into(),
            std::time::Duration::from_secs(30),
            WaitScope {
                bot_id: 10000,
                user_id: "20001".into(),
                group_id: Some("30001".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let (tx, _rx) = mpsc::channel(8);
    let route = RuntimeBotRoute::new("onebot", "inst-1", "10000");

    // 1. 戳一戳通知（无 event_id）
    let poke = json!({
        "post_type": "notice",
        "notice_type": "notify",
        "sub_type": "poke",
        "self_id": 10000,
        "group_id": 30001,
        "user_id": 20001,
        "target_id": 10000,
        "time": 1700000001
    });
    let res = h
        .kernel
        .process_runtime_post_event_with_route(
            10000,
            &poke.to_string(),
            poke,
            tx.clone(),
            Some(&route),
        )
        .await
        .unwrap();
    assert!(!res.is_message);
    assert!(!res.blocked);

    // 2. 无 user_id 的系统类自定义通知（确认不再因缺 user_id 报错）
    let no_user_notice = json!({
        "post_type": "notice",
        "notice_type": "group_name_changed",
        "self_id": 10000,
        "group_id": 30001,
        "time": 1700000002
    });
    let res = h
        .kernel
        .process_runtime_post_event_with_route(
            10000,
            &no_user_notice.to_string(),
            no_user_notice,
            tx.clone(),
            Some(&route),
        )
        .await
        .unwrap();
    assert!(!res.blocked);

    // 3. 验证结果：老插件零误触、等待会话未被消费、显式订阅插件收到强类型通知、事件总线仅发 NoticeReceived。
    assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);
    assert!(wait_rx.is_active());
    assert_eq!(bus_notices.load(Ordering::SeqCst), 2);
    assert_eq!(bus_messages.load(Ordering::SeqCst), 0);

    let items = captured.lock().unwrap().clone();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, Some(NoticeKind::Poke));
    assert_eq!(items[0].actor.as_deref(), Some("20001"));
    assert_eq!(items[0].target.as_deref(), Some("10000"));
    assert_eq!(items[0].group.as_deref(), Some("30001"));
    assert!(matches!(
        items[1].kind,
        Some(NoticeKind::Custom { ref kind, .. }) if kind == "group_name_changed"
    ));

    // 4. 群被拉入黑名单后，Filter 必须拦截通知，不再进入插件或事件总线。
    nuono_storage::security::add_blacklist(&h.db, "group", "30001", None)
        .await
        .unwrap();
    let blocked_join = json!({
        "post_type": "notice",
        "notice_type": "group_increase",
        "sub_type": "approve",
        "self_id": 10000,
        "group_id": 30001,
        "user_id": 20002,
        "operator_id": 20001,
        "time": 1700000003
    });
    let res = h
        .kernel
        .process_runtime_post_event_with_route(
            10000,
            &blocked_join.to_string(),
            blocked_join,
            tx,
            Some(&route),
        )
        .await
        .unwrap();
    assert!(res.blocked);
    assert_eq!(captured.lock().unwrap().len(), 2);
    assert_eq!(bus_notices.load(Ordering::SeqCst), 2);

    drop(wait_rx);
    h.cleanup().await;
}
