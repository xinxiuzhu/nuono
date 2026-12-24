use super::*;
use chrono::{NaiveDate, NaiveDateTime};
use sea_orm::Database;

fn dt(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, m, d)
        .and_then(|date| date.and_hms_opt(h, min, s))
        .unwrap()
}

#[test]
fn parses_backup_filenames() {
    assert_eq!(
        parse_backup_timestamp("nuono_auto_backup_20260812_030000_abc123.dump"),
        Some(dt(2026, 8, 12, 3, 0, 0))
    );
    assert!(parse_backup_timestamp("nuono_backup_20260812_030000_abc123.db").is_none());
    assert!(parse_backup_timestamp("other.dump").is_none());
    assert!(validate_backup_filename(
        "nuono_manual_backup_20260815_120000_abc.dump"
    ));
    assert!(!validate_backup_filename("../nuono.dump"));
    assert!(!validate_backup_filename("a/b.dump"));
    assert!(!validate_backup_filename("nuono_backup_1.db"));
}

#[test]
fn due_check_and_pruning_respect_schedule_interval_and_min_keep() {
    // 首次启动于 03:40，预定 03:00：当天窗口已过，首次排到次日 03:00，不立即触发。
    let anchor = dt(2026, 8, 13, 3, 40, 0);
    assert_eq!(
        next_scheduled_backup(None, anchor, 1, "03:00"),
        dt(2026, 8, 14, 3, 0, 0)
    );
    assert!(!is_scheduled_backup_due(
        None,
        anchor,
        dt(2026, 8, 13, 23, 59, 0),
        1,
        "03:00"
    ));
    assert!(is_scheduled_backup_due(
        None,
        anchor,
        dt(2026, 8, 14, 3, 0, 0),
        1,
        "03:00"
    ));

    // 首次启动于 01:00，预定 03:00：当天 03:00 即触发。
    let early_anchor = dt(2026, 8, 13, 1, 0, 0);
    assert_eq!(
        next_scheduled_backup(None, early_anchor, 1, "03:00"),
        dt(2026, 8, 13, 3, 0, 0)
    );

    // 自定义每 7 天（每周）04:30 备份一次。
    let last_auto = dt(2026, 8, 13, 4, 30, 12);
    assert_eq!(
        next_scheduled_backup(Some(last_auto), anchor, 7, "04:30"),
        dt(2026, 8, 20, 4, 30, 0)
    );
    assert!(!is_scheduled_backup_due(
        Some(last_auto),
        anchor,
        dt(2026, 8, 19, 23, 59, 0),
        7,
        "04:30"
    ));
    assert!(is_scheduled_backup_due(
        Some(last_auto),
        anchor,
        dt(2026, 8, 20, 4, 30, 0),
        7,
        "04:30"
    ));

    // 按最新时间保留 keep_count 份，超出份数的旧自动备份进入待清理列表。
    let names = vec![
        "nuono_auto_backup_20260801_030000_aaa.dump".to_string(),
        "nuono_auto_backup_20260803_030000_bbb.dump".to_string(),
        "nuono_auto_backup_20260805_030000_ccc.dump".to_string(),
        "nuono_auto_backup_20260811_030000_ddd.dump".to_string(),
    ];
    assert_eq!(prune_candidates(&names, 3), vec![names[0].clone()]);
    assert!(prune_candidates(&names[..2], 3).is_empty());
}

#[tokio::test]
async fn automatic_pruning_preserves_pending_restore_source() {
    let root = std::env::temp_dir().join(format!("nuono-backup-prune-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let now = chrono::Local::now().naive_local();
    let policy = nuono_runtime::config::BackupConfig {
        enabled: true,
        interval_days: 1,
        schedule_time: "03:00".into(),
        keep_count: 1,
    };
    // 写入一份新鲜的备份文件，使调度判定尚未到期，从而在不连真实数据库的情况下测试过期清理逻辑。
    let recent = root.join(BACKUP_DIR).join(format!(
        "{AUTO_BACKUP_PREFIX}{}_recent.dump",
        now.format(TIMESTAMP_FORMAT)
    ));
    let stale = root.join(BACKUP_DIR).join(format!(
        "{AUTO_BACKUP_PREFIX}{}_stale.dump",
        (now - chrono::Duration::days(30)).format(TIMESTAMP_FORMAT)
    ));
    std::fs::write(&recent, PG_DUMP_MAGIC).unwrap();
    std::fs::write(&stale, PG_DUMP_MAGIC).unwrap();
    write_marker(&root, &stale);
    assert_eq!(
        run_backup_cycle("postgres://unused", &root, &policy, now)
            .await
            .unwrap(),
        BackupOutcome::NotDue
    );
    assert!(stale.is_file());
    std::fs::write(root.join(RESTORE_MARKER), "broken marker").unwrap();
    assert_eq!(
        run_backup_cycle("postgres://unused", &root, &policy, now)
            .await
            .unwrap(),
        BackupOutcome::NotDue
    );
    assert!(stale.is_file());
    std::fs::remove_file(root.join(RESTORE_MARKER)).unwrap();
    assert_eq!(
        run_backup_cycle("postgres://unused", &root, &policy, now)
            .await
            .unwrap(),
        BackupOutcome::Pruned(1)
    );
    assert!(!stale.exists());
    assert!(recent.is_file());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn classify_matches_core_path_helper() {
    assert!(matches!(
        classify("sqlite::memory:"),
        DatabaseKind::SqliteMemory
    ));
    assert!(matches!(
        classify("sqlite://data/nuono.db?mode=rwc"),
        DatabaseKind::SqliteFile(_)
    ));
    assert!(matches!(
        classify("sqlite:///tmp/nuono.db?mode=rwc"),
        DatabaseKind::SqliteFile(_)
    ));
    assert!(matches!(
        classify("postgres://nuono:nuono@127.0.0.1/nuono"),
        DatabaseKind::Postgres
    ));
}

#[test]
fn detects_backup_magic() {
    let root = std::env::temp_dir().join(format!("nuono-magic-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let pg = root.join("pg.dump");
    std::fs::write(&pg, b"PGDMP\x01\x02rest-of-archive").unwrap();
    assert_eq!(
        detect_backup_format(&pg).unwrap(),
        BackupFormat::PostgresCustom
    );
    let sqlite = root.join("s.dump");
    std::fs::write(&sqlite, SQLITE_MAGIC).unwrap();
    assert_eq!(detect_backup_format(&sqlite).unwrap(), BackupFormat::Sqlite);
    let junk = root.join("junk.dump");
    std::fs::write(&junk, b"not-a-database-at-all").unwrap();
    assert!(detect_backup_format(&junk).is_err());
    let _ = std::fs::remove_dir_all(root);
}

/// 建一个带一张表一行数据的临时 SQLite 库，返回其 `sqlite://` URL。
async fn seeded_sqlite_db(dir: &Path, name: &str) -> String {
    let url = format!("sqlite://{}?mode=rwc", dir.join(name).to_string_lossy());
    let framework =
        nuono_runtime::db::Database::from_config(&nuono_runtime::config::DatabaseConfig {
            url: url.clone(),
            max_connections: 1,
        })
        .await
        .unwrap();
    framework.shutdown().await.unwrap();
    let pool = Database::connect(&url).await.unwrap();
    pool.execute_unprepared("CREATE TABLE IF NOT EXISTS probe (id INTEGER PRIMARY KEY, note TEXT)")
        .await
        .unwrap();
    pool.execute_unprepared("INSERT INTO probe (note) VALUES ('before-backup')")
        .await
        .unwrap();
    pool.close().await.unwrap();
    url
}

async fn count_probe(url: &str, note: &str) -> i64 {
    let pool = Database::connect(url).await.unwrap();
    let n: i64 = query_scalar(
        &pool,
        Statement::from_sql_and_values(
            pool.get_database_backend(),
            "SELECT COUNT(*) FROM probe WHERE note = ?1",
            [note.into()],
        ),
    )
    .await
    .unwrap();
    pool.close().await.unwrap();
    n
}

#[tokio::test]
async fn snapshot_connection_preserves_sqlite_options_and_literal_file_path() {
    let root = tempfile::tempdir().unwrap();
    seeded_sqlite_db(root.path(), "seed.db").await;
    #[cfg(unix)]
    let path = root.path().join("snapshot ?mode=memory#%.db");
    #[cfg(not(unix))]
    let path = root.path().join("snapshot.db");
    std::fs::rename(root.path().join("seed.db"), &path).unwrap();

    let db = open_sqlite_snapshot(
        &path,
        true,
        Duration::from_secs(30),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM probe", 1_i64),
        ("PRAGMA foreign_keys", 0),
        ("PRAGMA busy_timeout", 30_000),
    ] {
        assert_eq!(
            query_scalar::<i64>(&db, Statement::from_string(DbBackend::Sqlite, sql))
                .await
                .unwrap(),
            expected,
        );
    }
    assert!(db.execute_unprepared("DELETE FROM probe").await.is_err());
    db.close().await.unwrap();

    let db = open_sqlite_snapshot(&path, false, Duration::ZERO, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        query_scalar::<i64>(
            &db,
            Statement::from_string(DbBackend::Sqlite, "PRAGMA busy_timeout"),
        )
        .await
        .unwrap(),
        0,
    );
    db.close().await.unwrap();
    assert!(
        open_sqlite_snapshot(
            &root.path().join("missing.db"),
            false,
            Duration::ZERO,
            Duration::from_secs(5),
        )
        .await
        .is_err()
    );
    assert!(!root.path().join("missing.db").exists());
}

fn write_marker(data_dir: &Path, source: &Path) {
    std::fs::write(
        data_dir.join(RESTORE_MARKER),
        serde_json::json!({ "source": source, "actor": "test" }).to_string(),
    )
    .unwrap();
}

fn leftover_swap_files(data_dir: &Path) -> Vec<String> {
    std::fs::read_dir(data_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        // .nuono-lock 是 core 锁 helper 的 sidecar 文件，不属于换库残留。
        .filter(|n| n.starts_with("nuono_restore_") && !n.ends_with(".nuono-lock"))
        .collect()
}

#[tokio::test]
async fn sqlite_dump_creates_consistent_snapshot_and_restore_roundtrips() {
    let root = std::env::temp_dir().join(format!("nuono-sqlite-rt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let url = seeded_sqlite_db(&root, "nuono.db").await;

    let dump = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000000_rt.dump");
    dump_database(&url, &dump).await.unwrap();
    assert_eq!(detect_backup_format(&dump).unwrap(), BackupFormat::Sqlite);
    validate_sqlite_file(&dump).await.unwrap();

    // 快照之后活库继续演进（模拟运行期漂移）。
    let pool = Database::connect(&url).await.unwrap();
    pool.execute_unprepared("INSERT INTO probe (note) VALUES ('after-backup')")
        .await
        .unwrap();
    pool.close().await.unwrap();

    write_marker(&root, &dump);
    let restored = apply_pending_restore(&url, &root).await.unwrap();
    assert_eq!(
        restored.as_deref(),
        Some(dump.file_name().unwrap().to_str().unwrap())
    );
    assert!(!root.join(RESTORE_MARKER).exists());
    assert_eq!(count_probe(&url, "before-backup").await, 1);
    assert_eq!(
        count_probe(&url, "after-backup").await,
        0,
        "恢复后不应残留快照之后的写入"
    );
    assert!(
        leftover_swap_files(&root).is_empty(),
        "不应残留临时/保留文件"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_restore_preserves_symlink_and_replaces_real_target() {
    let root = std::env::temp_dir().join(format!("nuono-sqlite-symlink-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let url = seeded_sqlite_db(&root, "real.db").await;
    let link = root.join("alias.db");
    std::os::unix::fs::symlink(root.join("real.db"), &link).unwrap();
    let alias_url = format!("sqlite://{}?mode=rwc", link.display());
    let dump = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000000_alias.dump");
    dump_database(&alias_url, &dump).await.unwrap();
    let pool = Database::connect(&url).await.unwrap();
    pool.execute_unprepared("INSERT INTO probe (note) VALUES ('after-backup')")
        .await
        .unwrap();
    pool.close().await.unwrap();
    restore_database(&alias_url, &dump).await.unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(count_probe(&url, "before-backup").await, 1);
    assert_eq!(count_probe(&url, "after-backup").await, 0);
    assert_eq!(count_probe(&alias_url, "after-backup").await, 0);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn sqlite_restore_of_corrupt_backup_keeps_target_and_marker() {
    let root = std::env::temp_dir().join(format!("nuono-sqlite-bad-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let url = seeded_sqlite_db(&root, "nuono.db").await;

    // 带合法 SQLite magic 但内容损坏的备份。
    let bad = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000000_bad.dump");
    let mut bytes = SQLITE_MAGIC.to_vec();
    bytes.extend_from_slice(b"garbage-not-a-real-database");
    std::fs::write(&bad, &bytes).unwrap();

    write_marker(&root, &bad);
    assert!(apply_pending_restore(&url, &root).await.is_err());
    assert!(
        root.join(RESTORE_MARKER).exists(),
        "失败时标记保留，下次启动重试"
    );
    assert_eq!(
        count_probe(&url, "before-backup").await,
        1,
        "目标数据库未受影响"
    );
    assert!(leftover_swap_files(&root).is_empty(), "不应残留临时副本");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn restore_is_blocked_while_nuono_instance_holds_shared_lock() {
    let root = std::env::temp_dir().join(format!("nuono-sqlite-lock-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let url = seeded_sqlite_db(&root, "nuono.db").await;
    let target_path = nuono_runtime::db::sqlite_database_path(&url)
        .unwrap()
        .unwrap();

    let dump = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000000_lock.dump");
    dump_database(&url, &dump).await.unwrap();

    // 模拟另一个 Nuono 实例打开库（共享 sidecar 锁在持有中）。
    let live = nuono_runtime::db::SqliteDatabaseLock::acquire_shared(&target_path).unwrap();
    write_marker(&root, &dump);
    let err = apply_pending_restore(&url, &root).await.unwrap_err();
    assert!(err.contains("仍被 Nuono 实例使用"), "拒绝信息: {err}");
    assert!(root.join(RESTORE_MARKER).exists(), "失败时标记保留");
    assert_eq!(
        count_probe(&url, "before-backup").await,
        1,
        "目标数据库未受影响"
    );

    drop(live);
    // 锁释放后同一标记可以完成恢复。
    apply_pending_restore(&url, &root).await.unwrap();
    assert_eq!(count_probe(&url, "before-backup").await, 1);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cross_backend_restore_is_rejected() {
    let root = std::env::temp_dir().join(format!("nuono-cross-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
    let url = seeded_sqlite_db(&root, "nuono.db").await;
    let sqlite_dump = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000000_sqlite.dump");
    dump_database(&url, &sqlite_dump).await.unwrap();

    let err = restore_database("postgres://nuono:nuono@127.0.0.1:5432/nuono", &sqlite_dump)
        .await
        .unwrap_err();
    assert!(err.contains("不匹配"), "跨后端拒绝信息: {err}");

    let pg_dump = root
        .join(BACKUP_DIR)
        .join("nuono_manual_backup_20260930_000001_pg.dump");
    std::fs::write(&pg_dump, b"PGDMPfake-archive").unwrap();
    let err = restore_database(&url, &pg_dump).await.unwrap_err();
    assert!(err.contains("不匹配"), "跨后端拒绝信息: {err}");
    let _ = std::fs::remove_dir_all(root);
}

/// 真实 pg_dump / pg_restore 回路（隔离库）。需要可连接的 PostgreSQL
/// （`NUONO_TEST_DATABASE_URL` 或默认本地）与 pg 工具。仅在显式选择 SQLite
/// 后端（`NUONO_TEST_DATABASE_BACKEND=sqlite`）时跳过；PG 后端下工具或连接
/// 缺失一律断言失败，不允许静默假绿。
#[tokio::test]
async fn pg_dump_and_restore_roundtrip_on_isolated_database() {
    if std::env::var("NUONO_TEST_DATABASE_BACKEND")
        .map(|v| v.eq_ignore_ascii_case("sqlite"))
        .unwrap_or(false)
    {
        eprintln!("SQLite 后端选定，跳过 PG 专属备份回路");
        return;
    }
    let admin_url = std::env::var("NUONO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://nuono:nuono@127.0.0.1:5432/postgres".to_string());
    assert!(
        resolve_pg_tool("pg_dump").is_some() && resolve_pg_tool("pg_restore").is_some(),
        "PG 后端测试要求 pg_dump / pg_restore 可用（PATH 或常见安装位置）"
    );
    let admin = Database::connect(&admin_url)
        .await
        .unwrap_or_else(|e| panic!("PG 后端测试要求可连接的测试 PostgreSQL ({admin_url}): {e}"));
    let name = format!("nuono_pg_backup_test_{}", uuid::Uuid::new_v4().simple());
    // 库名由固定前缀和 UUID 十六进制组成，不含用户输入；建库不放入事务。
    admin
        .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
        .await
        .unwrap();
    admin.close().await.unwrap();

    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(&format!("/{name}"));
    let url = url.to_string();

    async move {
        let pool = Database::connect(&url).await.unwrap();
        pool.execute_unprepared("CREATE TABLE probe (id int PRIMARY KEY, note text)")
            .await
            .unwrap();
        pool.execute_unprepared("INSERT INTO probe VALUES (1, 'before-backup')")
            .await
            .unwrap();
        pool.close().await.unwrap();

        let root = std::env::temp_dir().join(format!("nuono-pg-rt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
        let dump = root
            .join(BACKUP_DIR)
            .join("nuono_manual_backup_20260930_000000_pg.dump");
        dump_database(&url, &dump).await.unwrap();
        assert_eq!(
            detect_backup_format(&dump).unwrap(),
            BackupFormat::PostgresCustom
        );

        // 漂移：清空表。
        let pool = Database::connect(&url).await.unwrap();
        pool.execute_unprepared("TRUNCATE probe").await.unwrap();
        pool.close().await.unwrap();

        restore_database(&url, &dump).await.unwrap();
        let pool = Database::connect(&url).await.unwrap();
        let n: i64 = query_scalar(
            &pool,
            Statement::from_string(
                pool.get_database_backend(),
                "SELECT COUNT(*) FROM probe WHERE note = 'before-backup'",
            ),
        )
        .await
        .unwrap();
        pool.close().await.unwrap();
        assert_eq!(n, 1, "pg_restore 后数据应回到备份时点");

        // PGDMP 归档在 SQLite 后端被拒（跨后端）。
        let sqlite_root = std::env::temp_dir().join(format!("nuono-pg-x-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sqlite_root).unwrap();
        let sqlite_url = seeded_sqlite_db(&sqlite_root, "s.db").await;
        assert!(
            restore_database(&sqlite_url, &dump)
                .await
                .unwrap_err()
                .contains("不匹配")
        );
        let _ = std::fs::remove_dir_all(&sqlite_root);
        let _ = std::fs::remove_dir_all(&root);
    }
    .await;

    // 清理隔离库（断言失败 panic 时只能容忍泄漏，容器环境一次性）。
    if let Ok(admin) = Database::connect(&admin_url).await {
        let _ = admin
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = $1 AND pid <> pg_backend_pid()",
                [name.clone().into()],
            ))
            .await;
        let _ = admin
            .execute_unprepared(&format!("DROP DATABASE IF EXISTS \"{name}\""))
            .await;
        admin.close().await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_backup_waiter_keeps_partial_file_private_and_lock_owned() {
    let root = tempfile::tempdir().unwrap();
    let destination = root
        .path()
        .join("nuono_manual_backup_20261015_000000_cancel.dump");
    let final_path = destination.clone();
    let operations = crate::database_operations::DatabaseOperations::new();
    let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    let task_lock = lock.clone();
    let task_operations = operations.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let request = tokio::spawn(async move {
        task_operations
            .run(task_lock, async move {
                publish_dump(&final_path, |stage| async move {
                    tokio::task::spawn_blocking(move || {
                        std::fs::write(&stage, b"PGDMPpartial").unwrap();
                        started.send(()).unwrap();
                        blocked.recv().unwrap();
                        std::fs::write(stage, b"PGDMPcomplete").unwrap();
                        Ok(())
                    })
                    .await
                    .unwrap()
                })
                .await
            })
            .await
    });
    ready.await.unwrap();
    assert!(
        !destination.exists(),
        "partial files must not use the published name"
    );
    assert!(list_auto_backups(root.path()).is_empty());
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert!(lock.try_lock().is_err());
    operations.close();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), operations.wait())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    operations.wait().await;
    assert_eq!(std::fs::read(&destination).unwrap(), b"PGDMPcomplete");
    assert!(lock.try_lock().is_ok());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn failed_backup_does_not_publish_and_cleans_partial_files() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("failed.dump");
    let result = publish_dump(&destination, |stage| async move {
        std::fs::write(stage, b"PGDMPpartial").unwrap();
        Err("injected disk failure".into())
    })
    .await;
    assert!(result.unwrap_err().contains("injected disk failure"));
    assert!(!destination.exists());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn backup_publication_preserves_an_existing_destination() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("existing.dump");
    std::fs::write(&destination, b"original backup").unwrap();
    assert!(
        publish_dump(&destination, |stage| async move {
            std::fs::write(stage, b"new backup").map_err(|error| error.to_string())
        })
        .await
        .is_err()
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"original backup");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn pending_restore_keeps_marker_when_source_missing() {
    let root = std::env::temp_dir().join(format!("nuono-restore-miss-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    write_marker(&root, &root.join("missing.dump"));
    assert!(
        apply_pending_restore("postgres://invalid", &root)
            .await
            .is_err()
    );
    assert!(root.join(RESTORE_MARKER).exists());
    let _ = std::fs::remove_dir_all(root);
}
