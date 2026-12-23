use super::*;
use tokio::sync::Notify;

#[derive(Default)]
struct Probe {
    block_load: std::sync::atomic::AtomicBool,
    load_release: Notify,
    bus_calls: AtomicUsize,
    block_command: std::sync::atomic::AtomicBool,
    tool_entered: Notify,
    disable_observed: AtomicUsize,
    entered: Notify,
    background_started: Notify,
    events: AtomicUsize,
    cancelled: AtomicUsize,
    background_cancelled: AtomicUsize,
    config_calls: AtomicUsize,
    config_value: AtomicUsize,
    command_calls: AtomicUsize,
    load_calls: AtomicUsize,
    enable_calls: AtomicUsize,
}
struct DropCount(Arc<Probe>, bool);
impl Drop for DropCount {
    fn drop(&mut self) {
        let counter = if self.1 {
            &self.0.background_cancelled
        } else {
            &self.0.cancelled
        };
        counter.fetch_add(1, Ordering::SeqCst);
    }
}
struct IsolatedPlugin {
    name: String,
    prefix: String,
    probe: Arc<Probe>,
    hang_event: bool,
    hang_config: bool,
    hang_disable: bool,
}
struct CommandProbe(Arc<Probe>);
#[async_trait::async_trait]
impl CommandHandler for CommandProbe {
    async fn handle(
        &self,
        _: &nuono_plugin::api::Bot,
        _: &Event<'_>,
        _: MatchData,
    ) -> anyhow::Result<()> {
        self.0.command_calls.fetch_add(1, Ordering::SeqCst);
        if self.0.block_command.load(Ordering::SeqCst) {
            let _dropped = DropCount(self.0.clone(), false);
            self.0.entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}
struct BusProbe(Arc<Probe>);
#[async_trait::async_trait]
impl crate::core::event_bus::EventHandler for BusProbe {
    fn event_types(&self) -> Vec<crate::core::event_bus::EventType> {
        vec![crate::core::event_bus::EventType::BotConnected]
    }
    async fn handle(
        &self,
        _: &crate::core::event_bus::Event,
    ) -> anyhow::Result<crate::core::event_bus::EventResult> {
        self.0.bus_calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::core::event_bus::EventResult::Continue)
    }
}
struct ToolProbe(Arc<Probe>);
#[async_trait::async_trait]
impl AgentTool for ToolProbe {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "pending lifecycle probe"
    }
    async fn call(&self, _: AgentToolContext, _: Value) -> Result<Value> {
        let _dropped = DropCount(self.0.clone(), false);
        self.0.tool_entered.notify_one();
        std::future::pending().await
    }
}
struct IsolatedLifecycle {
    probe: Arc<Probe>,
    hang_event: bool,
    hang_config: bool,
    hang_disable: bool,
}

#[async_trait::async_trait]
impl nuono_plugin::MountedLifecycle for IsolatedLifecycle {
    async fn on_enable(&mut self) -> nuono_plugin::NuonoResult<()> {
        self.probe.enable_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn on_event(&self, _: &Event) -> nuono_plugin::NuonoResult<PluginResponse> {
        self.probe.events.fetch_add(1, Ordering::SeqCst);
        if self.hang_event {
            let _dropped = DropCount(self.probe.clone(), false);
            self.probe.entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(PluginResponse::Stop)
    }
    async fn on_config_changed(&mut self, config: &Value) -> nuono_plugin::NuonoResult<()> {
        self.probe.config_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_config {
            self.probe.entered.notify_one();
            std::future::pending::<()>().await;
        }
        self.probe
            .config_value
            .store(config["count"].as_u64().unwrap() as usize, Ordering::SeqCst);
        Ok(())
    }
    async fn on_disable(&mut self) -> nuono_plugin::NuonoResult<()> {
        self.probe.disable_observed.store(
            self.probe.cancelled.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        if self.hang_disable {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Plugin for IsolatedPlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        nuono_plugin::PluginDescriptor::new(&self.name, "1", "plugin isolation fault fixture")
            .service_policy(ServicePolicy::new(&self.name).prefix([self.prefix.clone()]))
            .config_fields(vec![crate::core::config_schema::PluginConfigField::number(
                "count", "Count", "", 3,
            )])
    }
    async fn mount(
        &self,
        ctx: PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        self.probe.load_calls.fetch_add(1, Ordering::SeqCst);
        ctx.event_bus()
            .subscribe(Arc::new(BusProbe(self.probe.clone())));
        let probe = self.probe.clone();
        let dropped = DropCount(probe.clone(), true);
        ctx.spawn("pending-fixture", async move {
            let _dropped = dropped;
            probe.background_started.notify_one();
            std::future::pending::<()>().await;
        });
        if self.probe.block_load.load(Ordering::SeqCst) {
            self.probe.entered.notify_one();
            self.probe.load_release.notified().await;
        }
        let plugin_name = self.name.clone();
        let router = nuono_plugin::PluginWebRouter::new().route(
            "/health",
            nuono_plugin::web::get(move || {
                let plugin_name = plugin_name.clone();
                async move {
                    nuono_plugin::web::Json(serde_json::json!({
                        "plugin": plugin_name,
                        "ok": true,
                    }))
                }
            })
            .access(crate::plugin::PluginWebAccessPolicy::Public),
        );
        Ok(nuono_plugin::MountedPlugin::new()
            .with_commands(vec![Command::new(
                "ping",
                Arc::new(CommandProbe(self.probe.clone())),
            )])
            .with_tool(ToolProbe(self.probe.clone()))
            .with_web(router)
            .with_lifecycle(IsolatedLifecycle {
                probe: self.probe.clone(),
                hang_event: self.hang_event,
                hang_config: self.hang_config,
                hang_disable: self.hang_disable,
            }))
    }
}
fn fixture(
    name: &str,
    prefix: &str,
    probe: Arc<Probe>,
    event: bool,
    config: bool,
    disable: bool,
) -> LoadedPlugin {
    LoadedPlugin::new(IsolatedPlugin {
        name: name.into(),
        prefix: prefix.into(),
        probe,
        hang_event: event,
        hang_config: config,
        hang_disable: disable,
    })
}
async fn send(host: &PluginHost, text: &str) -> PluginProcessResult {
    host.process_message("", &serde_json::json!({"post_type":"message","message_type":"private","user_id":"7","raw_message":text}),
        &PluginFilterContext { user_id: "7".into(), group_id: None, msg_type: "private".into(), actor_permission: ActorPermission::everyone() }).await
}
async fn bounded<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(2), future)
        .await
        .expect("unrelated plugin operation must make progress")
}

/// 存储校验在 on_load 之前执行，在 PostgreSQL 下耗时可能更长。
/// 因此需等待回调真正进入人为阻塞点后，再开始执行隔离性断言。
async fn activation_reaches_block<T: std::fmt::Debug>(
    probe: &Probe,
    activation: &mut tokio::task::JoinHandle<T>,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            biased;
            result = &mut *activation => panic!("activation ended before reaching its block: {result:?}"),
            _ = probe.entered.notified() => {},
        }
    })
    .await
    .expect("database preparation must reach on_load");
    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            probe.background_started.notified()
        )
        .await
        .is_err(),
        "business task must remain queued until activation commits",
    );
    assert!(
        !activation.is_finished(),
        "the lifecycle timeout must not substitute for the deliberately blocked callback"
    );
}

#[tokio::test]
async fn hanging_callback_does_not_block_other_plugin_and_disable_revokes_old_snapshots() {
    let h = Harness::new("isolated-event").await;
    h.host.toggle(&h.plugin, false).await.unwrap();
    let a = format!("{}A", h.plugin);
    let b = format!("{}B", h.plugin);
    let probe_a = Arc::new(Probe::default());
    let probe_b = Arc::new(Probe::default());
    h.host
        .init_with_plugins(vec![
            fixture(&a, "a:", probe_a.clone(), true, false, false),
            fixture(&b, "b:", probe_b.clone(), false, false, false),
        ])
        .await
        .unwrap();
    bounded(probe_a.background_started.notified()).await;
    let old = h.host.hosted_plugin(&a).await.unwrap().invocation();
    let old_command = h
        .host
        .trigger_registry
        .get_all_commands()
        .into_iter()
        .find(|c| c.plugin_name.as_deref() == Some(&a))
        .unwrap();
    let worker_host = h.host.clone();
    let worker = tokio::spawn(async move { send(&worker_host, "a:wait").await });
    bounded(probe_a.entered.notified()).await;
    let manager = h.host.config_manager.read().await.as_ref().unwrap().clone();
    let monitor = h.host.start_config_monitor();
    // 在插件 A 挂起期间运行一次无变更的配置扫描，验证不会阻塞。
    bounded(h.host.refresh_plugin_config(&a)).await.unwrap();
    assert_eq!(
        bounded(send(&h.host, "b:ping"))
            .await
            .plugin_name
            .as_deref(),
        Some(b.as_str())
    );
    manager
        .set_values(&b, HashMap::from([("count".into(), ConfigValue::Int(9))]))
        .await
        .unwrap();
    bounded(h.host.refresh_plugin_config(&b)).await.unwrap();
    assert_eq!(probe_b.config_value.load(Ordering::SeqCst), 9);
    bounded(h.host.toggle(&a, false)).await.unwrap();
    bounded(worker).await.unwrap();
    assert_eq!(probe_a.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(probe_a.background_cancelled.load(Ordering::SeqCst), 1);
    h.host.toggle(&a, true).await.unwrap();
    assert!(
        old.read().await.is_none(),
        "re-enable must not revive a captured instance generation"
    );
    let bot = nuono_plugin::api::Bot::new(
        1,
        h.host.event_bus.clone(),
        h.host.wait_manager.clone(),
        Arc::new(crate::core::ApiClient::new()),
        None,
        None,
    );
    let raw = serde_json::json!({"post_type":"message","message_type":"private","user_id":7,"raw_message":"ping"});
    assert!(
        old_command
            .handler
            .as_ref()
            .unwrap()
            .handle(&bot, &Event::new(&raw), MatchData::new("ping".into()))
            .await
            .is_err()
    );
    assert_eq!(
        probe_a.command_calls.load(Ordering::SeqCst),
        0,
        "a previously matched command must remain revoked"
    );
    monitor.abort();
    let _ = monitor.await;
    h.host.shutdown().await.unwrap();
    h.cleanup().await;
}

#[tokio::test]
async fn config_timeout_is_reported_once_and_other_plugin_remains_available() {
    let h = Harness::new("isolated-config").await;
    h.host.toggle(&h.plugin, false).await.unwrap();
    let a = format!("{}A", h.plugin);
    let b = format!("{}B", h.plugin);
    let probe = Arc::new(Probe::default());
    h.host
        .init_with_plugins(vec![
            fixture(&a, "a:", probe.clone(), false, true, false),
            fixture(&b, "b:", Arc::new(Probe::default()), false, false, false),
        ])
        .await
        .unwrap();
    let manager = h.host.config_manager.read().await.as_ref().unwrap().clone();
    manager
        .set_values(&a, HashMap::from([("count".into(), ConfigValue::Int(9))]))
        .await
        .unwrap();
    let host = h.host.clone();
    let name = a.clone();
    let refresh = tokio::spawn(async move { host.refresh_plugin_config(&name).await });
    bounded(probe.entered.notified()).await;
    assert_eq!(
        bounded(send(&h.host, "b:ping"))
            .await
            .plugin_name
            .as_deref(),
        Some(b.as_str())
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(7), refresh)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(manager.status(&a).await.runtime_error.is_some());
    assert!(bounded(h.host.refresh_plugin_config(&a)).await.is_err());
    assert_eq!(probe.config_calls.load(Ordering::SeqCst), 1);
    bounded(h.host.toggle(&a, false)).await.unwrap();
    h.host.shutdown().await.unwrap();
    h.cleanup().await;
}

#[tokio::test]
async fn pending_disable_callback_expires_and_keeps_plugin_disabled() {
    let h = Harness::new("isolated-disable").await;
    let a = format!("{}A", h.plugin);
    let probe = Arc::new(Probe::default());
    h.host
        .init_with_plugins(vec![fixture(&a, "a:", probe.clone(), false, false, true)])
        .await
        .unwrap();
    bounded(probe.background_started.notified()).await;
    let result = tokio::time::timeout(Duration::from_secs(7), h.host.toggle(&a, false))
        .await
        .expect("disable deadline");
    assert!(result.is_err());
    assert!(!h.host.get_plugin_config(&a).await.unwrap().enabled);
    assert!(!h.db.is_plugin_enabled(&a).await.unwrap());
    assert_eq!(probe.background_cancelled.load(Ordering::SeqCst), 1);
    assert!(
        h.host
            .hosted_plugin(&a)
            .await
            .unwrap()
            .invocation()
            .read()
            .await
            .is_none()
    );
    h.cleanup().await;
}

#[tokio::test]
async fn aborted_enable_revokes_prepared_generation_and_aborts_new_scope() {
    let h = Harness::new("aborted-enable").await;
    let a = format!("{}A", h.plugin);
    let probe = Arc::new(Probe::default());
    h.host
        .init_with_plugins(vec![fixture(&a, "a:", probe.clone(), false, false, false)])
        .await
        .unwrap();
    bounded(probe.background_started.notified()).await;
    let old = h.host.hosted_plugin(&a).await.unwrap().invocation();
    h.host.toggle(&a, false).await.unwrap();
    probe.block_load.store(true, Ordering::SeqCst);
    let host = h.host.clone();
    let name = a.clone();
    let mut enabling = tokio::spawn(async move { host.toggle(&name, true).await });
    activation_reaches_block(&probe, &mut enabling).await;
    let prepared = h.host.hosted_plugin(&a).await.unwrap().invocation();
    enabling.abort();
    assert!(enabling.await.unwrap_err().is_cancelled());
    assert!(old.read().await.is_none());
    assert!(prepared.read().await.is_none());
    assert!(
        h.host
            .hosted_plugin(&a)
            .await
            .unwrap()
            .invocation()
            .read()
            .await
            .is_none()
    );
    assert!(!h.host.get_plugin_config(&a).await.unwrap().enabled);
    h.host
        .event_bus
        .publish(crate::core::event_bus::Event::new(
            crate::core::event_bus::EventType::BotConnected,
            1,
            serde_json::json!({}),
        ))
        .await;
    assert_eq!(
        probe.bus_calls.load(Ordering::SeqCst),
        0,
        "aborted activation removes event-bus subscriptions immediately"
    );

    bounded(async {
        while probe.background_cancelled.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    h.host.shutdown().await.unwrap();
    h.cleanup().await;
}

#[tokio::test]
async fn disable_cancels_and_joins_registered_command_and_tool_before_lifecycle_callback() {
    let h = Harness::new("registered-quiescence").await;
    let a = format!("{}A", h.plugin);
    let probe = Arc::new(Probe::default());
    h.host
        .init_with_plugins(vec![fixture(&a, "a:", probe.clone(), false, false, false)])
        .await
        .unwrap();
    probe.block_command.store(true, Ordering::SeqCst);
    let command = h
        .host
        .trigger_registry
        .get_all_commands()
        .into_iter()
        .find(|c| c.plugin_name.as_deref() == Some(&a))
        .unwrap();
    let host = h.host.clone();
    let command_task = tokio::spawn(async move {
        let bot = nuono_plugin::api::Bot::new(
            1,
            host.event_bus.clone(),
            host.wait_manager.clone(),
            Arc::new(crate::core::ApiClient::new()),
            None,
            None,
        );
        let raw = serde_json::json!({"post_type":"message","message_type":"private","user_id":7,"raw_message":"ping"});
        command
            .handler
            .as_ref()
            .unwrap()
            .handle(&bot, &Event::new(&raw), MatchData::new("ping".into()))
            .await
    });
    let tool = h
        .host
        .tool_registry
        .get(&format!("plugin.{a}.probe"))
        .unwrap();
    let tool_task = tokio::spawn(async move {
        let raw = serde_json::json!({"post_type":"message","message_type":"private","user_id":7,"raw_message":"ping"});
        tool.call(
            AgentToolContext::new(AgentContext::from_runtime_event(1, &raw).unwrap()),
            serde_json::json!({}),
        )
        .await
    });
    bounded(probe.entered.notified()).await;
    bounded(probe.tool_entered.notified()).await;
    bounded(h.host.toggle(&a, false)).await.unwrap();
    assert!(bounded(command_task).await.unwrap().is_err());
    assert!(bounded(tool_task).await.unwrap().is_err());
    assert_eq!(
        probe.disable_observed.load(Ordering::SeqCst),
        2,
        "on_disable starts after both callback futures have been dropped"
    );
    h.cleanup().await;
}

async fn shutdown_during_activation(reenable: bool) {
    let h = Harness::new("shutdown-activation").await;
    let a = format!("{}A", h.plugin);
    let probe = Arc::new(Probe::default());
    if reenable {
        h.host
            .init_with_plugins(vec![fixture(&a, "a:", probe.clone(), false, false, false)])
            .await
            .unwrap();
        bounded(probe.background_started.notified()).await;
        h.host.toggle(&a, false).await.unwrap();
    }
    probe.block_load.store(true, Ordering::SeqCst);
    let host = h.host.clone();
    let name = a.clone();
    let activation_probe = probe.clone();
    let mut activation = tokio::spawn(async move {
        if reenable {
            host.toggle(&name, true).await
        } else {
            host.init_with_plugins(vec![fixture(
                &name,
                "a:",
                activation_probe,
                false,
                false,
                false,
            )])
            .await
        }
    });
    activation_reaches_block(&probe, &mut activation).await;
    let host = h.host.clone();
    let shutdown = tokio::spawn(async move { host.shutdown().await });
    bounded(async {
        while !h.host.closing.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        bounded(h.host.toggle(&a, true)).await.is_err(),
        "closing rejects new lifecycle work immediately"
    );
    assert!(
        !shutdown.is_finished(),
        "shutdown waits for already admitted activation"
    );
    probe.load_release.notify_one();
    bounded(activation).await.unwrap().unwrap();
    bounded(shutdown).await.unwrap().unwrap();
    assert!(h.host.all_plugins().await.is_empty());
    assert!(
        h.host
            .tool_registry
            .get(&format!("plugin.{a}.probe"))
            .is_none()
    );
    assert_eq!(
        probe.background_cancelled.load(Ordering::SeqCst),
        if reenable { 2 } else { 1 }
    );
    assert_eq!(
        h.host
            .event_bus
            .subscriber_count(crate::core::event_bus::EventType::BotConnected),
        0
    );
    h.cleanup().await;
}
#[tokio::test]
async fn shutdown_fences_an_in_progress_enable_generation() {
    shutdown_during_activation(true).await;
}
#[tokio::test]
async fn shutdown_fences_an_in_progress_install_publication() {
    shutdown_during_activation(false).await;
}

#[tokio::test]
async fn config_conflict_isolates_single_plugin_keeps_metadata_and_recovers_without_restart() {
    use sea_orm::ConnectionTrait;

    let h = Harness::new("config-conflict").await;
    h.host.toggle(&h.plugin, false).await.unwrap();
    let owner =
        h.db.create_user(crate::db::NewUser {
            username: format!("cfg-owner-{}", uuid::Uuid::new_v4()),
            email: None,
            password: "a-valid-password-123".into(),
            role: "owner".into(),
            status: "active".into(),
            email_verified: false,
        })
        .await
        .unwrap()
        .id;

    let broken = format!("{}Broken", h.plugin);
    let healthy = format!("{}Healthy", h.plugin);
    let probe_broken = Arc::new(Probe::default());
    let probe_healthy = Arc::new(Probe::default());

    // 预先写入一条非法持久化值，触发 broken 插件在启动期配置校验冲突。
    h.db.sync_plugin(&broken, "1", &serde_json::json!({}))
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    h.db.orm()
        .execute_raw(sea_orm::Statement::from_sql_and_values(
            h.db.backend(),
            "UPDATE nuono_plugins SET enabled = TRUE, config_json = $1, revision = 2, updated_at_ms = $2 WHERE plugin_id = $3",
            [
                serde_json::json!({"count": "bad-string"})
                    .to_string()
                    .into(),
                now.into(),
                broken.clone().into(),
            ],
        ))
        .await
        .unwrap();

    // 硬边界 1：单插件配置冲突绝不影响宿主及其他健康插件启动。
    h.host
        .init_with_plugins(vec![
            fixture(
                &broken,
                "broken:",
                probe_broken.clone(),
                false,
                false,
                false,
            ),
            fixture(&healthy, "ok:", probe_healthy.clone(), false, false, false),
        ])
        .await
        .unwrap();

    // 健康插件正常工作。
    bounded(probe_healthy.background_started.notified()).await;
    assert_eq!(
        bounded(send(&h.host, "ok:ping"))
            .await
            .plugin_name
            .as_deref(),
        Some(healthy.as_str())
    );

    // 冲突插件停用且未执行初始化，不注册触发器/工具/路由/任务作用域。
    assert_eq!(probe_broken.load_calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe_broken.enable_calls.load(Ordering::SeqCst), 0);
    assert!(!h.host.task_scopes.read().await.contains_key(&broken));
    assert!(
        h.host
            .plugin_web_route(&broken, &http::Method::GET, "/health")
            .await
            .is_none()
    );
    assert!(!h.db.is_plugin_enabled(&broken).await.unwrap());
    assert!(
        !h.host
            .get_plugin_config(&broken)
            .await
            .expect("冲突插件应保留停用服务配置占位")
            .enabled
    );
    assert!(
        !h.host
            .trigger_registry
            .get_all_commands()
            .iter()
            .any(|cmd| cmd.plugin_name.as_deref() == Some(broken.as_str()))
    );
    assert!(
        h.host
            .tool_registry
            .get(&format!("plugin.{broken}.probe"))
            .is_none()
    );
    assert!(
        bounded(send(&h.host, "broken:ping"))
            .await
            .plugin_name
            .is_none()
    );

    // 硬边界 2：冲突插件仍保留元数据、表单字段与结构化错误，且在修复前拒绝启用。
    assert!(h.host.is_plugin_installed(&broken).await);
    let info = h.host.installed_plugin_infos().await;
    assert_eq!(info[&broken].description, "plugin isolation fault fixture");
    assert_eq!(info[&broken].version, "1");
    let fields = h.host.get_plugin_config_fields(&broken).await;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].key, "count");

    let manager = h.host.config_manager.read().await.as_ref().unwrap().clone();
    let snap = manager.management_snapshot(&broken).await.unwrap();
    assert_eq!(snap.status.field_errors.len(), 1);
    assert_eq!(snap.status.field_errors[0].field, "count");
    assert_eq!(
        snap.status.field_errors[0].old_value,
        Some(serde_json::json!("bad-string"))
    );
    let rev = snap
        .status
        .revision
        .clone()
        .expect("冲突态应返回当前 DB 版本");
    let policy_rev = h.db.plugin_policy(&broken).await.unwrap().revision;
    assert!(
        h.host
            .save_policy_and_apply(
                owner,
                &broken,
                nuono_storage::plugin_global_settings::PluginPolicyPatch {
                    expected_revision: policy_rev,
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .is_err(),
        "配置冲突修复前不能启用插件"
    );

    // 通过单字段重置修复后，无需重启即可刷新并启用该插件。
    manager
        .reset_fields_as(Some(owner), &broken, &["count".into()], &rev)
        .await
        .unwrap();
    h.host.refresh_plugin_config(&broken).await.unwrap();
    let repaired = manager.management_snapshot(&broken).await.unwrap();
    assert!(repaired.status.error.is_none());
    assert!(repaired.status.field_errors.is_empty());

    let policy_rev = h.db.plugin_policy(&broken).await.unwrap().revision;
    h.host
        .save_policy_and_apply(
            owner,
            &broken,
            nuono_storage::plugin_global_settings::PluginPolicyPatch {
                expected_revision: policy_rev,
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    bounded(probe_broken.background_started.notified()).await;
    // 验证热恢复完整执行了 on_load + on_enable，并注册了任务作用域、触发器、工具与 Web 路由。
    assert_eq!(probe_broken.load_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe_broken.enable_calls.load(Ordering::SeqCst), 1);
    assert!(h.host.task_scopes.read().await.contains_key(&broken));
    assert!(
        h.host
            .trigger_registry
            .get_all_commands()
            .iter()
            .any(|cmd| cmd.plugin_name.as_deref() == Some(broken.as_str()))
    );
    assert!(
        h.host
            .tool_registry
            .get(&format!("plugin.{broken}.probe"))
            .is_some()
    );
    assert!(
        h.host
            .plugin_web_route(&broken, &http::Method::GET, "/health")
            .await
            .is_some()
    );
    let web_resp = h
        .host
        .handle_web_request(
            &broken,
            &crate::plugin::PluginWebRequest {
                method: http::Method::GET,
                path: "/health".into(),
                query: String::new(),
                headers: http::HeaderMap::new(),
                body: Vec::new(),
                user: None,
            },
        )
        .await;
    match web_resp {
        crate::plugin::PluginWebResponse::Json(body) => {
            assert_eq!(body["plugin"], broken);
            assert_eq!(body["ok"], true);
        }
        other => panic!("热恢复后的插件 Web 路由应返回 JSON 响应，实际为: {other:?}"),
    }
    assert_eq!(
        bounded(send(&h.host, "broken:ping"))
            .await
            .plugin_name
            .as_deref(),
        Some(broken.as_str())
    );

    // 停用后应能干净回收热恢复阶段创建的后台任务作用域。
    h.host.toggle(&broken, false).await.unwrap();
    assert_eq!(probe_broken.background_cancelled.load(Ordering::SeqCst), 1);

    h.cleanup().await;
}
