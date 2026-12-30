use super::*;
use crate::{
    core::{Command, CommandHandler, MatchData},
    plugin::{Event, LoadedPlugin, Plugin, PluginResponse},
};
use sea_orm::TransactionTrait;
use serde_json::json;
use std::sync::Mutex;

struct WaitCommand {
    db: Database,
    release: Arc<tokio::sync::Notify>,
    seen: Arc<Mutex<Vec<String>>>,
}
#[async_trait::async_trait]
impl CommandHandler for WaitCommand {
    async fn handle(
        &self,
        bot: &nuono_plugin::api::Bot,
        _: &Event<'_>,
        data: MatchData,
    ) -> anyhow::Result<()> {
        if data.full_match == "ping" {
            self.seen.lock().unwrap().push("ping".into());
            bot.send("ping complete").await?;
        } else if data.full_match == "pool" {
            let transaction = self.db.orm().begin().await?;
            let receiver = bot.prepare_reply_wait(
                std::time::Duration::from_secs(5),
                nuono_plugin::ReplyWaitMode::Single,
            )?;
            bot.send("pool prompt").await?;
            self.release.notified().await;
            transaction.rollback().await?;
            let reply = receiver.receive(std::time::Duration::from_secs(5)).await?;
            self.seen
                .lock()
                .unwrap()
                .push(reply["raw_message"].as_str().unwrap().into());
            bot.send("pool complete").await?;
        } else {
            bot.send("prompt").await?;
            self.release.notified().await;
            let reply = bot
                .wait_for_reply_event(std::time::Duration::from_secs(5))
                .await?;
            self.seen.lock().unwrap().push(reply.event().text().into());
            bot.send("wait complete").await?;
        }
        Ok(())
    }
}
struct WaitPlugin {
    name: String,
    handler: Arc<WaitCommand>,
}
struct WaitLifecycle {
    name: String,
    handler: Arc<WaitCommand>,
}
#[async_trait::async_trait]
impl nuono_plugin::MountedLifecycle for WaitLifecycle {
    async fn on_event(&self, event: &Event) -> nuono_plugin::NuonoResult<PluginResponse> {
        if event.command_text() == "async" {
            return Ok(PluginResponse::WaitReply {
                reply_message: json!({"action":"send_msg", "params":{"message":"async prompt"}}),
                session_id: nuono_plugin::onebot::build_session_id(42, event.raw()),
                timeout_secs: 30,
                callback_id: "callback".into(),
                plugin_name: self.name.clone(),
                event_context: event.raw().clone(),
            });
        }
        Ok(PluginResponse::Continue)
    }
    async fn on_message(
        &self,
        _: &Event,
        _: &str,
        _: &str,
    ) -> nuono_plugin::NuonoResult<PluginResponse> {
        self.handler.seen.lock().unwrap().push("async reply".into());
        Ok(PluginResponse::Continue)
    }
}
#[async_trait::async_trait]
impl Plugin for WaitPlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        nuono_plugin::PluginDescriptor::new(&self.name, "1", "bounded dispatcher test")
            .prefix(["t"])
    }
    async fn mount(
        &self,
        _ctx: nuono_plugin::PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        Ok(nuono_plugin::MountedPlugin::new()
            .with_commands([
                Command::new("wait", self.handler.clone()),
                Command::new("ping", self.handler.clone()),
                Command::new("pool", self.handler.clone()),
            ])
            .with_lifecycle(WaitLifecycle {
                name: self.name.clone(),
                handler: self.handler.clone(),
            }))
    }
}
fn message(text: &str) -> InboundPostEvent {
    let event = json!({"post_type":"message", "message_type":"private", "sub_type":"friend",
        "time":1,"self_id":42,"user_id":7,"message_id":1,
        "sender":{"user_id":7,"nickname":"fixture"},
        "raw_message":text,"message":[{"type":"text","data":{"text":text}}]});
    InboundPostEvent {
        received_at: std::time::Instant::now(),
        receipt: None,
        bot_id: 42,
        text: event.to_string(),
        event,
        route: None,
    }
}

#[tokio::test]
async fn ordered_onebot_dispatch_delivers_early_queued_reply_without_running_business_concurrently()
{
    let root = std::env::temp_dir().join(format!("nuono-wait-dispatch-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = crate::test_support::test_db(1).await;
    let bus = Arc::new(EventBus::new());
    let permission = Arc::new(PermissionManager::new(db.clone()));
    let waits = Arc::new(WaitManager::new());
    let host = PluginHost::new(
        db.clone(),
        bus.clone(),
        permission.clone(),
        Paths::with_root(&root),
        waits.clone(),
        FrameworkControl::new(),
        Arc::new(crate::config::PluginConfigManager::with_database(
            root.join("plugin-config"),
            db.clone(),
        )),
    )
    .await
    .unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let plugin_name = format!("wait-{}", uuid::Uuid::new_v4().simple());
    host.init_with_plugins(vec![LoadedPlugin::new(WaitPlugin {
        name: plugin_name.clone(),
        handler: Arc::new(WaitCommand {
            db: db.clone(),
            release: release.clone(),
            seen: seen.clone(),
        }),
    })])
    .await
    .unwrap();
    // 该测试桩重点验证连续快速发送不同指令时的队列与语言偏好行为。
    // 触发准入限流逻辑由 trigger_control_host_tests 单独覆盖。
    host.set_unlimited_trigger_policy_for_test(&plugin_name);
    let mut handler = EventHandler::new(
        db.clone(),
        CommandDispatchServices {
            trigger_registry: host.trigger_registry(),
            cooldown: host.cooldown_tracker.clone(),
            stats: host.command_stats.clone(),
        },
        permission.clone(),
        bus.clone(),
        waits.clone(),
        Arc::new(ApiClient::new()),
    );
    handler.set_plugin_host(host.clone());
    let config = Arc::new(
        crate::config::ConfigManager::load(Some(root.join("nuono.toml")))
            .await
            .unwrap(),
    );
    let kernel = Arc::new(EventKernel::new(
        db.clone(),
        bus,
        permission.clone(),
        host.clone(),
        Arc::new(TaskExecutor::new(1)),
        config.clone(),
        EventKernelPipeline {
            filter_handler: Arc::new(FilterHandler::new(db.clone())),
            wait_manager: waits.clone(),
            event_handler: Arc::new(handler),
            adapter: Arc::new(nuono_adapter_fixture::FixtureAdapter),
            core_commands: Arc::new(crate::core_commands::CoreCommands::new(
                config,
                permission,
                crate::SystemMonitor::new(),
            )),
        },
    ));
    let (input, input_rx) = mpsc::channel(2);
    let (output, mut output_rx) = mpsc::channel(8);
    let task = tokio::spawn(run_ordered_events(kernel.clone(), input_rx, output));
    input.send(message("twait")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
        .await
        .unwrap()
        .unwrap();
    // 两条事件都在当前回调注册 SDK 等待会话之前到达。
    // 指令必须留在队列中，且注册等待会话时必须唤醒派发器重新尝试匹配该回复。
    input.send(message("tping")).await.unwrap();
    input.send(message("answer")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while input.capacity() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(waits.wait_count(), 0);
    release.notify_one();
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(seen.lock().unwrap().as_slice(), &["answer", "ping"]);
    assert_eq!(waits.wait_count(), 0);

    // 准入检查需要获取数据库连接，而连接池中唯一的连接正被当前活跃回调占用。
    // 独立等待通道等待连接池时，当前回调必须能继续推进并释放连接，避免死锁。
    input.send(message("tpool")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
        .await
        .unwrap()
        .unwrap();
    input.send(message("pool answer")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while input.capacity() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &["answer", "ping", "pool answer"]
    );

    // WaitReply 等待循环绑定在发起它的那条 OneBot 连接上。
    // 断开该接收端会自动取消等待注册，防止重连后的新消息被喂给旧连接的回调。
    input.send(message("tasync")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waits.wait_count(), 1);
    drop(output_rx);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while waits.wait_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    let (reconnect, reconnect_rx) = mpsc::channel(2);
    let (output, mut replies) = mpsc::channel(2);
    let task = tokio::spawn(run_ordered_events(kernel, reconnect_rx, output));
    reconnect.send(message("tping")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &["answer", "ping", "pool answer", "ping"]
    );
    task.abort();
    let _ = task.await;
    host.shutdown().await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn onebot_cross_group_concurrency_does_not_block_fast_groups_and_preserves_same_group_order()
{
    struct LaneProbeCommand {
        slow_release: Arc<tokio::sync::Notify>,
        slow_entered: Arc<tokio::sync::Notify>,
        events: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl CommandHandler for LaneProbeCommand {
        async fn handle(
            &self,
            bot: &nuono_plugin::api::Bot,
            event: &Event<'_>,
            data: MatchData,
        ) -> anyhow::Result<()> {
            let group_id = event.group_id().unwrap_or(0);
            if data.full_match == "slow" {
                self.slow_entered.notify_one();
                self.slow_release.notified().await;
                self.events.lock().unwrap().push(format!("slow:{group_id}"));
                bot.send(format!("slow:{group_id}")).await?;
            } else {
                self.events.lock().unwrap().push(format!("fast:{group_id}"));
                bot.send(format!("fast:{group_id}")).await?;
            }
            Ok(())
        }
    }

    struct LaneProbePlugin {
        name: String,
        handler: Arc<LaneProbeCommand>,
    }

    #[async_trait::async_trait]
    impl Plugin for LaneProbePlugin {
        fn describe(&self) -> nuono_plugin::PluginDescriptor {
            nuono_plugin::PluginDescriptor::new(&self.name, "1", "lane concurrency test")
                .prefix(["c"])
        }

        async fn mount(
            &self,
            _ctx: nuono_plugin::PluginContext,
        ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
            Ok(nuono_plugin::MountedPlugin::new().with_commands([
                Command::new("slow", self.handler.clone()),
                Command::new("fast", self.handler.clone()),
            ]))
        }
    }

    let group_msg = |group_id: i64, user_id: i64, text: &str| {
        let event = json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "time": 1,
            "self_id": 42,
            "group_id": group_id,
            "user_id": user_id,
            "message_id": 1,
            "sender": {"user_id": user_id, "nickname": "fixture", "role": "member"},
            "raw_message": text,
            "message": [{"type": "text", "data": {"text": text}}]
        });
        InboundPostEvent {
            received_at: std::time::Instant::now(),
            receipt: None,
            bot_id: 42,
            text: event.to_string(),
            event,
            route: None,
        }
    };

    let root = std::env::temp_dir().join(format!("nuono-lane-test-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = crate::test_support::test_db(4).await;
    let bus = Arc::new(EventBus::new());
    let permission = Arc::new(PermissionManager::new(db.clone()));
    let waits = Arc::new(WaitManager::new());
    let host = PluginHost::new(
        db.clone(),
        bus.clone(),
        permission.clone(),
        Paths::with_root(&root),
        waits.clone(),
        FrameworkControl::new(),
        Arc::new(crate::config::PluginConfigManager::with_database(
            root.join("plugin-config"),
            db.clone(),
        )),
    )
    .await
    .unwrap();
    let slow_release = Arc::new(tokio::sync::Notify::new());
    let slow_entered = Arc::new(tokio::sync::Notify::new());
    let events = Arc::new(Mutex::new(Vec::new()));
    let plugin_name = format!("lane-{}", uuid::Uuid::new_v4().simple());
    host.init_with_plugins(vec![LoadedPlugin::new(LaneProbePlugin {
        name: plugin_name.clone(),
        handler: Arc::new(LaneProbeCommand {
            slow_release: slow_release.clone(),
            slow_entered: slow_entered.clone(),
            events: events.clone(),
        }),
    })])
    .await
    .unwrap();
    host.set_unlimited_trigger_policy_for_test(&plugin_name);
    let mut handler = EventHandler::new(
        db.clone(),
        CommandDispatchServices {
            trigger_registry: host.trigger_registry(),
            cooldown: host.cooldown_tracker.clone(),
            stats: host.command_stats.clone(),
        },
        permission.clone(),
        bus.clone(),
        waits.clone(),
        Arc::new(ApiClient::new()),
    );
    handler.set_plugin_host(host.clone());
    let config = Arc::new(
        crate::config::ConfigManager::load(Some(root.join("nuono.toml")))
            .await
            .unwrap(),
    );
    let kernel = Arc::new(EventKernel::new(
        db.clone(),
        bus,
        permission.clone(),
        host.clone(),
        Arc::new(TaskExecutor::new(4)),
        config.clone(),
        EventKernelPipeline {
            filter_handler: Arc::new(FilterHandler::new(db.clone())),
            wait_manager: waits,
            event_handler: Arc::new(handler),
            adapter: Arc::new(nuono_adapter_fixture::FixtureAdapter),
            core_commands: Arc::new(crate::core_commands::CoreCommands::new(
                config,
                permission,
                crate::SystemMonitor::new(),
            )),
        },
    ));
    let (input, input_rx) = mpsc::channel(16);
    let (output, mut output_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_ordered_events(kernel, input_rx, output));

    // 1. 群 1001 进入阻塞慢回调。
    input.send(group_msg(1001, 1, "cslow")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), slow_entered.notified())
        .await
        .expect("群 1001 慢回调应已进入执行");

    // 2. 同时向群 1001（同群）和群 1002、1003（异群）发送快指令。
    input.send(group_msg(1001, 2, "cfast")).await.unwrap();
    input.send(group_msg(1002, 3, "cfast")).await.unwrap();
    input.send(group_msg(1003, 4, "cfast")).await.unwrap();

    // 3. 在群 1001 尚未释放前，群 1002 与 1003 必须立即完成回复，而群 1001 的 cfast 必须等待 cslow。
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
            .await
            .expect("异群快指令不得被群 1001 慢回调阻塞")
            .unwrap();
    }
    {
        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(recorded.iter().any(|s| s == "fast:1002"));
        assert!(recorded.iter().any(|s| s == "fast:1003"));
        assert!(!recorded.iter().any(|s| s.ends_with(":1001")));
    }

    // 4. 释放群 1001 慢回调后，同群顺序必须严格为 slow:1001 在 fast:1001 之前。
    slow_release.notify_one();
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), output_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let recorded = events.lock().unwrap().clone();
    let slow_pos = recorded.iter().position(|s| s == "slow:1001").unwrap();
    let fast_pos = recorded.iter().position(|s| s == "fast:1001").unwrap();
    assert!(
        slow_pos < fast_pos,
        "同群消息必须严格保序，实际顺序: {recorded:?}"
    );

    task.abort();
    let _ = task.await;
    host.shutdown().await.unwrap();
    drop(host);
    db.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(root).await;
}
