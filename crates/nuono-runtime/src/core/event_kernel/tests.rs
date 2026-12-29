//! 事件内核阶段编排、回复目标路由与平台投影单元测试。

use super::*;
use crate::core::platform::{MessageType, UnifiedMessage, UnifiedSegment};
use crate::core::runtime_outbound::send_runtime_action;
use crate::core::runtime_projection;
use std::sync::Mutex;

struct RecordingRuntimeStage {
    stage: RuntimeEventStage,
    entered: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl RuntimeEventStageHandler for RecordingRuntimeStage {
    fn stage(&self) -> RuntimeEventStage {
        self.stage
    }

    async fn handle(&self, _: &mut RuntimeEventContext) -> Result<()> {
        self.entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn framework_agent_prefix_reaches_agent_with_enabled_or_disabled_slash_plugin() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = std::env::temp_dir().join(format!("nuono-agent-route-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = crate::test_support::test_db(1).await;
    let config = Arc::new(
        crate::config::ConfigManager::load(Some(root.join("nuono.toml")))
            .await
            .unwrap(),
    );
    let event_bus = Arc::new(EventBus::new());
    let permissions = Arc::new(PermissionManager::new(db.clone()));
    let waits = Arc::new(WaitManager::new());
    let host = PluginHost::new(
        db.clone(),
        event_bus.clone(),
        permissions.clone(),
        crate::core::Paths::with_root(&root),
        waits.clone(),
        crate::core::FrameworkControl::new(),
        Arc::new(crate::config::PluginConfigManager::new(
            root.join("plugins"),
        )),
    )
    .await
    .unwrap();
    let mut handler = EventHandler::new(
        db.clone(),
        crate::core::CommandDispatchServices {
            trigger_registry: host.trigger_registry(),
            cooldown: host.cooldown_tracker.clone(),
            stats: host.command_stats.clone(),
        },
        permissions.clone(),
        event_bus.clone(),
        waits.clone(),
        Arc::new(crate::core::ApiClient::new()),
    );
    handler.set_plugin_host(host.clone());
    let pipeline = EventKernelPipeline {
        filter_handler: Arc::new(FilterHandler::new(db.clone())),
        wait_manager: waits.clone(),
        event_handler: Arc::new(handler),
        adapter: Arc::new(nuono_adapter_fixture::FixtureAdapter),
        core_commands: Arc::new(crate::core_commands::CoreCommands::new(
            config.clone(),
            permissions.clone(),
            crate::SystemMonitor::new(),
        )),
    };
    let mut kernel = EventKernel::new(
        db.clone(),
        event_bus,
        permissions,
        host.clone(),
        Arc::new(TaskExecutor::new(1)),
        config,
        pipeline,
    );
    let agent_entered = Arc::new(AtomicUsize::new(0));
    // 只替换最终执行器计数，保留生产管线的路由、Filter、等待及核心入口；不调用模型。
    kernel.agent_runtime_stage = Arc::new(RecordingRuntimeStage {
        stage: RuntimeEventStage::AgentRuntime,
        entered: agent_entered.clone(),
    });
    for enabled in [true, false] {
        let mut slash = crate::core::ServicePolicy::new("SlashBridge").prefix(["/"]);
        slash.enabled = enabled;
        host.register_plugin_config(slash).await;
        let event = serde_json::json!({
            "post_type":"message", "message_type":"private", "sub_type":"friend",
            "time":1, "self_id":42, "user_id":7, "message_id":1,
            "raw_message":"/ai 问题", "message":[{"type":"text","data":{"text":"/ai 问题"}}],
            "sender":{"user_id":7,"nickname":"tester"}
        });
        let session = nuono_plugin::onebot::build_session_id(42, &event);
        let mut wait = waits.register_wait(session.clone(), std::time::Duration::from_secs(30));
        let (sender, _replies) = mpsc::channel(4);
        let result = kernel
            .process_runtime_post_event(42, &event.to_string(), event, sender)
            .await
            .unwrap();
        assert!(!result.blocked, "保留入口本身不冒充 block");
        assert!(matches!(
            wait.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        waits.cancel(&session);
    }
    assert_eq!(agent_entered.load(Ordering::SeqCst), 2);
    // 每次入口都只计数一次，即使核心入口绕过了插件分发。
    let activity = db.activity_report(Default::default()).await.unwrap();
    assert_eq!(activity.totals.messages, 2);
    assert_eq!(activity.totals.plugin_calls, 0);

    // 交互懒创建核验：同一私聊用户两次交互仅生成 1 条占位账号；群聊被动闲聊与机器人自回环绝不建号。
    let count_users = || async {
        use sea_orm::{ConnectionTrait, Statement};
        db.orm()
            .query_one_raw(Statement::from_string(
                db.backend(),
                "SELECT COUNT(*) AS n FROM nuono_users",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "n")
            .unwrap()
    };
    assert_eq!(count_users().await, 1);

    let group_chatter = serde_json::json!({
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "time": 2,
        "self_id": 42,
        "group_id": 99999,
        "user_id": 88888,
        "message_id": 2,
        "raw_message": "今天天气真不错",
        "message": [{"type": "text", "data": {"text": "今天天气真不错"}}],
        "sender": {"user_id": 88888, "nickname": "路人甲"}
    });
    let (tx_group, _) = mpsc::channel(4);
    kernel
        .process_runtime_post_event(42, &group_chatter.to_string(), group_chatter, tx_group)
        .await
        .unwrap();
    assert_eq!(count_users().await, 1, "群聊被动闲聊绝不能触发占位用户创建");

    let bot_self_echo = serde_json::json!({
        "post_type": "message",
        "message_type": "private",
        "sub_type": "friend",
        "time": 3,
        "self_id": 42,
        "user_id": 42,
        "message_id": 3,
        "raw_message": "/ai 自言自语",
        "message": [{"type": "text", "data": {"text": "/ai 自言自语"}}],
        "sender": {"user_id": 42, "nickname": "Bot"}
    });
    let (tx_self, _) = mpsc::channel(4);
    kernel
        .process_runtime_post_event(42, &bot_self_echo.to_string(), bot_self_echo, tx_self)
        .await
        .unwrap();
    assert_eq!(
        count_users().await,
        1,
        "机器人自身回环事件绝不能创建占位用户"
    );
    assert_eq!(activity.dau, 1);
    drop(kernel);
    drop(host);
    let _ = db.shutdown().await;
    let _ = tokio::fs::remove_dir_all(root).await;
}

struct RecordingActionSink {
    actions: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl RuntimeActionSink for RecordingActionSink {
    async fn send_action(&self, action: serde_json::Value) -> Result<()> {
        self.actions.lock().unwrap().push(action);
        Ok(())
    }
}

#[tokio::test]
async fn wait_reply_callback_uses_action_transport() {
    let sink = Arc::new(RecordingActionSink {
        actions: Mutex::new(Vec::new()),
    });
    let route = nuono_plugin::RuntimeBotRoute::new("telegram", "tg-1", "42");
    let transport: Arc<dyn ActionTransport> = Arc::new(
        crate::core::runtime_transport::SinkTransport::new(&route, 0, sink.clone()).unwrap(),
    );
    let event = serde_json::json!({
        "platform": "telegram",
        "message_type": "private",
        "user_id": 7,
        "self_id": 42,
        "route": route,
    });
    let action = serde_json::json!({
        "action": "send_msg",
        "params": {"message_type": "private", "user_id": 7, "message": "second reply"},
    });

    assert!(
        send_runtime_action(
            42,
            Some(&transport),
            None,
            &event,
            action,
            "PluginHostWaitReply",
        )
        .await
    );
    let actions = sink.actions.lock().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action"], "send_msg");
    assert_eq!(actions[0]["params"]["user_id"], 7);
    assert_eq!(
        actions[0]["params"]["message"][0]["data"]["text"],
        "second reply"
    );
}

#[test]
fn explicit_target_is_not_overwritten_by_reply_context() {
    let event = serde_json::json!({
        "platform": "qq_official",
        "message_type": "group",
        "user_id": "user-a",
        "group_id": "group-a",
        "openid": "user-a",
        "group_openid": "group-a",
        "message_id": "message-a",
        "event_id": "event-a"
    });
    let route = nuono_plugin::RuntimeBotRoute::new("qq_official", "qq-1", "app-1");
    let bot = crate::core::runtime_transport::route_identity(&route).unwrap();
    let actor = crate::domain::IdentityRef::new(
        crate::domain::Platform::QqOfficial,
        crate::domain::IdentityKind::User,
        crate::domain::IdentityScheme::OpenId,
        "user-a",
        Some("app-1"),
    )
    .unwrap();
    let group = crate::domain::ConversationRef::group(
        crate::domain::IdentityRef::new(
            crate::domain::Platform::QqOfficial,
            crate::domain::IdentityKind::Group,
            crate::domain::IdentityScheme::OpenId,
            "group-a",
            Some("app-1"),
        )
        .unwrap(),
    )
    .unwrap();
    let domain = crate::domain::DomainEvent::new(
        "evt-1",
        crate::clock::db_now(),
        crate::clock::db_now(),
        bot,
        Some(actor.clone()),
        Some(group),
        crate::domain::DomainEventKind::Message(
            crate::domain::DomainMessage::new(
                "message-a",
                vec![crate::domain::MessageSegment::text("hi")],
                actor,
                event,
            )
            .unwrap(),
        ),
        serde_json::Value::Null,
    )
    .unwrap();
    let action = serde_json::json!({
        "action": "send_private_msg",
        "params": {
            "user_id": "user-b",
            "message": "private"
        }
    });
    let outbound =
        crate::core::runtime_outbound::runtime_action_to_outbound(&action, Some(&domain)).unwrap();
    let crate::domain::OutboundAction::SendMessage {
        target, reply_to, ..
    } = outbound
    else {
        panic!("应翻译为 SendMessage");
    };
    let crate::domain::DeliveryTarget::Actor { actor } = target else {
        panic!("显式私聊目标不应被当前群会话覆盖");
    };
    assert_eq!(actor.value().as_str(), "user-b");
    assert!(reply_to.is_none());
}

#[test]
fn qq_runtime_event_preserves_native_targets_and_numeric_bot_id() {
    let event = UnifiedEvent::Message(UnifiedMessage {
        message_id: "msg-1".to_string(),
        self_id: 123456,
        user_id: 11,
        group_id: Some(22),
        content: "hello".to_string(),
        message_type: MessageType::Group,
        sub_type: "normal".to_string(),
        sender: crate::core::platform::SenderInfo {
            user_id: "member-openid".to_string(),
            nickname: None,
            card: None,
            role: None,
        },
        time: 1,
        raw: serde_json::json!({
            "app_id": "123456",
            "openid": "member-openid",
            "group_openid": "group-openid",
            "event_id": "event-1",
            "qq_target_type": "group"
        }),
        segments: vec![UnifiedSegment::Text {
            text: "hello".to_string(),
        }],
    });

    let runtime = runtime_projection::unified_event_to_runtime_json("qq_official", &event);
    assert_eq!(runtime["self_id"], 123456);
    assert_eq!(runtime["user_id"], "member-openid");
    assert_eq!(runtime["group_id"], "group-openid");
    assert_eq!(runtime["event_id"], "event-1");
    assert_eq!(runtime["reply_context"]["openid"], "member-openid");
    assert_eq!(runtime["reply_context"]["group_openid"], "group-openid");
}
