use super::*;
use chrono::Utc;
use nuono_app::{auth::CapabilityProvider, entitlement::ServiceEntitlement};
use nuono_host_ext::{MountedPluginHostExt, PluginDescriptorHostExt};

#[derive(Clone)]
struct ServicePolicyPlugin {
    name: String,
    fail_load: bool,
    fail_disable: bool,
}
struct Policy;
#[async_trait::async_trait]
impl ServiceEntitlement for Policy {
    async fn check_group(
        &self,
        _query: &nuono_app::entitlement::GroupEntitlementQuery,
    ) -> nuono_error::Result<nuono_app::entitlement::EntitlementDecision> {
        Ok(nuono_app::entitlement::EntitlementDecision::denied())
    }
    fn requires_assistant_grant(&self) -> bool {
        true
    }
}
impl CapabilityProvider for Policy {
    fn granted(&self, _: crate::auth::Role) -> Vec<&'static str> {
        vec!["view_policy_fixture"]
    }
}
struct ServicePolicyLifecycle {
    fail_disable: bool,
}

#[async_trait::async_trait]
impl nuono_plugin::MountedLifecycle for ServicePolicyLifecycle {
    async fn on_disable(&mut self) -> nuono_plugin::NuonoResult<()> {
        if self.fail_disable {
            return Err(nuono_plugin::NuonoError::Internal(
                "policy fixture cleanup failed".into(),
            ));
        }
        Ok(())
    }
}

impl ServicePolicyPlugin {
    fn loaded(&self) -> LoadedPlugin {
        LoadedPlugin::new(self.clone())
    }
}
#[async_trait::async_trait]
impl Plugin for ServicePolicyPlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        nuono_plugin::PluginDescriptor::new(&self.name, "1.0.0", "managed service policy fixture")
            .web_pages(vec![
                nuono_plugin::PluginWebPage::new(
                    "account",
                    "Service account",
                    vec![nuono_plugin::PluginWebAsset::new(
                        "index.html",
                        "text/html",
                        b"<html></html>",
                    )],
                )
                .with_access(nuono_plugin::PluginWebAccessPolicy::Authenticated),
            ])
            .host_extensions(|ext| ext.protects_services(true).capabilities(Arc::new(Policy)))
    }
    async fn mount(
        &self,
        _: PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        assert!(
            !nuono_app::entitlement::is_group_active(7).await,
            "activation is closed before callbacks"
        );
        if self.fail_load {
            return Err(nuono_plugin::NuonoError::Internal(
                "policy fixture load failed".into(),
            ));
        }
        Ok(nuono_plugin::MountedPlugin::new()
            .with_service_entitlement(Arc::new(Policy))
            .with_lifecycle(ServicePolicyLifecycle {
                fail_disable: self.fail_disable,
            }))
    }
}

/// 使用独立测试进程验证全局部署级策略钩子，避免影响其他并发运行的宿主测试。
#[tokio::test]
async fn managed_service_policy_host_lifecycle() {
    if std::env::var_os("NUONO_POLICY_TEST_CHILD").is_none() {
        let path = concat!(module_path!(), "::managed_service_policy_host_lifecycle");
        let test = path.split_once("::").unwrap().1;
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("NUONO_POLICY_TEST_CHILD", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    use nuono_app::auth::{Role, extension_capabilities};
    let (host, db, name) = host_for_activation_test().await;
    let settings = nuono_app::assistant::AssistantSettings {
        enabled: true,
        ..Default::default()
    };
    assert!(db.is_group_enabled("no-private-plugin").await.unwrap());
    assert_eq!(
        settings.effective_limit(None, Utc::now()),
        Some(settings.daily_limit)
    );
    assert!(host.plugin_web_pages(Role::User).await.is_empty());
    let plugin = ServicePolicyPlugin {
        name: name.clone(),
        fail_load: false,
        fail_disable: false,
    };
    host.init_with_plugins(vec![plugin.loaded()]).await.unwrap();
    assert!(!db.is_group_enabled("no-private-plugin").await.unwrap());
    assert_eq!(settings.effective_limit(None, Utc::now()), None);
    assert_eq!(host.plugin_web_pages(Role::User).await.len(), 1);
    assert!(extension_capabilities(Role::User).contains(&"view_policy_fixture"));
    host.toggle(&name, false).await.unwrap();
    assert!(db.is_group_enabled("no-private-plugin").await.unwrap());
    assert_eq!(
        settings.effective_limit(None, Utc::now()),
        Some(settings.daily_limit)
    );
    assert!(host.plugin_web_pages(Role::User).await.is_empty());
    assert!(!extension_capabilities(Role::User).contains(&"view_policy_fixture"));
    host.toggle(&name, true).await.unwrap();
    host.reload_with_candidate(&name, plugin.loaded(), true)
        .await
        .unwrap();
    let failed = ServicePolicyPlugin {
        fail_load: true,
        ..plugin.clone()
    };
    assert!(
        host.reload_with_candidate(&name, failed.loaded(), true)
            .await
            .is_err()
    );
    assert!(
        db.is_plugin_enabled(&name).await.unwrap(),
        "failure retains persisted enabled intent"
    );
    let grant = Some((Utc::now() + chrono::Duration::days(1), 20));
    assert_eq!(
        settings.effective_limit(grant, Utc::now()),
        None,
        "even valid grants wait for policy recovery"
    );
    assert!(!db.is_group_enabled("no-private-plugin").await.unwrap());
    assert!(host.plugin_web_pages(Role::User).await.is_empty());
    assert!(!extension_capabilities(Role::User).contains(&"view_policy_fixture"));
    // 即使激活失败已移除插件实例，显式执行停用操作也依然能正常工作。
    host.toggle(&name, false).await.unwrap();
    assert!(!db.is_plugin_enabled(&name).await.unwrap());
    assert!(db.is_group_enabled("no-private-plugin").await.unwrap());
    let startup = ServicePolicyPlugin {
        name: format!("{name}Startup"),
        fail_load: true,
        fail_disable: false,
    };
    host.init_with_plugins(vec![startup.loaded()])
        .await
        .unwrap();
    assert!(db.is_plugin_enabled(&startup.name).await.unwrap());
    assert!(!nuono_app::plugin_extensions::assistant_available());
    host.toggle(&startup.name, false).await.unwrap();
    let cleanup = ServicePolicyPlugin {
        name: format!("{name}Cleanup"),
        fail_disable: true,
        ..plugin
    };
    host.init_with_plugins(vec![cleanup.loaded()])
        .await
        .unwrap();
    assert!(host.toggle(&cleanup.name, false).await.is_err());
    assert!(!db.is_plugin_enabled(&cleanup.name).await.unwrap());
    assert!(
        db.is_group_enabled("no-private-plugin").await.unwrap(),
        "callback failure cannot leave a ghost policy after explicit disable"
    );
    assert!(host.plugin_web_pages(Role::User).await.is_empty());
    assert_eq!(
        settings.effective_limit(None, Utc::now()),
        Some(settings.daily_limit)
    );
    let _ = host.shutdown().await;
    drop(host);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_phase_factory_plugin_mounts_entitlement_and_web_router_cleanly() {
    if std::env::var_os("NUONO_FACTORY_POLICY_TEST_CHILD").is_none() {
        let path = concat!(
            module_path!(),
            "::two_phase_factory_plugin_mounts_entitlement_and_web_router_cleanly"
        );
        let test = path.split_once("::").unwrap().1;
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("NUONO_FACTORY_POLICY_TEST_CHILD", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }

    use nuono_host_ext::core_seams::{EntitlementDecision, GroupEntitlementQuery};
    use nuono_plugin::{
        MountedPlugin, NuonoResult, Plugin, PluginDescriptor, PluginWebAccessPolicy,
        PluginWebRouter,
        web::{ApiJson, get},
    };

    struct LiveEntitlement;
    #[async_trait::async_trait]
    impl ServiceEntitlement for LiveEntitlement {
        async fn check_group(
            &self,
            query: &GroupEntitlementQuery,
        ) -> nuono_error::Result<EntitlementDecision> {
            if query.group_id() == 42 {
                Ok(EntitlementDecision::Allowed)
            } else {
                Ok(EntitlementDecision::denied_with_reason("not subscribed"))
            }
        }
    }

    struct DemoFactory {
        name: String,
    }
    #[async_trait::async_trait]
    impl Plugin for DemoFactory {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new(&self.name, "0.1.0", "two-phase factory test")
                .host_extensions(|ext| ext.protects_services(true))
        }

        async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            // 确认在 mount(ctx) 尚未执行完毕期间，权限校验默认采取拒绝策略（fail-closed）。
            assert!(!nuono_app::entitlement::is_group_active(42).await);
            let _ = ctx.db().backend();
            let router = PluginWebRouter::new().route(
                "/ping",
                get(|| async { ApiJson(serde_json::json!({"pong": true})) })
                    .access(PluginWebAccessPolicy::Public),
            );
            Ok(MountedPlugin::new()
                .with_service_entitlement(Arc::new(LiveEntitlement))
                .with_web(router))
        }
    }

    // 开源版默认行为：未加载任何策略插件时，所有群组默认放行。
    assert!(nuono_app::entitlement::is_group_active(999).await);
    assert!(!nuono_app::entitlement::requires_assistant_grant());

    let (host, db, name) = host_for_activation_test().await;
    let loaded = LoadedPlugin::new(DemoFactory { name: name.clone() });
    host.init_with_plugins(vec![loaded]).await.unwrap();

    // 完成挂载与激活后，实时权限策略生效：群 42 放行，群 999 拒绝。
    assert!(nuono_app::entitlement::is_group_active(42).await);
    assert!(!nuono_app::entitlement::is_group_active(999).await);

    // 已挂载的 PluginWebRouter 路由权限策略与请求派发端到端生效。
    assert_eq!(
        host.plugin_web_policy(&name, &http::Method::GET, "/ping")
            .await,
        PluginWebAccessPolicy::Public
    );
    let resp = host
        .handle_web_request(
            &name,
            &crate::plugin::PluginWebRequest::new(http::Method::GET, "/ping"),
        )
        .await;
    let crate::plugin::PluginWebResponse::Json(body) = resp else {
        panic!("expected json response from mounted PluginWebRouter");
    };
    assert_eq!(body["data"]["pong"], true);

    let _ = host.shutdown().await;
    drop(host);
    db.shutdown().await.unwrap();
}

/// 验证部署级服务准入策略在事件管线中的完整语义：
/// 1. 未授权群普通闲聊静默丢弃；
/// 2. 未授权群显式发指令或 @机器人 时回复策略提示文案；
/// 3. 未授权群及未授权私聊命中 `PluginRole::Service` 服务插件显式前缀时放行自助管理指令；
/// 4. 管理员手动禁用的群彻底静默，连服务插件指令也不放行。
#[tokio::test]
async fn entitlement_reply_deny_user_gate_and_service_plugin_bypass_in_pipeline() {
    if std::env::var_os("NUONO_ENTITLEMENT_PIPELINE_CHILD").is_none() {
        let path = concat!(
            module_path!(),
            "::entitlement_reply_deny_user_gate_and_service_plugin_bypass_in_pipeline"
        );
        let test = path.split_once("::").unwrap().1;
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("NUONO_ENTITLEMENT_PIPELINE_CHILD", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }

    use nuono_host_ext::PluginRole;
    use nuono_host_ext::core_seams::{
        EntitlementDecision, FEATURE_USER_PRIVATE_BOT, GroupEntitlementQuery, UserEntitlementQuery,
    };
    use nuono_plugin::{
        Bot, CommandGroup, CommandResult, MountedPlugin, NuonoResult, Plugin, PluginDescriptor,
        ServicePolicy,
    };
    use sea_orm::ConnectionTrait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct AccessPolicyEntitlement;
    #[async_trait::async_trait]
    impl ServiceEntitlement for AccessPolicyEntitlement {
        async fn check_group(
            &self,
            _query: &GroupEntitlementQuery,
        ) -> nuono_error::Result<EntitlementDecision> {
            Ok(EntitlementDecision::reply_deny_with_reason(
                "本群尚未激活机器人服务，请发送 /service 申请 了解详情",
                "group_inactive",
            ))
        }

        async fn check_user(
            &self,
            query: &UserEntitlementQuery,
        ) -> nuono_error::Result<EntitlementDecision> {
            if query.feature() == Some(FEATURE_USER_PRIVATE_BOT) {
                Ok(EntitlementDecision::reply_deny(
                    "私聊机器人需先启用个人访问权限",
                ))
            } else {
                Ok(EntitlementDecision::Allowed)
            }
        }
    }

    struct AccessServicePlugin;
    #[async_trait::async_trait]
    impl Plugin for AccessServicePlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("AccessService", "1.0.0", "服务准入策略插件测试桩")
                .service_policy(ServicePolicy::new("AccessService").prefix(["/service"]))
                .host_extensions(|ext| ext.plugin_role(PluginRole::Service).protects_services(true))
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            async fn apply(bot: Bot) -> CommandResult {
                bot.send("已收到服务激活申请，请按指引完成确认").await?;
                Ok(())
            }
            Ok(MountedPlugin::new()
                .with_service_entitlement(Arc::new(AccessPolicyEntitlement))
                .with_group(CommandGroup::new().command("申请", apply)))
        }
    }

    struct NormalFeaturePlugin(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl Plugin for NormalFeaturePlugin {
        fn describe(&self) -> PluginDescriptor {
            PluginDescriptor::new("NormalFeature", "1.0.0", "普通功能插件测试桩")
                .service_policy(ServicePolicy::new("NormalFeature").prefix(["/fun"]))
        }

        async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
            async fn checkin(
                bot: Bot,
                nuono_plugin::CmdState(calls): nuono_plugin::CmdState<Arc<AtomicUsize>>,
            ) -> CommandResult {
                calls.fetch_add(1, Ordering::SeqCst);
                bot.send("签到成功").await?;
                Ok(())
            }
            let group = CommandGroup::with_state(self.0.clone()).command("签到", checkin);
            Ok(MountedPlugin::new().with_group(group))
        }
    }

    let root = std::env::temp_dir().join(format!("nuono-entitlement-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = crate::test_support::test_db(2).await;
    let config = Arc::new(
        crate::config::ConfigManager::load(Some(root.join("nuono.toml")))
            .await
            .unwrap(),
    );
    let event_bus = Arc::new(crate::core::EventBus::new());
    let permissions = Arc::new(crate::core::PermissionManager::new(db.clone()));
    let waits = Arc::new(nuono_plugin::api::WaitManager::new());
    let host = PluginHost::new(
        db.clone(),
        event_bus.clone(),
        permissions.clone(),
        crate::core::Paths::with_root(&root),
        waits.clone(),
        crate::core::FrameworkControl::new(),
        Arc::new(crate::config::PluginConfigManager::with_database(
            root.join("plugins"),
            db.clone(),
        )),
    )
    .await
    .unwrap();
    let feature_calls = Arc::new(AtomicUsize::new(0));
    host.init_with_plugins(vec![
        LoadedPlugin::new(AccessServicePlugin),
        LoadedPlugin::new(NormalFeaturePlugin(feature_calls.clone())),
    ])
    .await
    .unwrap();

    let mut handler = crate::core::EventHandler::new(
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
    let kernel = crate::core::EventKernel::new(
        db.clone(),
        event_bus,
        permissions.clone(),
        host.clone(),
        Arc::new(crate::core::TaskExecutor::new(1)),
        config.clone(),
        crate::core::EventKernelPipeline {
            filter_handler: Arc::new(crate::core::FilterHandler::new(db.clone())),
            wait_manager: waits,
            event_handler: Arc::new(handler),
            adapter: Arc::new(nuono_adapter_fixture::FixtureAdapter),
            core_commands: Arc::new(crate::core_commands::CoreCommands::new(
                config,
                permissions,
                crate::SystemMonitor::new(),
            )),
        },
    );

    let group_msg = |group_id: i64, text: &str| {
        serde_json::json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "time": 1,
            "self_id": 42,
            "user_id": 1001,
            "group_id": group_id,
            "message_id": 10,
            "raw_message": text,
            "message": [{"type": "text", "data": {"text": text}}],
            "sender": {"user_id": 1001, "nickname": "u"}
        })
    };

    // 1. 未授权群普通闲聊：静默丢弃，无回复且普通插件不触发。
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let chat = group_msg(888, "今天吃什么");
    let res = kernel
        .process_runtime_post_event(42, &chat.to_string(), chat, tx)
        .await
        .unwrap();
    assert!(res.blocked);
    assert!(rx.try_recv().is_err(), "未授权群闲聊必须静默丢弃");
    assert_eq!(feature_calls.load(Ordering::SeqCst), 0);

    // 2. 未授权群发普通指令：回复策略提示文案，普通插件仍不触发。
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let cmd = group_msg(888, "/fun 签到");
    let res = kernel
        .process_runtime_post_event(42, &cmd.to_string(), cmd, tx)
        .await
        .unwrap();
    assert!(res.blocked);
    assert_eq!(feature_calls.load(Ordering::SeqCst), 0);
    let nuono_app::transport::TransportFrame::Text(frame) = rx.try_recv().unwrap() else {
        panic!("应回复策略提示文案");
    };
    assert!(frame.contains("本群尚未激活机器人服务"), "{frame}");

    // 3. 未授权群发服务插件自助指令 /service 申请：放行给 AccessServicePlugin。
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let apply_cmd = group_msg(888, "/service 申请");
    kernel
        .process_runtime_post_event(42, &apply_cmd.to_string(), apply_cmd, tx)
        .await
        .unwrap();
    let nuono_app::transport::TransportFrame::Text(frame) = rx.try_recv().unwrap() else {
        panic!("服务插件 /service 申请 应放行并回复");
    };
    assert!(frame.contains("已收到服务激活申请"), "{frame}");

    // 4. 管理员手动关闭的群：即使发 /service 申请 也必须静默拦死。
    let group = db.group_for_onebot("888").await.unwrap().unwrap();
    db.orm()
        .execute_raw(sea_orm::Statement::from_sql_and_values(
            db.backend(),
            "UPDATE nuono_groups SET enabled = $1 WHERE id = $2",
            [false.into(), group.id.into()],
        ))
        .await
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let apply_disabled = group_msg(888, "/service 申请");
    let res = kernel
        .process_runtime_post_event(42, &apply_disabled.to_string(), apply_disabled, tx)
        .await
        .unwrap();
    assert!(res.blocked);
    assert!(rx.try_recv().is_err(), "管理员手动关闭的群不得响应任何指令");

    // 5. 私聊个人维度准入：未授权回复提示文案，发 /service 申请 放行给服务插件。
    let private_msg = |text: &str| {
        serde_json::json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": "friend",
            "time": 1,
            "self_id": 42,
            "user_id": 2002,
            "message_id": 20,
            "raw_message": text,
            "message": [{"type": "text", "data": {"text": text}}],
            "sender": {"user_id": 2002, "nickname": "u2"}
        })
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let dm_cmd = private_msg("/fun 签到");
    let res = kernel
        .process_runtime_post_event(42, &dm_cmd.to_string(), dm_cmd, tx)
        .await
        .unwrap();
    assert!(res.blocked);
    assert_eq!(feature_calls.load(Ordering::SeqCst), 0);
    let nuono_app::transport::TransportFrame::Text(frame) = rx.try_recv().unwrap() else {
        panic!("未授权私聊应回复提示文案");
    };
    assert!(frame.contains("私聊机器人需先启用个人访问权限"), "{frame}");

    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let dm_apply = private_msg("/service 申请");
    kernel
        .process_runtime_post_event(42, &dm_apply.to_string(), dm_apply, tx)
        .await
        .unwrap();
    let nuono_app::transport::TransportFrame::Text(frame) = rx.try_recv().unwrap() else {
        panic!("私聊 /service 申请 应放行给服务插件");
    };
    assert!(frame.contains("已收到服务激活申请"), "{frame}");

    let _ = host.shutdown().await;
    drop(kernel);
    drop(host);
    db.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(root).await;
}
