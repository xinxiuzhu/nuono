//! 消息热路径吞吐、延迟、SQL 穿透与 OneBot 单连接多群并发基准测试（复用生产级 `MiMalloc`）。
//!
//! 用于在第二波性能优化前后，以同一组真实工作负载复测：
//! - 基准 A1：1000 条常规群消息经 `EventKernel` 完整入站流水线的吞吐、P50/P95/P99 延迟与 SQL 次数；
//! - 基准 A2：200 条命中插件指令的群消息端到端延迟与 SQL 次数；
//! - 基准 B：1000 次权限评估（`PermissionManager::evaluate`）与语言解析（`LocaleService::resolve`）微基准；
//! - 基准 C：OneBot 单 WebSocket 连接多群并发延迟（1 个慢群 150ms 回调 + 8 个快群消息 + 1 条同群顺序校验）；
//! - 基准 D：活动统计批量入队与数据库落盘延迟及 SQL 写入次数。

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::{Sink, Stream};
use nuono_adapter_fixture::FixtureAdapter;
use nuono_app::localization::{LocaleScope, LocaleService};
use nuono_app::transport::TransportFrame;
use nuono_domain::{
    BotIdentity, ConversationRef, IdentityKind, IdentityRef, IdentityScheme, Platform,
};
use nuono_plugin::{
    Command, CommandHandler, Event, MatchData, MountedLifecycle, MountedPlugin, Plugin,
    PluginContext, PluginDescriptor, PluginResponse,
};
use nuono_runtime::config::{ConfigManager, DatabaseConfig, PluginConfigManager};
use nuono_runtime::core::{ConnectionManager, Paths};
use nuono_runtime::db::Database;
use nuono_runtime::plugin::LoadedPlugin;
use nuono_runtime::service::stats::ActivityFilter;
use serde_json::json;
use tokio::sync::mpsc;
use tracing_subscriber::layer::SubscriberExt;

#[global_allocator]
static GLOBAL_ALLOCATOR: nuono_server::MiMalloc = nuono_server::MiMalloc;

static SQL_QUERY_COUNT: AtomicU64 = AtomicU64::new(0);

/// 统计进程内 `sqlx::query` 执行次数的轻量级追踪层，精准反映真实 SQLite 查询次数。
struct SqlCounterLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SqlCounterLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() == "sqlx::query" {
            SQL_QUERY_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn reset_sql_count() {
    SQL_QUERY_COUNT.store(0, Ordering::SeqCst);
}

fn sql_count() -> u64 {
    SQL_QUERY_COUNT.load(Ordering::SeqCst)
}

fn percentile_us(sorted_us: &[u64], pct: f64) -> u64 {
    if sorted_us.is_empty() {
        return 0;
    }
    let idx = ((sorted_us.len() as f64 - 1.0) * pct).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

/// 内存直连的双向 `TransportFrame` 通道，用于免端口驱动真实 `ConnectionManager::handle_inbound_ws`。
struct InMemorySocket {
    inbound: mpsc::UnboundedReceiver<TransportFrame>,
    outbound: mpsc::UnboundedSender<TransportFrame>,
}

impl Stream for InMemorySocket {
    type Item = std::result::Result<TransportFrame, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inbound.poll_recv(cx) {
            Poll::Ready(Some(frame)) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<TransportFrame> for InMemorySocket {
    type Error = String;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: TransportFrame) -> Result<(), Self::Error> {
        self.outbound
            .send(item)
            .map_err(|_| "outbound channel closed".to_owned())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

struct NoopCommand;

#[async_trait::async_trait]
impl CommandHandler for NoopCommand {
    async fn handle(
        &self,
        _bot: &nuono_plugin::api::Bot,
        _event: &Event<'_>,
        _data: MatchData,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct NoopLifecycle;

#[async_trait::async_trait]
impl MountedLifecycle for NoopLifecycle {
    async fn on_event(&self, _event: &Event) -> nuono_plugin::NuonoResult<PluginResponse> {
        Ok(PluginResponse::Continue)
    }
}

/// 模拟常见业务插件：挂载生命周期监听与 3 条命令，还原真实触发器表与插件分发规模。
struct BackgroundPlugin {
    idx: usize,
}

#[async_trait::async_trait]
impl Plugin for BackgroundPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new(
            format!("bg-plugin-{}", self.idx),
            "1.0.0",
            "热路径基准测试占位插件",
        )
        .prefix([format!("p{}", self.idx)])
    }

    async fn mount(&self, _ctx: PluginContext) -> nuono_plugin::NuonoResult<MountedPlugin> {
        let handler = Arc::new(NoopCommand);
        Ok(MountedPlugin::new()
            .with_commands([
                Command::new(format!("info{}", self.idx), handler.clone()),
                Command::new(format!("rank{}", self.idx), handler.clone()),
                Command::new(format!("panel{}", self.idx), handler),
            ])
            .with_lifecycle(NoopLifecycle))
    }
}

struct BenchCommand;

#[async_trait::async_trait]
impl CommandHandler for BenchCommand {
    async fn handle(
        &self,
        bot: &nuono_plugin::api::Bot,
        event: &Event<'_>,
        data: MatchData,
    ) -> anyhow::Result<()> {
        let group_id = event.group_id().unwrap_or(0);
        if data.full_match == "slow" {
            tokio::time::sleep(Duration::from_millis(150)).await;
            bot.send(format!("slow:{group_id}")).await?;
        } else {
            bot.send(format!("fast:{group_id}")).await?;
        }
        Ok(())
    }
}

struct BenchPlugin;

#[async_trait::async_trait]
impl Plugin for BenchPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("bench-dispatch", "1.0.0", "基准测试慢快指令插件").prefix(["b"])
    }

    async fn mount(&self, _ctx: PluginContext) -> nuono_plugin::NuonoResult<MountedPlugin> {
        let handler = Arc::new(BenchCommand);
        Ok(MountedPlugin::new().with_commands([
            Command::new("slow", handler.clone()),
            Command::new("fast", handler),
        ]))
    }
}

fn build_group_message(
    bot_id: i64,
    group_id: i64,
    user_id: i64,
    msg_id: i64,
    text: &str,
) -> (String, serde_json::Value) {
    let event = json!({
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "time": 1_735_500_000_i64,
        "self_id": bot_id,
        "group_id": group_id,
        "user_id": user_id,
        "message_id": msg_id,
        "sender": {
            "user_id": user_id,
            "nickname": format!("user-{user_id}"),
            "role": "member"
        },
        "raw_message": text,
        "message": [
            { "type": "text", "data": { "text": text } }
        ]
    });
    (event.to_string(), event)
}

async fn wait_activity_messages(db: &Database, target_messages: i64) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let report = db.activity_report(ActivityFilter::default()).await?;
        if report.totals.messages >= target_messages {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "等待活动统计落盘超时：当前={}，期望>={}",
                report.totals.messages,
                target_messages
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let subscriber = tracing_subscriber::Registry::default().with(SqlCounterLayer);
    let _ = tracing::subscriber::set_global_default(subscriber);

    println!("=== Nuono 消息热路径与并发性能基准（MiMalloc）===");

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let paths = Paths::with_root(root);
    paths.ensure_private_dirs();
    std::fs::create_dir_all(paths.db_dir())?;

    let db_path = paths.db_dir().join("hotpath_bench.db");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let db = Database::from_config(&DatabaseConfig {
        url: db_url.clone(),
        max_connections: 5,
    })
    .await?;

    let cfg_path = root.join("nuono.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "host = \"127.0.0.1\"\nport = 9924\n\n[database]\nurl = \"{}\"\nmax_connections = 5\n\n[log]\nshow_receive = false\nshow_send = false\n",
            db_url
        ),
    )?;
    let config = Arc::new(ConfigManager::load(Some(cfg_path)).await?);
    config.attach_database(db.clone()).await?;
    let plugin_config = Arc::new(PluginConfigManager::with_legacy_database(
        paths.data.clone(),
        db.clone(),
    ));
    let manager = ConnectionManager::new(
        db.clone(),
        paths.clone(),
        Arc::new(FixtureAdapter),
        config.clone(),
        plugin_config,
    )
    .await?;

    // 挂载 10 个插件（共 29 条指令触发器 + 9 个生命周期监听器），模拟常规多插件部署。
    let mut plugins: Vec<LoadedPlugin> = (0..9)
        .map(|idx| LoadedPlugin::new(BackgroundPlugin { idx }))
        .collect();
    plugins.push(LoadedPlugin::new(BenchPlugin));
    manager.plugin_host.init_with_plugins(plugins).await?;

    // 放宽基准插件触发限流，避免基准 A2 / C 受默认群突发限流干扰。
    let mut policy = manager.plugin_host.plugin_trigger_policy("bench-dispatch");
    policy.user_cooldown_ms = 0;
    policy.max_in_flight_per_user = 0;
    policy.group_requests_per_minute = 60_000;
    policy.group_burst = 1_000;
    manager
        .plugin_host
        .set_plugin_trigger_policy("bench-dispatch", policy)
        .await?;

    let bot_id = 10001_i64;
    let (sink_tx, mut sink_rx) = mpsc::channel::<TransportFrame>(4096);
    let drain_task = tokio::spawn(async move { while sink_rx.recv().await.is_some() {} });

    // 预热：填充连接池、群与过滤等现有缓存，使基线聚焦稳态热路径开销。
    for idx in 0..50_i64 {
        let (raw, event) = build_group_message(
            bot_id,
            20000 + (idx % 10),
            30000 + (idx % 20),
            100 + idx,
            "今天天气不错，随便聊聊日常话题",
        );
        let _ = manager
            .event_kernel
            .process_runtime_post_event_with_route(bot_id, &raw, event, sink_tx.clone(), None)
            .await?;
    }
    wait_activity_messages(&db, 50).await?;

    // =========================================================================
    // 基准 A1：1000 条常规群消息完整 EventKernel 热路径
    // =========================================================================
    let mut latencies_us = Vec::with_capacity(1000);
    reset_sql_count();
    let bench_a1_start = Instant::now();
    for idx in 0..1000_i64 {
        let (raw, event) = build_group_message(
            bot_id,
            20000 + (idx % 10),
            30000 + (idx % 20),
            1000 + idx,
            "普通群聊消息内容不命中插件指令用于测量常规流量热路径",
        );
        let t0 = Instant::now();
        let _ = manager
            .event_kernel
            .process_runtime_post_event_with_route(bot_id, &raw, event, sink_tx.clone(), None)
            .await?;
        latencies_us.push(t0.elapsed().as_micros() as u64);
    }
    let bench_a1_elapsed = bench_a1_start.elapsed();
    let bench_a1_sql_before_flush = sql_count();

    let flush_start = Instant::now();
    wait_activity_messages(&db, 1050).await?;
    let bench_d_flush_elapsed = flush_start.elapsed();
    let bench_a1_sql_after_flush = sql_count();
    let activity_flush_sql = bench_a1_sql_after_flush.saturating_sub(bench_a1_sql_before_flush);

    latencies_us.sort_unstable();
    let a1_tps = 1000.0 / bench_a1_elapsed.as_secs_f64();
    println!(
        "[基准 A1] 1000条常规群消息 | 总耗时={:>7.2} ms | 吞吐={:>7.1} msg/s | P50={:>4} us | P95={:>4} us | P99={:>5} us | 同步阶段SQL={} ({:.2}/msg)",
        bench_a1_elapsed.as_secs_f64() * 1000.0,
        a1_tps,
        percentile_us(&latencies_us, 0.50),
        percentile_us(&latencies_us, 0.95),
        percentile_us(&latencies_us, 0.99),
        bench_a1_sql_before_flush,
        bench_a1_sql_before_flush as f64 / 1000.0
    );
    println!(
        "[基准 D ] 1000条活动统计落盘 | 追平耗时={:>7.2} ms | 追平期间SQL={} (含report查询)",
        bench_d_flush_elapsed.as_secs_f64() * 1000.0,
        activity_flush_sql
    );

    // =========================================================================
    // 基准 A2：200 条命中插件指令的群消息端到端热路径
    // =========================================================================
    let mut cmd_latencies_us = Vec::with_capacity(200);
    reset_sql_count();
    let bench_a2_start = Instant::now();
    for idx in 0..200_i64 {
        let (raw, event) = build_group_message(
            bot_id,
            20000 + (idx % 10),
            30000 + (idx % 20),
            3000 + idx,
            "bfast",
        );
        let t0 = Instant::now();
        let _ = manager
            .event_kernel
            .process_runtime_post_event_with_route(bot_id, &raw, event, sink_tx.clone(), None)
            .await?;
        cmd_latencies_us.push(t0.elapsed().as_micros() as u64);
    }
    let bench_a2_elapsed = bench_a2_start.elapsed();
    let bench_a2_sql = sql_count();
    cmd_latencies_us.sort_unstable();
    println!(
        "[基准 A2]  200条命中插件指令 | 总耗时={:>7.2} ms | 吞吐={:>7.1} msg/s | P50={:>4} us | P95={:>4} us | P99={:>5} us | 同步阶段SQL={} ({:.2}/msg)",
        bench_a2_elapsed.as_secs_f64() * 1000.0,
        200.0 / bench_a2_elapsed.as_secs_f64(),
        percentile_us(&cmd_latencies_us, 0.50),
        percentile_us(&cmd_latencies_us, 0.95),
        percentile_us(&cmd_latencies_us, 0.99),
        bench_a2_sql,
        bench_a2_sql as f64 / 200.0
    );

    // 等待 A2 活动记录落盘，避免干扰后续微基准 SQL 计数。
    wait_activity_messages(&db, 1250).await?;

    // =========================================================================
    // 基准 B：1000 次 PermissionManager::evaluate + 1000 次 LocaleService::resolve
    // =========================================================================
    let (_, sample_event) = build_group_message(bot_id, 20001, 30001, 9001, "hello");
    let mut perm_us = Vec::with_capacity(1000);
    reset_sql_count();
    let perm_start = Instant::now();
    for _ in 0..1000 {
        let t0 = Instant::now();
        let _ = manager.permission_manager.evaluate(&sample_event).await;
        perm_us.push(t0.elapsed().as_micros() as u64);
    }
    let perm_elapsed = perm_start.elapsed();
    let perm_sql = sql_count();
    perm_us.sort_unstable();
    println!(
        "[基准 B1] 1000次权限评估     | 总耗时={:>7.2} ms | 均值={:>6.2} us | P50={:>4} us | P99={:>4} us | SQL={} ({:.2}/op)",
        perm_elapsed.as_secs_f64() * 1000.0,
        perm_elapsed.as_micros() as f64 / 1000.0,
        percentile_us(&perm_us, 0.50),
        percentile_us(&perm_us, 0.99),
        perm_sql,
        perm_sql as f64 / 1000.0
    );

    let locales: LocaleService = nuono_runtime::localization::service(db.clone(), config.clone());
    let bot_identity = BotIdentity::new(
        bot_id.to_string(),
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::Bot,
            IdentityScheme::Native,
            bot_id.to_string(),
            None::<String>,
        )?,
        None,
    )?;
    let user_scope = LocaleScope::user(
        bot_identity.clone(),
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Native,
            "30001",
            None::<String>,
        )?,
    )?;
    let conv_scope = LocaleScope::conversation(
        bot_identity,
        ConversationRef::group(IdentityRef::new(
            Platform::OneBot,
            IdentityKind::Group,
            IdentityScheme::Native,
            "20001",
            None::<String>,
        )?)?,
    )?;

    let mut locale_us = Vec::with_capacity(1000);
    reset_sql_count();
    let locale_start = Instant::now();
    for _ in 0..1000 {
        let t0 = Instant::now();
        let _ = locales
            .resolve(None, Some(&user_scope), Some(&conv_scope))
            .await?;
        locale_us.push(t0.elapsed().as_micros() as u64);
    }
    let locale_elapsed = locale_start.elapsed();
    let locale_sql = sql_count();
    locale_us.sort_unstable();
    println!(
        "[基准 B2] 1000次语言偏好解析 | 总耗时={:>7.2} ms | 均值={:>6.2} us | P50={:>4} us | P99={:>4} us | SQL={} ({:.2}/op)",
        locale_elapsed.as_secs_f64() * 1000.0,
        locale_elapsed.as_micros() as f64 / 1000.0,
        percentile_us(&locale_us, 0.50),
        percentile_us(&locale_us, 0.99),
        locale_sql,
        locale_sql as f64 / 1000.0
    );

    // =========================================================================
    // 基准 C：OneBot 单连接多群并发延迟（1 慢群 150ms + 8 快群 + 1 同群顺位校验）
    // =========================================================================
    let (ws_in_tx, ws_in_rx) = mpsc::unbounded_channel::<TransportFrame>();
    let (ws_out_tx, mut ws_out_rx) = mpsc::unbounded_channel::<TransportFrame>();
    let socket = InMemorySocket {
        inbound: ws_in_rx,
        outbound: ws_out_tx,
    };
    let ws_task = tokio::spawn(
        manager
            .clone()
            .handle_inbound_ws(socket, "127.0.0.1".into()),
    );

    // 先发送一条生命周期心跳完成 self_id 握手注册。
    let handshake = json!({
        "post_type": "meta_event",
        "meta_event_type": "lifecycle",
        "sub_type": "connect",
        "time": 1_735_500_000_i64,
        "self_id": bot_id
    });
    ws_in_tx.send(TransportFrame::Text(handshake.to_string()))?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 排空连接建立阶段可能发出的探针请求（例如 get_status / get_login_info）。
    while ws_out_rx.try_recv().is_ok() {}

    // 1) 发送慢群（20001）的 150ms 慢指令，等待 15ms 确保已进入执行态。
    let (slow_raw, _) = build_group_message(bot_id, 20001, 30001, 50001, "bslow");
    ws_in_tx.send(TransportFrame::Text(slow_raw))?;
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 2) 立即发出 8 个其他群的快指令 + 1 条同慢群（20001）的快指令。
    let burst_sent_at = Instant::now();
    for offset in 0..8_i64 {
        let gid = 20002 + offset;
        let (fast_raw, _) =
            build_group_message(bot_id, gid, 30100 + offset, 50100 + offset, "bfast");
        ws_in_tx.send(TransportFrame::Text(fast_raw))?;
    }
    let (same_group_fast_raw, _) = build_group_message(bot_id, 20001, 30002, 50200, "bfast");
    ws_in_tx.send(TransportFrame::Text(same_group_fast_raw))?;

    // 3) 收集 10 条 send_msg / send_group_msg 业务回复帧，区分快群延迟与同群顺序。
    let mut other_group_latencies_ms = Vec::with_capacity(8);
    let mut group_20001_order = Vec::with_capacity(2);
    let mut seen_replies = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while seen_replies < 10 {
        let remain = deadline.saturating_duration_since(Instant::now());
        let Some(frame) = tokio::time::timeout(remain, ws_out_rx.recv()).await? else {
            anyhow::bail!("OneBot 出站通道提前关闭");
        };
        let TransportFrame::Text(text) = frame else {
            continue;
        };
        let Ok(pkt) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let action = pkt.get("action").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(action, "send_msg" | "send_group_msg") {
            continue;
        }
        let msg_text = pkt["params"]["message"]
            .as_str()
            .map(ToOwned::to_owned)
            .or_else(|| {
                pkt["params"]["message"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|seg| seg["data"]["text"].as_str())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default();
        if msg_text == "slow:20001" || msg_text == "fast:20001" {
            group_20001_order.push(msg_text);
            seen_replies += 1;
        } else if msg_text.starts_with("fast:") {
            other_group_latencies_ms.push(burst_sent_at.elapsed().as_secs_f64() * 1000.0);
            seen_replies += 1;
        }
    }
    let bench_c_total_ms = burst_sent_at.elapsed().as_secs_f64() * 1000.0;
    other_group_latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let other_min = other_group_latencies_ms.first().copied().unwrap_or(0.0);
    let other_p50 = other_group_latencies_ms
        .get(other_group_latencies_ms.len() / 2)
        .copied()
        .unwrap_or(0.0);
    let other_max = other_group_latencies_ms.last().copied().unwrap_or(0.0);
    let same_group_ordered = group_20001_order == vec!["slow:20001", "fast:20001"];
    println!(
        "[基准 C ] OneBot多群并发延迟 | 8个快群 min={:>6.2} ms | P50={:>6.2} ms | max={:>6.2} ms | 全量完成={:>6.2} ms | 同群保序={}",
        other_min, other_p50, other_max, bench_c_total_ms, same_group_ordered
    );

    drop(ws_in_tx);
    let _ = tokio::time::timeout(Duration::from_secs(3), ws_task).await;
    drop(sink_tx);
    let _ = drain_task.await;
    let _ = manager.plugin_host.shutdown().await;
    manager.shutdown_background_tasks().await;
    drop(manager);
    db.shutdown().await?;
    Ok(())
}
