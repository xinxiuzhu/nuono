//! 生产环境插件 SDK 集成测试桩；仅用于测试，不会随框架默认安装。
use std::sync::Arc;

use nuono_plugin::agent::{AgentTool, AgentToolContext};
use nuono_plugin::core::event_bus::{Event as BusEvent, EventHandler, EventResult, EventType};
use nuono_plugin::db::{PluginMigrationForBackend, PluginSqlValue};
use nuono_plugin::plugin::{PluginSecretField, PluginWebAccessPolicy};
use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin::web::{Json, OptionalWebUser, PluginWebRouter, WebBody, WebHeaders, post};

#[derive(Default)]
struct Probe;

struct Receipt(std::path::PathBuf);

impl Drop for Receipt {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"stopped");
    }
}

struct BusHandler(PluginContext);

#[async_trait]
impl EventHandler for BusHandler {
    fn event_types(&self) -> Vec<EventType> {
        vec![EventType::PluginEvent("probe".into())]
    }

    async fn handle(&self, _: &BusEvent) -> anyhow::Result<EventResult> {
        self.0.global_state()?.set("bus", 1, "yes").await?;
        Ok(EventResult::Continue)
    }
}

async fn native(
    bot: Bot,
    SenderId(user): SenderId,
    CmdState(ctx): CmdState<PluginContext>,
) -> CommandResult {
    bot.send(format!("native:{user}")).await?;
    ctx.global_state()?.set("native", 1, "yes").await?;
    Ok(())
}

async fn command(bot: Bot) -> CommandResult {
    bot.send("command").await?;
    let _ = bot.get_group_list().await?;
    Ok(())
}

async fn keyword(bot: Bot) -> CommandResult {
    bot.send("keyword").await?;
    Ok(())
}

struct ProbeTool;

#[async_trait]
impl AgentTool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "Store probe"
    }

    async fn call(&self, ctx: AgentToolContext, _: Value) -> NuonoResult<Value> {
        let store = ctx.db.unwrap();
        store
            .save_ai_conversation("native-probe", "user", "hello")
            .await?;
        let memory = store.get_agent_memory(42).await?;
        let conversations = store.recent_ai_conversations("native-probe", 2).await?;
        Ok(json!({"memory": memory, "conversations": conversations.len()}))
    }
}

struct ProbeLifecycle {
    ctx: PluginContext,
}

#[async_trait]
impl MountedLifecycle for ProbeLifecycle {
    async fn on_enable(&mut self) -> NuonoResult<()> {
        let mut signals = self.ctx.host_framework_control().subscribe();
        let control = self.ctx.clone();
        self.ctx.spawn("control", async move {
            if let Ok(signal) = signals.recv().await
                && let Ok(state) = control.global_state()
            {
                let _ = state.set("control", 1, signal.reason()).await;
            }
        });
        let task_ctx = self.ctx.clone();
        self.ctx.spawn("probe", async move {
            let _receipt = Receipt(task_ctx.data_dir().join("task-stopped"));
            // 在业务事件可正常接收并派发后，再写入任务启动回执。
            task_ctx
                .event_bus()
                .publish(BusEvent::new(
                    EventType::PluginEvent("probe".into()),
                    0,
                    Value::Null,
                ))
                .await;
            if let Ok(state) = task_ctx.global_state() {
                let _ = state.set("task-started", 1, "yes").await;
            }
            std::future::pending::<()>().await;
        });
        Ok(())
    }

    async fn on_event(&self, event: &Event) -> NuonoResult<PluginResponse> {
        if event["panic"] == true {
            panic!("intentional native callback panic");
        }
        if event["hang"] == true {
            let _receipt = Receipt(self.ctx.data_dir().join("request-stopped"));
            self.ctx
                .global_state()?
                .set("request-started", 1, "yes")
                .await?;
            std::future::pending::<()>().await;
        }
        Ok(event.reply_text(
            self.ctx.current_config()["greeting"]
                .as_str()
                .unwrap_or("hello"),
        ))
    }

    async fn on_message(&self, event: &Event, _: &str, _: &str) -> NuonoResult<PluginResponse> {
        Ok(event.reply_text("wait-reply"))
    }

    async fn on_config_changed(&mut self, config: &Value) -> NuonoResult<()> {
        if config["reject"] == true {
            return Err(NuonoError::ConfigValidation("rejected config".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl Plugin for Probe {
    fn describe(&self) -> PluginDescriptor {
        let sql = "CREATE TABLE IF NOT EXISTS sdk_probe_values (value TEXT PRIMARY KEY)";
        PluginDescriptor::new("sdk-probe", "0.0.1", "Unified SDK integration probe")
            .config_fields(vec![nuono_plugin::PluginConfigField::text(
                "greeting",
                "Greeting",
                "Probe response",
                "hello",
            )])
            .secret_fields(vec![PluginSecretField::new("token", "Token", "probe")])
            .migrations(vec![PluginMigrationForBackend {
                version: 1,
                description: "native probe".into(),
                pg_sql: sql.into(),
                sqlite_sql: format!("{sql} STRICT"),
            }])
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        ctx.global_state()?.set("loaded", 1, "yes").await?;
        ctx.db()
            .execute(
                "INSERT INTO sdk_probe_values (value) VALUES ($1) ON CONFLICT (value) DO NOTHING",
                vec![PluginSqlValue::Text(r#"{"value":"sql-probe"}"#.into())],
            )
            .await?;
        if ctx
            .db()
            .query_json("SELECT value AS data FROM sdk_probe_values", vec![])
            .await?
            .is_empty()
        {
            return Err(NuonoError::Internal("SQL lost".into()));
        }
        ctx.secrets().set("token", "secret").await?;
        if ctx.secrets().get("token").await?.as_deref() != Some("secret") {
            return Err(NuonoError::Internal("secret lost".into()));
        }
        let _ = ctx
            .permission_manager()
            .try_evaluate(&json!({"user_id":456,"self_id":123,"message_type":"private"}))
            .await?;
        ctx.command_stats().record_command(
            "discord",
            "bot:001",
            "probe",
            "user:001",
            Some("group:001"),
        );
        let _ = ctx.command_stats().get_summary("discord", "bot:001");
        if ctx.cooldown_tracker().is_user_on_cooldown("user:001", 1) {
            return Err(NuonoError::Internal("initial cooldown".into()));
        }
        ctx.cooldown_tracker().reset_user("user:001");
        ctx.event_bus().subscribe(Arc::new(BusHandler(ctx.clone())));
        if ctx.config()["hang_load"] == true {
            ctx.global_state()?.set("load-hanging", 1, "yes").await?;
            std::future::pending::<()>().await;
        }

        let group = CommandGroup::with_state(ctx.clone())
            .command("native", native)
            .command("command", command)
            .keyword_with("keyword", keyword, |t| t.block(false));

        let router = PluginWebRouter::new().route(
            "/echo",
            post(
                |WebBody(body): WebBody,
                 WebHeaders(headers): WebHeaders,
                 OptionalWebUser(user): OptionalWebUser| async move {
                    Json(json!({
                        "body": body,
                        "opaque": headers.get("x-opaque").map(|v| v.as_bytes()),
                        "user": user,
                    }))
                },
            )
            .access(PluginWebAccessPolicy::Public),
        );

        Ok(MountedPlugin::new()
            .with_group(group)
            .with_tool(ProbeTool)
            .with_web(router)
            .with_lifecycle(ProbeLifecycle { ctx }))
    }
}

register_plugin!(Probe);
