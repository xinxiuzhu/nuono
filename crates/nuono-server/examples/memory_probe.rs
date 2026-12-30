//! 进程级物理内存基线探针（复用生产级 `MiMalloc` 分配器）。
//!
//! 用于在各内存优化前后，以同一组真实工作负载复测各阶段的物理内存（macOS `phys_footprint`）与 RSS。

use std::collections::BTreeMap;
use std::sync::Arc;

use nuono_adapter::{NuonoError, Result};
use nuono_app::platform::*;
use nuono_plugin::assets::PluginAssets;
use nuono_plugin::help::{
    HelpAppearance, HelpCard, HelpItem, HelpSection, HelpTheme, encode_help_card_cached,
};
use nuono_plugin::image_output::ImageOutputSettings;
use nuono_runtime::config::{ConfigManager, DatabaseConfig, PluginConfigManager};
use nuono_runtime::core::system_monitor::process_memory_bytes;
use nuono_runtime::core::{ConnectionManager, Paths};
use nuono_runtime::db::Database;
use nuono_telemetry::{LogCache, RuntimeLogEvent};
use sea_orm::{ConnectionTrait, Statement, TransactionTrait};

#[global_allocator]
static GLOBAL_ALLOCATOR: nuono_server::MiMalloc = nuono_server::MiMalloc;

#[derive(Debug)]
struct ProbeAdapter;

#[async_trait::async_trait]
impl PlatformAdapter for ProbeAdapter {
    fn platform_name(&self) -> &str {
        "probe"
    }
    fn platform_version(&self) -> &str {
        "1"
    }
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities::default()
    }
    fn extract_self_id(&self, _: &str) -> Option<i64> {
        None
    }
    fn parse_incoming(&self, _: &str) -> Result<UnifiedEvent> {
        Err(NuonoError::Platform("探针占位适配器".into()))
    }
    fn build_action(&self, _: &Action) -> serde_json::Value {
        serde_json::Value::Null
    }
    fn build_send_message(&self, _: &MessageType, _: i64, _: &str) -> serde_json::Value {
        serde_json::Value::Null
    }
    fn segments_to_protocol(&self, _: &[UnifiedSegment]) -> serde_json::Value {
        serde_json::Value::Null
    }
}

fn mib(bytes: Option<u64>) -> String {
    match bytes {
        Some(value) => format!("{:.2} MiB", value as f64 / (1024.0 * 1024.0)),
        None => "N/A".into(),
    }
}

fn report(stage: &str, prev_phys: &mut Option<u64>) {
    let (rss, phys) = process_memory_bytes();
    let delta = match (phys, *prev_phys) {
        (Some(now), Some(before)) => {
            let diff = now as f64 - before as f64;
            format!("{:+.2} MiB", diff / (1024.0 * 1024.0))
        }
        _ => "-".into(),
    };
    println!(
        "{stage:<36} | phys={:<11} (delta {:>10}) | rss={}",
        mib(phys),
        delta,
        mib(rss)
    );
    *prev_phys = phys;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut prev = None;
    println!("=== Nuono 内存基线探针（MiMalloc）===");
    report("0. 进程与 Tokio 运行时启动", &mut prev);

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let paths = Paths::with_root(root);
    paths.ensure_private_dirs();

    // 1. 建一个真实 SQLite 文件库并预热全部 5 条连接的页缓存（贴近运行一段时间后的真实水位）。
    let db_path = paths.db_dir().join("probe.db");
    std::fs::create_dir_all(paths.db_dir())?;
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let db_cfg = DatabaseConfig {
        url: db_url.clone(),
        max_connections: 5,
    };
    let db = Database::from_config(&db_cfg).await?;
    report("1a. SQLite 建池(max=5)与迁移完成", &mut prev);

    // 灌入约 16 MiB 业务数据并用 5 并发任务同时扫表，让连接池中每条连接都真实填充各自页缓存。
    db.orm()
        .execute_unprepared("CREATE TABLE IF NOT EXISTS _probe_blob (id INTEGER PRIMARY KEY, payload BLOB NOT NULL)")
        .await?;
    let chunk = vec![0x5Au8; 4096];
    let backend = db.backend();
    let tx = db.begin_write().await?;
    for id in 1..=4096_i64 {
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO _probe_blob (id, payload) VALUES (?1, ?2)",
            [id.into(), chunk.clone().into()],
        ))
        .await?;
    }
    tx.commit().await?;

    // 用屏障保证 5 条连接同时持事务并扫描整张 16 MiB 表，真实暴露每条连接独立的 SQLite 页缓存开销。
    let barrier = Arc::new(tokio::sync::Barrier::new(5));
    let mut handles = Vec::new();
    for _ in 0..5 {
        let orm = db.orm().clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            let tx = orm.begin().await?;
            let _ = tx
                .query_all_raw(Statement::from_string(
                    backend,
                    "SELECT COUNT(*), SUM(LENGTH(payload)) FROM _probe_blob",
                ))
                .await?;
            barrier.wait().await;
            tx.commit().await?;
            anyhow::Ok(())
        }));
    }
    for handle in handles {
        handle.await??;
    }
    report("1b. SQLite 5连接并发扫16MiB表后", &mut prev);

    // 2. 装配完整宿主 ConnectionManager（含 PluginHost、AgentRuntime、6 个 AI HTTP 客户端、SystemMonitor）。
    let cfg_path = root.join("nuono.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "host = \"127.0.0.1\"\nport = 9923\n\n[database]\nurl = \"{}\"\nmax_connections = 5\n",
            db_url
        ),
    )?;
    let config = Arc::new(ConfigManager::load(Some(cfg_path)).await?);
    config.attach_database(db.clone()).await?;
    let plugin_config = Arc::new(PluginConfigManager::with_legacy_database(
        paths.data.clone(),
        db.clone(),
    ));
    let manager = ConnectionManager::new_prepared(
        db.clone(),
        paths.clone(),
        Arc::new(ProbeAdapter),
        config.clone(),
        plugin_config,
    )
    .await?;
    report("2. ConnectionManager 全量装配完成", &mut prev);

    // 3. 灌满 LogCache（500 条每条 ~16 KiB 结构化日志）。
    let log_cache = LogCache::new(500);
    let large_payload = "x".repeat(12 * 1024);
    for id in 1..=500_u64 {
        let mut fields = BTreeMap::new();
        fields.insert("detail".into(), serde_json::json!(large_payload));
        fields.insert("step".into(), serde_json::json!(id));
        log_cache.push(RuntimeLogEvent {
            id,
            level: "INFO".into(),
            bot_id: "10001".into(),
            target: "nuono_runtime::probe".into(),
            source: "核心/压测".into(),
            message: format!("探测日志消息 #{id} {}", "a".repeat(2048)),
            summary: format!("探测日志摘要 #{id} {}", "b".repeat(1024)),
            fields,
            timestamp: chrono::Utc::now(),
            truncated: false,
        });
    }
    report("3. LogCache 灌满500条大日志后", &mut prev);

    // 4. 渲染 16 张不同内容的帮助卡片，触发字体排版上下文 + HELP_CARD_CACHE。
    let img_settings = ImageOutputSettings::default();
    for i in 0..16 {
        let card = HelpCard::new(format!("内存基线测试插件 #{i}"))
            .subtitle("验证字体表解析、字形光栅缓存与帮助卡片成品缓存的常驻物理内存")
            .badge(format!("前缀 p{i}"))
            .theme(HelpTheme::teal())
            .appearance(if i % 2 == 0 {
                HelpAppearance::Dark
            } else {
                HelpAppearance::Light
            })
            .section(
                HelpSection::new("核心指令分组")
                    .item(
                        HelpItem::new(format!("p{i}状态"), "查看系统状态")
                            .description("输出当前机器人在线状态、群组数量与内存占用情况")
                            .tag("常用"),
                    )
                    .item(
                        HelpItem::new(format!("p{i}面板 <角色>"), "角色属性面板")
                            .description("渲染高清多栏角色数据面板并缓存成品字节流")
                            .tag("图片"),
                    )
                    .item(
                        HelpItem::new(format!("p{i}排行"), "活跃度排行榜")
                            .description("按群聊统计近期互动频率与常用指令排行"),
                    ),
            )
            .footer("Nuono 内存基线探针");
        let bytes = encode_help_card_cached(&card, &img_settings)?;
        assert!(!bytes.is_empty());
    }
    report("4. 渲染并缓存16张帮助卡片后", &mut prev);

    // 5. 插件素材缓存读入 12 MiB（8 个 1.5 MiB 文件）。
    let assets_dir = root.join("assets_probe");
    std::fs::create_dir_all(&assets_dir)?;
    let assets = PluginAssets::new(&assets_dir, nuono_plugin::PluginHttpClient::new());
    let file_data = vec![0xA5u8; 1536 * 1024];
    for idx in 0..8 {
        let name = format!("asset_{idx}.bin");
        std::fs::write(assets_dir.join(&name), &file_data)?;
        let loaded = assets.read(&name).await?;
        assert_eq!(loaded.len(), file_data.len());
    }
    report("5. PluginAssets 读入12MiB素材后", &mut prev);

    // 5b. 模拟空闲 5 分钟后后台维护任务触发空闲缓存回收与分配器空闲页归还（进程仍在线运行，DB 与连接管理器未关闭）。
    drop(file_data);
    let reclaimed_render = nuono_plugin::help::prune_idle_render_caches(std::time::Duration::ZERO);
    let reclaimed_assets = nuono_plugin::assets::prune_idle_asset_cache(std::time::Duration::ZERO);
    if reclaimed_render || reclaimed_assets {
        nuono_server::reclaim_idle_memory();
    }
    report("5b. 触发空闲缓存回收后（在线稳态）", &mut prev);

    // 保持对象存活至最终观测点，避免编译器提前释放。
    let retained_logs = log_cache.get_recent(1).len();
    assert_eq!(retained_logs, 1);
    drop(log_cache);
    drop(assets);
    let _ = manager.plugin_host.shutdown().await;
    manager.shutdown_background_tasks().await;
    drop(manager);
    db.shutdown().await?;
    nuono_server::reclaim_idle_memory();
    report("6. 优雅停机释放连接与管理器后", &mut prev);
    Ok(())
}
