use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nuono_plugin::db::{PluginMigrationForBackend, PluginSqlValue};
use nuono_plugin::prelude::*;
use nuono_plugin::{ActorPermission, PluginSecretField, RuntimeBotRoute, serde_json::json};
use nuono_plugin_orm::{DatabaseOrmExt, sea_orm::ConnectionTrait};
use nuono_plugin_test::{TestBot, TestHost, group_event, private_event};

#[derive(Debug, Clone, ConfigSchema)]
struct LedgerConfig {
    #[config(label = "标签前缀", default = "默认账本")]
    prefix_tag: String,
    #[config(label = "单笔上限", default = 1000, min = 1, max = 10000)]
    max_amount: i64,
}

#[derive(Clone, Default)]
struct LifecycleCounters {
    enabled: Arc<AtomicUsize>,
    disabled: Arc<AtomicUsize>,
    unloaded: Arc<AtomicUsize>,
}

struct LedgerLifecycle {
    counters: LifecycleCounters,
}

#[async_trait]
impl MountedLifecycle for LedgerLifecycle {
    async fn on_enable(&mut self) -> NuonoResult<()> {
        self.counters.enabled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn on_disable(&mut self) -> NuonoResult<()> {
        self.counters.disabled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn on_unload(&mut self) -> NuonoResult<()> {
        self.counters.unloaded.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct LedgerPlugin {
    counters: LifecycleCounters,
}

#[async_trait]
impl Plugin for LedgerPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("demo_ledger", "1.0.0", "SQLite 端到端测试插件")
            .config::<LedgerConfig>()
            .secret_fields(vec![
                PluginSecretField::new("api_key", "API 密钥", "外部同步密钥").required(),
            ])
            .migrations(vec![PluginMigrationForBackend {
                version: 1,
                description: "create demo_ledger_entries".into(),
                pg_sql: "CREATE TABLE demo_ledger_entries (id BIGINT PRIMARY KEY, title TEXT NOT NULL, amount BIGINT NOT NULL)".into(),
                sqlite_sql: "CREATE TABLE demo_ledger_entries (id INTEGER PRIMARY KEY, title TEXT NOT NULL, amount INTEGER NOT NULL) STRICT".into(),
            }])
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let cfg = ctx.live_config::<LedgerConfig>()?;
        let snapshot = cfg.get()?;
        assert!(!snapshot.prefix_tag.is_empty());
        assert!(snapshot.max_amount >= 1);
        Ok(MountedPlugin::new().with_lifecycle(LedgerLifecycle {
            counters: self.counters.clone(),
        }))
    }
}

#[tokio::test]
async fn sqlite_host_supports_migrations_sql_seaorm_transactions_secrets_state_and_subscriptions() {
    let counters = LifecycleCounters::default();
    let plugin = LedgerPlugin {
        counters: counters.clone(),
    };

    // 1. 内存模式宿主声明迁移必须明确失败，避免静默跳过建表逻辑。
    let memory_host = TestHost::new().unwrap();
    let err = memory_host.mount(&plugin, json!({})).await.unwrap_err();
    assert!(matches!(err, NuonoError::DatabaseQuery(_)));
    assert_eq!(counters.enabled.load(Ordering::SeqCst), 0);

    // 2. SQLite 宿主挂载前支持预置声明式密钥；非法配置必须在挂载与 on_enable 前拦截。
    let host = TestHost::with_sqlite().await.unwrap();
    host.set_secret("demo_ledger", "api_key", "seed-secret-123")
        .await
        .unwrap();

    let invalid = host.mount(&plugin, json!({"max_amount": 0})).await;
    assert!(matches!(invalid, Err(NuonoError::ConfigValidation(_))));
    assert_eq!(counters.enabled.load(Ordering::SeqCst), 0);

    // 3. 合法配置走完整 mount 流程：默认值合并、迁移执行、on_enable 回调。
    let mounted = host
        .mount(&plugin, json!({"prefix_tag": "团队账本"}))
        .await
        .unwrap();
    assert_eq!(counters.enabled.load(Ordering::SeqCst), 1);
    assert_eq!(mounted.context().config()["prefix_tag"], "团队账本");
    assert_eq!(mounted.context().config()["max_amount"], 1000);

    // 4. 密钥白名单存取与未声明字段拒绝。
    let secrets = mounted.context().secrets();
    assert_eq!(
        secrets.get("api_key").await.unwrap().as_deref(),
        Some("seed-secret-123")
    );
    secrets.set("api_key", "rotated-secret-456").await.unwrap();
    assert_eq!(
        secrets.get("api_key").await.unwrap().as_deref(),
        Some("rotated-secret-456")
    );
    assert!(matches!(
        secrets.get("undeclared_key").await,
        Err(NuonoError::PermissionDenied(_))
    ));
    secrets.delete("api_key").await.unwrap();
    assert_eq!(secrets.get("api_key").await.unwrap(), None);

    // 5. 共享状态（global_state 与带 scope 的 state）真实落库。
    let global_state = mounted.context().global_state().unwrap();
    global_state.set("currency", 1, "CNY").await.unwrap();
    assert_eq!(
        global_state.get("currency").await.unwrap().unwrap().value,
        "CNY"
    );

    // 6. 原生 SQL、事务提交/回滚与 SeaORM 实体查询。
    let db = mounted.context().db();
    let tx_commit = db.begin().await.unwrap();
    tx_commit
        .execute(
            "INSERT INTO demo_ledger_entries (id, title, amount) VALUES ($1, $2, $3)",
            vec![
                PluginSqlValue::Integer(1),
                PluginSqlValue::Text("午餐".into()),
                PluginSqlValue::Integer(35),
            ],
        )
        .await
        .unwrap();
    tx_commit.commit().await.unwrap();

    let tx_rollback = db.begin().await.unwrap();
    tx_rollback
        .execute(
            "INSERT INTO demo_ledger_entries (id, title, amount) VALUES ($1, $2, $3)",
            vec![
                PluginSqlValue::Integer(2),
                PluginSqlValue::Text("撤销项".into()),
                PluginSqlValue::Integer(999),
            ],
        )
        .await
        .unwrap();
    tx_rollback.rollback().await.unwrap();

    let rows = db
        .query_rows(
            "SELECT id, title, amount FROM demo_ledger_entries ORDER BY id",
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["title"], "午餐");
    assert_eq!(rows[0]["amount"], 35);

    let orm = db.orm();
    let orm_row = orm
        .query_one_raw(nuono_plugin_orm::sea_orm::Statement::from_string(
            orm.get_database_backend(),
            "SELECT COUNT(*) AS cnt FROM demo_ledger_entries",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(orm_row.try_get::<i64>("", "cnt").unwrap(), 1);

    // 7. Subscriptions 订阅增删改查与路由发送。
    let subs = mounted.context().subscriptions();
    let route = RuntimeBotRoute::new("qq_official", "inst-1", "bot-1");
    let sub_event = json!({
        "route": route,
        "message_type": "group",
        "group_id": "group-openid-1",
        "user_id": "member-openid-1"
    });
    subs.subscribe_group("daily_report", &Event::new(&sub_event), json!({"hour": 9}))
        .await
        .unwrap();
    let list = subs.deliverable("daily_report").await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].data["hour"], 9);
    let mut sub_bot = TestBot::new();
    sub_bot.connect_route(route);
    sub_bot.push_reply(json!({"message_ids": ["m-1"], "raw": {}}));
    let receipt = list[0].send(sub_bot.bot(), "每日账单汇总").await.unwrap();
    assert_eq!(receipt.message_ids, ["m-1"]);
    assert!(
        subs.unsubscribe_group("daily_report", &Event::new(&sub_event))
            .await
            .unwrap()
    );
    assert!(subs.deliverable("daily_report").await.unwrap().is_empty());

    // 8. 停用后重新挂载到同一 SQLite 宿主：迁移幂等，已提交表数据与状态保留。
    mounted.shutdown().await.unwrap();
    assert_eq!(counters.disabled.load(Ordering::SeqCst), 1);
    assert_eq!(counters.unloaded.load(Ordering::SeqCst), 1);

    let remounted = host.mount(&plugin, json!({})).await.unwrap();
    assert_eq!(counters.enabled.load(Ordering::SeqCst), 2);
    assert_eq!(
        remounted
            .context()
            .global_state()
            .unwrap()
            .get("currency")
            .await
            .unwrap()
            .unwrap()
            .value,
        "CNY"
    );
    let persisted = remounted
        .context()
        .db()
        .query_rows("SELECT title FROM demo_ledger_entries", vec![])
        .await
        .unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0]["title"], "午餐");

    remounted.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}

#[derive(Default)]
struct RouterPlugin;

async fn greet(bot: Bot, event: EventSnapshot, RawArgs(args): RawArgs) -> CommandResult {
    let name = args.trim();
    if name.is_empty() {
        return Err(CommandRejection::reply("请提供称呼"));
    }
    bot.send(format!("你好，{name}（前缀={}）", event.command_prefix))
        .await?;
    Ok(())
}

async fn fail_internal() -> CommandResult {
    let err: NuonoResult<()> = Err(NuonoError::DatabaseQuery(
        "SENSITIVE_INTERNAL_DETAIL: password=hunter2".into(),
    ));
    err?;
    Ok(())
}

async fn silent_reject() -> CommandResult {
    Err(CommandRejection::Silent)
}

async fn lookup_order(bot: Bot, data: MatchData) -> CommandResult {
    let order_id = data.named("id").unwrap_or_default();
    bot.send(format!("查询订单 {order_id}")).await?;
    Ok(())
}

async fn admin_ban(bot: Bot, RawArgs(args): RawArgs) -> CommandResult {
    bot.send(format!("已执行管理指令: {args}")).await?;
    Ok(())
}

#[async_trait]
impl Plugin for RouterPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("router_demo", "1.0.0", "端到端路由与错误隔离测试插件")
            .prefix(["/demo", "!"])
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let public = CommandGroup::new()
            .command_with("greet", greet, |cmd| {
                cmd.alias("hi").description("向指定成员打招呼")
            })
            .command_with("callme", greet, |cmd| {
                cmd.to_me(true).description("仅在私聊或被 @ 时响应")
            })
            .command("fail_internal", fail_internal)
            .command("silent_reject", silent_reject)
            .regex_with(r"^订单#(?P<id>\d+)$", lookup_order, |t| t);

        let admin = CommandGroup::named("管理")
            .permission(PermissionLevel::GroupAdmin)
            .guard(guard_fn(|ctx, _state| {
                let user_id = ctx.event().user_id();
                async move {
                    if user_id == 999 {
                        return Err(CommandRejection::reply("守卫拒绝：受限管理员"));
                    }
                    Ok(())
                }
            }))
            .command("ban", admin_ban);

        Ok(MountedPlugin::new().with_group(public).with_group(admin))
    }
}

#[tokio::test]
async fn dispatch_enforces_prefix_routing_permissions_guards_and_error_isolation() {
    let host = TestHost::new().unwrap();
    let mut mounted = host.mount(&RouterPlugin, json!({})).await.unwrap();
    let bot = TestBot::new();

    // 1. 前缀剥离：未带插件前缀的消息不得命中。
    let outcome = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "greet 小明"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(!outcome.matched);
    assert!(outcome.is_ok());
    bot.assert_no_actions();

    // 2. 主前缀 + 命令 + 参数提取。
    let outcome = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo greet 小明"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(outcome.matched && outcome.blocked && outcome.is_ok());
    bot.assert_sent_texts(&["你好，小明（前缀=/demo）"]);
    bot.clear();

    // 3. 备选前缀 + 命令别名。
    let outcome = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "!hi 小红"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(outcome.matched && outcome.is_ok());
    bot.assert_sent_texts(&["你好，小红（前缀=!）"]);
    bot.clear();

    // 4. 正则触发器与具名捕获组。
    let outcome = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo 订单#2026"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(outcome.matched && outcome.is_ok());
    bot.assert_sent_texts(&["查询订单 2026"]);
    bot.clear();

    // 5. 权限等级拦截：普通成员无法触发 GroupAdmin 分组指令，群管理员可通过。
    let denied = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo ban 777"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(!denied.matched);
    bot.assert_no_actions();

    let allowed = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo ban 777"),
            PermissionLevel::GroupAdmin,
        )
        .await
        .unwrap();
    assert!(allowed.matched && allowed.is_ok());
    bot.assert_sent_texts(&["已执行管理指令: 777"]);
    bot.clear();

    // 6. 分组守卫拦截：守卫返回的 CommandRejection::reply 正常回复到群里，业务 handler 不执行。
    let guarded = mounted
        .dispatch(
            &bot,
            &group_event(1001, 999, "/demo ban 777"),
            PermissionLevel::GroupAdmin,
        )
        .await
        .unwrap();
    assert!(guarded.matched && guarded.is_ok());
    bot.assert_sent_texts(&["守卫拒绝：受限管理员"]);
    bot.clear();

    // 7. 错误隔离断言：
    //    - CommandRejection::reply 发送友好提示到 TestBot，不记为内部错误；
    //    - CommandRejection::silent 不发消息，不记为内部错误；
    //    - 内部错误（如 NuonoError 通过 `?` 传播）只记录在 outcome.errors，绝不原样发到聊天群！
    let reply_rejection = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo greet"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(reply_rejection.matched && reply_rejection.is_ok());
    bot.assert_sent_texts(&["请提供称呼"]);
    bot.clear();

    let silent = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo silent_reject"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(silent.matched && silent.is_ok());
    bot.assert_no_actions();

    let internal_err = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo fail_internal"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(internal_err.matched);
    assert!(internal_err.blocked);
    assert!(!internal_err.is_ok());
    assert_eq!(internal_err.errors.len(), 1);
    assert!(internal_err.errors[0].contains("SENSITIVE_INTERNAL_DETAIL"));
    bot.assert_no_actions();

    // 8. ServicePolicy 区域限制、封禁拦截与禁用单条指令。
    let banned = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo greet 小明"),
            ActorPermission::Banned,
        )
        .await
        .unwrap();
    assert!(!banned.matched && banned.blocked);
    bot.assert_no_actions();

    let policy = mounted.policy().clone().area(PluginArea::Group);
    mounted.set_policy(policy);
    let private_blocked = mounted
        .dispatch(
            &bot,
            &private_event(42, "/demo greet 小明"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(!private_blocked.matched);
    bot.assert_no_actions();

    mounted.disable_command("greet");
    let disabled_cmd = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "!hi 小红"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(!disabled_cmd.matched);
    bot.assert_no_actions();

    // 9. 群聊 @机器人 前导剥离与 to_me 限制。
    let unmentioned = mounted
        .dispatch(
            &bot,
            &group_event(1001, 42, "/demo callme 小明"),
            PermissionLevel::Everyone,
        )
        .await
        .unwrap();
    assert!(!unmentioned.matched);
    bot.assert_no_actions();

    let mentioned_event = serde_json::json!({
        "post_type": "message",
        "message_type": "group",
        "self_id": 10000,
        "group_id": 1001,
        "user_id": 42,
        "message_id": 99,
        "raw_message": "[CQ:at,qq=10000] /demo callme 小明",
        "message": [
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": " /demo callme 小明"}}
        ]
    });
    let mentioned = mounted
        .dispatch(&bot, &mentioned_event, PermissionLevel::Everyone)
        .await
        .unwrap();
    assert!(mentioned.matched && mentioned.is_ok());
    bot.assert_sent_texts(&["你好，小明（前缀=/demo）"]);
    bot.clear();

    mounted.shutdown().await.unwrap();
}
