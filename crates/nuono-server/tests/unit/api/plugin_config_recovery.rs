use super::*;
use nuono_host_ext::PluginDescriptorHostExt;
use nuono_runtime::{
    AgentContext, AgentTool, AgentToolContext,
    core::{
        command::{Command, CommandHandler},
        config_schema::{ConfigFieldOption, PluginConfigField},
        trigger::MatchData,
    },
    plugin::{Event, LoadedPlugin, Plugin, PluginRole, PluginWebAccessPolicy},
};
use sea_orm::ConnectionTrait;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct LifecycleProbe {
    events: std::sync::Mutex<Vec<&'static str>>,
    background_started: Notify,
    background_cancelled: AtomicUsize,
}

impl LifecycleProbe {
    fn record(&self, event: &'static str) {
        self.events.lock().unwrap().push(event);
    }

    fn snapshot(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
}

struct TaskDropGuard(Arc<LifecycleProbe>);
impl Drop for TaskDropGuard {
    fn drop(&mut self) {
        self.0.background_cancelled.fetch_add(1, Ordering::SeqCst);
    }
}

struct DummyCmd;
#[async_trait::async_trait]
impl CommandHandler for DummyCmd {
    async fn handle(
        &self,
        _bot: &nuono_plugin::api::Bot,
        _event: &Event<'_>,
        _matched: MatchData,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct EchoTool;
#[async_trait::async_trait]
impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "热恢复验证工具"
    }

    async fn call(
        &self,
        _ctx: AgentToolContext,
        args: Value,
    ) -> nuono_runtime::error::Result<Value> {
        Ok(json!({ "ok": true, "echo": args }))
    }
}

struct RecoveryFixturePlugin {
    name: &'static str,
    display_name: &'static str,
    probe: Arc<LifecycleProbe>,
}

struct RecoveryLifecycle {
    probe: Arc<LifecycleProbe>,
}

#[async_trait::async_trait]
impl nuono_plugin::MountedLifecycle for RecoveryLifecycle {
    async fn on_enable(&mut self) -> nuono_plugin::NuonoResult<()> {
        self.probe.record("on_enable");
        Ok(())
    }
}

#[async_trait::async_trait]
impl Plugin for RecoveryFixturePlugin {
    fn describe(&self) -> nuono_plugin::PluginDescriptor {
        nuono_plugin::PluginDescriptor::new(self.name, "1.2.3", "配置冲突隔离与后台修复接口验收桩")
            .display_name(self.display_name)
            .config_fields(vec![
                PluginConfigField::number("timeout_secs", "超时秒数", "单位秒", 60)
                    .with_min(1)
                    .with_max(120),
                PluginConfigField::select(
                    "mode",
                    "运行模式",
                    "",
                    "fast",
                    vec![
                        ConfigFieldOption {
                            value: "fast".into(),
                            label: "快速".into(),
                        },
                        ConfigFieldOption {
                            value: "safe".into(),
                            label: "稳健".into(),
                        },
                    ],
                ),
                PluginConfigField::password("api_token", "访问令牌", ""),
            ])
            .host_extensions(|ext| ext.plugin_role(PluginRole::Feature))
    }

    async fn mount(
        &self,
        ctx: nuono_runtime::plugin::PluginContext,
    ) -> nuono_plugin::NuonoResult<nuono_plugin::MountedPlugin> {
        self.probe.record("on_load");
        let probe = self.probe.clone();
        ctx.spawn("recovery-bg-task", async move {
            let _guard = TaskDropGuard(probe.clone());
            probe.background_started.notify_one();
            std::future::pending::<()>().await;
        });
        let plugin_name = self.name;
        let router = nuono_plugin::PluginWebRouter::new().route(
            "/ping",
            nuono_plugin::web::get(move || async move {
                nuono_plugin::web::Json(json!({ "route": "ok", "plugin": plugin_name }))
            })
            .access(PluginWebAccessPolicy::Public),
        );
        Ok(nuono_plugin::MountedPlugin::new()
            .with_commands(vec![Command::new("ping", Arc::new(DummyCmd))])
            .with_tool(EchoTool)
            .with_web(router)
            .with_lifecycle(RecoveryLifecycle {
                probe: self.probe.clone(),
            }))
    }
}

async fn send_with_if_match(
    f: &Fixture,
    method: &str,
    path: &str,
    token: &str,
    revision: &str,
    body: Value,
) -> (StatusCode, Value) {
    const CSRF: &str = "fixture-csrf";
    json_response(
        f.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .header("x-csrf-token", CSRF)
                    .header("cookie", format!("csrf_token={CSRF}"))
                    .header("if-match", format!("\"{revision}\""))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await
}

async fn get_plugin_web(f: &Fixture, path: &str, token: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = crate::http_server::router(f.state.clone())
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, bytes.to_vec())
}

#[tokio::test]
async fn config_conflict_plugin_is_isolated_inspectable_and_repairable_over_http() {
    let f = Fixture::new(true).await;
    let owner = f.session("recovery-owner", "owner").await;
    let broken_probe = Arc::new(LifecycleProbe::default());
    let healthy_probe = Arc::new(LifecycleProbe::default());

    // 为 broken_cfg 预置多字段配置冲突（类型错误 + 枚举非法 + 密钥类型损坏 + 废弃字段）。
    f.state
        .db
        .sync_plugin("broken_cfg", "1.2.3", &json!({}))
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    f.state
        .db
        .orm()
        .execute_raw(sea_orm::Statement::from_sql_and_values(
            f.state.db.backend(),
            "UPDATE nuono_plugins SET enabled = TRUE, config_json = $1, revision = 2, updated_at_ms = $2 WHERE plugin_id = 'broken_cfg'",
            [
                json!({
                    "timeout_secs": "bad",
                    "mode": "unknown",
                    "api_token": 999,
                    "list_limit": 60
                })
                .to_string()
                .into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();

    f.state
        .manager
        .plugin_host
        .init_with_plugins(vec![
            LoadedPlugin::new(RecoveryFixturePlugin {
                name: "broken_cfg",
                display_name: "配置异常测试插件",
                probe: broken_probe.clone(),
            }),
            LoadedPlugin::new(RecoveryFixturePlugin {
                name: "healthy_cfg",
                display_name: "健康测试插件",
                probe: healthy_probe.clone(),
            }),
        ])
        .await
        .expect("单插件配置冲突不得阻断其余插件初始化");

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        healthy_probe.background_started.notified(),
    )
    .await
    .expect("健康插件后台任务应正常启动");
    assert_eq!(healthy_probe.snapshot(), vec!["on_load", "on_enable"]);
    assert!(broken_probe.snapshot().is_empty());

    // 修复前：冲突插件不暴露任何触发器、工具或 Web 路由。
    assert!(
        !f.state
            .manager
            .plugin_host
            .trigger_registry()
            .get_all_commands()
            .iter()
            .any(|cmd| cmd.plugin_name.as_deref() == Some("broken_cfg"))
    );
    assert!(
        f.state
            .manager
            .plugin_host
            .tool_registry()
            .get("plugin.broken_cfg.echo")
            .is_none()
    );
    let (pre_unauth_status, _) = get_plugin_web(&f, "/api/plugin/broken_cfg/ping", None).await;
    assert_eq!(pre_unauth_status, StatusCode::UNAUTHORIZED);
    let (pre_route_status, _) =
        get_plugin_web(&f, "/api/plugin/broken_cfg/ping", Some(&owner)).await;
    assert_eq!(pre_route_status, StatusCode::NOT_FOUND);

    // 1. 列表接口可见两个插件，且冲突插件带有 config_error 标记、健康插件正常启用。
    let (status, list) = f.authenticated("/api/plugins", &owner).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["data"].as_array().unwrap();
    let broken_item = items
        .iter()
        .find(|item| item["name"] == "broken_cfg")
        .unwrap();
    assert_eq!(broken_item["enabled"], false);
    assert_eq!(broken_item["display_name"], "配置异常测试插件");
    assert!(broken_item["config_error"].as_str().is_some());
    let healthy_item = items
        .iter()
        .find(|item| item["name"] == "healthy_cfg")
        .unwrap();
    assert_eq!(healthy_item["enabled"], true);
    assert!(healthy_item.get("config_error").is_none());

    // 2. 详情接口保留元数据、config_fields、schema、revision 以及脱敏后的结构化字段错误。
    let (status, detail) = f.authenticated("/api/plugins/broken_cfg", &owner).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let data = &detail["data"];
    assert_eq!(data["status"], "config_error");
    assert_eq!(data["display_name"], "配置异常测试插件");
    assert_eq!(data["version"], "1.2.3");
    assert_eq!(data["config_fields"].as_array().unwrap().len(), 3);
    let rev1 = data["config_status"]["revision"]
        .as_str()
        .expect("异常插件必须返回当前配置版本号")
        .to_owned();
    let field_errors = data["config_status"]["field_errors"].as_array().unwrap();
    assert_eq!(field_errors.len(), 3);
    let token_error = field_errors
        .iter()
        .find(|item| item["field"] == "api_token")
        .unwrap();
    assert_eq!(token_error["redacted"], true);
    assert!(token_error.get("old_value").is_none());
    let timeout_error = field_errors
        .iter()
        .find(|item| item["field"] == "timeout_secs")
        .unwrap();
    assert_eq!(timeout_error["old_value"], "bad");

    // 3. 修复前尝试直接启用必须被拦截。
    let (status, toggle_err) = f
        .authenticated_json(
            "POST",
            "/api/plugins/broken_cfg/toggle",
            &owner,
            json!({"enabled": true, "expected_revision": rev1}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{toggle_err}");
    assert_eq!(toggle_err["success"], false);

    // 4. 分步修复：先单字段重置 timeout_secs 与 api_token，再覆盖保存 mode。
    let (status, reply) = send_with_if_match(
        &f,
        "DELETE",
        "/api/plugins/broken_cfg/config",
        &owner,
        &rev1,
        json!(["timeout_secs", "api_token"]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["success"], true);

    let (status, mid_status) = f
        .authenticated("/api/plugins/broken_cfg/config/status", &owner)
        .await;
    assert_eq!(status, StatusCode::OK, "{mid_status}");
    let rev2 = mid_status["data"]["revision"].as_str().unwrap().to_owned();
    let mid_errors = mid_status["data"]["field_errors"].as_array().unwrap();
    assert_eq!(mid_errors.len(), 1);
    assert_eq!(mid_errors[0]["field"], "mode");

    let (status, reply) = send_with_if_match(
        &f,
        "POST",
        "/api/plugins/broken_cfg/config",
        &owner,
        &rev2,
        json!({"mode": "safe"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["success"], true);

    let (status, fixed_detail) = f.authenticated("/api/plugins/broken_cfg", &owner).await;
    assert_eq!(status, StatusCode::OK, "{fixed_detail}");
    assert_eq!(fixed_detail["data"]["status"], "inactive");
    assert!(fixed_detail["data"]["config_status"]["error"].is_null());
    assert!(
        fixed_detail["data"]["config_status"]
            .get("field_errors")
            .is_none()
    );
    let rev3 = fixed_detail["data"]["config_status"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    // 5. 修复完成后通过 toggle 启用，确认完整热恢复（on_load -> on_enable、后台任务作用域、触发器、工具与 Web 路由全部生效）。
    let (status, enabled_reply) = f
        .authenticated_json(
            "POST",
            "/api/plugins/broken_cfg/toggle",
            &owner,
            json!({"enabled": true, "expected_revision": rev3}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enabled_reply}");
    assert_eq!(enabled_reply["success"], true);

    assert_eq!(
        broken_probe.snapshot(),
        vec!["on_load", "on_enable"],
        "热恢复必须按顺序完整执行 on_load 和 on_enable"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        broken_probe.background_started.notified(),
    )
    .await
    .expect("热恢复后 on_load 在 PluginTaskScope 中派生的后台任务必须实际运行");

    // 触发器/命令已完整注册并体现在详情接口。
    let (status, active_detail) = f.authenticated("/api/plugins/broken_cfg", &owner).await;
    assert_eq!(status, StatusCode::OK, "{active_detail}");
    assert_eq!(active_detail["data"]["status"], "active");
    assert!(
        active_detail["data"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cmd| cmd["name"] == "ping"),
        "热恢复后插件指令/触发器必须完整注册"
    );

    // Agent 工具已完整注册且可实际执行。
    let tool = f
        .state
        .manager
        .plugin_host
        .tool_registry()
        .get("plugin.broken_cfg.echo")
        .expect("热恢复后 Agent 工具必须完整注册");
    let tool_out = tool
        .call(
            AgentToolContext::new(
                AgentContext::from_runtime_event(
                    1,
                    &json!({"post_type": "message", "user_id": 42}),
                )
                .unwrap(),
            ),
            json!({"hello": "world"}),
        )
        .await
        .expect("热恢复后的插件工具应能正常执行");
    assert_eq!(tool_out["ok"], true);
    assert_eq!(tool_out["echo"]["hello"], "world");

    // 插件 Web 路由已动态挂载且 Public 访问策略生效，无需鉴权即可响应 HTTP 请求。
    let (route_status, route_body) = get_plugin_web(&f, "/api/plugin/broken_cfg/ping", None).await;
    assert_eq!(route_status, StatusCode::OK);
    let route_json: Value = serde_json::from_slice(&route_body).unwrap();
    assert_eq!(route_json, json!({"route": "ok", "plugin": "broken_cfg"}));

    // 再次停用应能干净回收热恢复阶段创建的任务作用域并注销工具与路由。
    let rev4 = active_detail["data"]["config_status"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, disable_reply) = f
        .authenticated_json(
            "POST",
            "/api/plugins/broken_cfg/toggle",
            &owner,
            json!({"enabled": false, "expected_revision": rev4}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disable_reply}");
    assert_eq!(broken_probe.background_cancelled.load(Ordering::SeqCst), 1);
    assert!(
        f.state
            .manager
            .plugin_host
            .tool_registry()
            .get("plugin.broken_cfg.echo")
            .is_none()
    );
    let (post_disable_status, _) =
        get_plugin_web(&f, "/api/plugin/broken_cfg/ping", Some(&owner)).await;
    assert_eq!(post_disable_status, StatusCode::NOT_FOUND);

    // 6. 验证 HTTP 保存链路只持久化显式差异。
    let (status, healthy_detail) = f.authenticated("/api/plugins/healthy_cfg", &owner).await;
    assert_eq!(status, StatusCode::OK, "{healthy_detail}");
    let healthy_rev = healthy_detail["data"]["config_status"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, reply) = send_with_if_match(
        &f,
        "POST",
        "/api/plugins/healthy_cfg/config",
        &owner,
        &healthy_rev,
        json!({"timeout_secs": 60, "mode": "safe"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["success"], true);
    let saved = f
        .state
        .db
        .plugin_configuration("healthy_cfg")
        .await
        .unwrap();
    assert_eq!(
        saved.values,
        serde_json::Map::from_iter([("mode".into(), json!("safe"))]),
        "与默认值相同的 timeout_secs=60 不应写入数据库"
    );

    f.close().await;
}

#[tokio::test]
async fn mixed_same_version_obsolete_and_conflict_repairs_via_post_and_delete_over_http() {
    for use_delete in [false, true] {
        let f = Fixture::new(true).await;
        let owner = f.session("mixed-http-owner", "owner").await;
        let member_id = f
            .state
            .db
            .create_user(NewUser {
                username: "mixed-http-member".into(),
                email: None,
                password: "correct-horse-battery".into(),
                role: "user".into(),
                status: "active".into(),
                email_verified: true,
            })
            .await
            .unwrap()
            .id;
        let group_id = f
            .state
            .db
            .ensure_group(
                &nuono_runtime::db::groups::GroupIdentity::onebot("667788"),
                "mixed-http-group",
            )
            .await
            .unwrap()
            .id;

        // 模拟同版本升级「删除字段 deleted_a（同时存在于全局、用户覆盖与群覆盖）+ 破坏性修改 timeout_secs」。
        f.state
            .db
            .sync_plugin("mixed_http_cfg", "1.2.3", &json!({}))
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        f.state
            .db
            .orm()
            .execute_raw(sea_orm::Statement::from_sql_and_values(
                f.state.db.backend(),
                "UPDATE nuono_plugins SET enabled = TRUE, allow_user_overrides = TRUE, allow_group_overrides = TRUE, config_json = $1, revision = 2, updated_at_ms = $2 WHERE plugin_id = 'mixed_http_cfg'",
                [
                    json!({
                        "deleted_a": 123,
                        "timeout_secs": "not-an-int",
                        "mode": "safe"
                    })
                    .to_string()
                    .into(),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
        f.state
            .db
            .orm()
            .execute_raw(sea_orm::Statement::from_sql_and_values(
                f.state.db.backend(),
                "INSERT INTO nuono_plugin_overrides (plugin_id, user_id, group_id, enabled, config_patch_json, service_patch_json, revision, created_at_ms, updated_at_ms) VALUES ('mixed_http_cfg', $1, NULL, NULL, $2, '{}', 1, $3, $3)",
                [
                    member_id.into(),
                    json!({"deleted_a": 456}).to_string().into(),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
        f.state
            .db
            .orm()
            .execute_raw(sea_orm::Statement::from_sql_and_values(
                f.state.db.backend(),
                "INSERT INTO nuono_plugin_overrides (plugin_id, user_id, group_id, enabled, config_patch_json, service_patch_json, revision, created_at_ms, updated_at_ms) VALUES ('mixed_http_cfg', NULL, $1, NULL, $2, '{}', 1, $3, $3)",
                [
                    group_id.into(),
                    json!({"deleted_a": 789}).to_string().into(),
                    now.into(),
                ],
            ))
            .await
            .unwrap();

        let probe = Arc::new(LifecycleProbe::default());
        f.state
            .manager
            .plugin_host
            .init_with_plugins(vec![LoadedPlugin::new(RecoveryFixturePlugin {
                name: "mixed_http_cfg",
                display_name: "混合变更测试插件",
                probe: probe.clone(),
            })])
            .await
            .unwrap();

        let (status, detail) = f.authenticated("/api/plugins/mixed_http_cfg", &owner).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["data"]["status"], "config_error");
        let rev = detail["data"]["config_status"]["revision"]
            .as_str()
            .unwrap()
            .to_owned();

        // 显式提交已删除的未声明字段 deleted_a 仍被拦截。
        let (bad_status, bad_reply) = if use_delete {
            send_with_if_match(
                &f,
                "DELETE",
                "/api/plugins/mixed_http_cfg/config",
                &owner,
                &rev,
                json!(["deleted_a"]),
            )
            .await
        } else {
            send_with_if_match(
                &f,
                "POST",
                "/api/plugins/mixed_http_cfg/config",
                &owner,
                &rev,
                json!({"deleted_a": 1}),
            )
            .await
        };
        assert_eq!(bad_status, StatusCode::BAD_REQUEST, "{bad_reply}");

        // 修复冲突字段 timeout_secs：必须顺带原子清理全局与覆盖表中残留的 deleted_a，不能触发未声明字段拦截。
        let (repair_status, repair_reply) = if use_delete {
            send_with_if_match(
                &f,
                "DELETE",
                "/api/plugins/mixed_http_cfg/config",
                &owner,
                &rev,
                json!(["timeout_secs"]),
            )
            .await
        } else {
            send_with_if_match(
                &f,
                "POST",
                "/api/plugins/mixed_http_cfg/config",
                &owner,
                &rev,
                json!({"timeout_secs": 45}),
            )
            .await
        };
        assert_eq!(
            repair_status,
            StatusCode::OK,
            "修复提交失败（use_delete={use_delete}）: {repair_reply}"
        );
        assert_eq!(repair_reply["success"], true);

        let (status, fixed) = f.authenticated("/api/plugins/mixed_http_cfg", &owner).await;
        assert_eq!(status, StatusCode::OK, "{fixed}");
        assert_eq!(fixed["data"]["status"], "inactive");
        assert!(fixed["data"]["config_status"]["error"].is_null());

        let saved = f
            .state
            .db
            .plugin_configuration("mixed_http_cfg")
            .await
            .unwrap();
        assert!(!saved.values.contains_key("deleted_a"));
        assert_eq!(saved.values["mode"], "safe");
        assert!(
            f.state
                .db
                .plugin_override(
                    "mixed_http_cfg",
                    nuono_runtime::db::plugin_overrides::OverrideTarget::User(member_id),
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.state
                .db
                .plugin_override(
                    "mixed_http_cfg",
                    nuono_runtime::db::plugin_overrides::OverrideTarget::Group(group_id),
                )
                .await
                .unwrap()
                .is_none()
        );

        let next_rev = fixed["data"]["config_status"]["revision"]
            .as_str()
            .unwrap()
            .to_owned();
        let (toggle_status, toggle_reply) = f
            .authenticated_json(
                "POST",
                "/api/plugins/mixed_http_cfg/toggle",
                &owner,
                json!({"enabled": true, "expected_revision": next_rev}),
            )
            .await;
        assert_eq!(toggle_status, StatusCode::OK, "{toggle_reply}");
        assert_eq!(probe.snapshot(), vec!["on_load", "on_enable"]);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe.background_started.notified(),
        )
        .await
        .unwrap();

        f.close().await;
    }
}
