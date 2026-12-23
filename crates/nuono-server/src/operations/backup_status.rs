//! 备份健康度评估：按自动备份策略与磁盘上实际落盘的有效备份文件判定状态。
//!
//! 刚部署尚未到达首个预定时间窗口或主动关闭自动备份时，不视作系统故障；
//! 仅在错过预定窗口超过宽限期或读取备份目录异常时发出告警。
use crate::backup::{self, BackupFormat};
use chrono::{DateTime, Local, Utc};
use nuono_runtime::config::BackupConfig;
use serde::Serialize;
use std::{io, path::Path};

/// 超过预定执行时间 2 小时仍未产出新自动备份，才判定为超期。
const OVERDUE_GRACE_HOURS: i64 = 2;

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct BackupHealth {
    pub auto_enabled: Option<bool>,
    pub last_success_at: Option<String>,
    pub next_due_at: Option<String>,
    /// 备份健康状态：`unknown`、`disabled`、`scheduled`、`overdue` 或 `ready`。
    pub status: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BackupInventorySummary {
    pub health: BackupHealth,
    pub last_auto_at: Option<String>,
    pub total_bytes: u64,
    pub backup_count: usize,
}

pub(crate) fn inspect_summary(
    data: &Path,
    policy: &BackupConfig,
    sqlite: bool,
    now_utc: DateTime<Utc>,
    anchor_local: DateTime<Local>,
) -> io::Result<BackupInventorySummary> {
    let directory = data.join(backup::BACKUP_DIR);
    let mut latest = None::<DateTime<Utc>>;
    let mut latest_auto = None::<DateTime<Utc>>;
    let mut total_bytes = 0u64;
    let mut backup_count = 0usize;
    match std::fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(io::Error::other("备份目录不是普通目录"));
            }
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                if !backup::validate_backup_filename(&entry.file_name().to_string_lossy())
                    || !entry.file_type()?.is_file()
                {
                    continue;
                }
                let file_meta = entry.metadata()?;
                total_bytes = total_bytes.saturating_add(file_meta.len());
                backup_count += 1;
                let compatible = matches!(
                    (backup::detect_backup_format(&entry.path()), sqlite),
                    (Ok(BackupFormat::Sqlite), true) | (Ok(BackupFormat::PostgresCustom), false)
                );
                if compatible {
                    let modified = DateTime::<Utc>::from(file_meta.modified()?);
                    if modified > now_utc + chrono::Duration::minutes(5) {
                        return Err(io::Error::other("备份文件时间晚于服务器时间"));
                    }
                    latest = Some(latest.map_or(modified, |old| old.max(modified)));
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(backup::AUTO_BACKUP_PREFIX)
                    {
                        latest_auto = Some(latest_auto.map_or(modified, |old| old.max(modified)));
                    }
                }
            }
        }
    }

    if !policy.enabled {
        return Ok(BackupInventorySummary {
            health: BackupHealth {
                auto_enabled: Some(false),
                last_success_at: latest.map(|time| time.to_rfc3339()),
                next_due_at: None,
                status: "disabled".into(),
            },
            last_auto_at: latest_auto.map(|time| time.to_rfc3339()),
            total_bytes,
            backup_count,
        });
    }

    let latest_auto_naive = latest_auto.map(|dt| dt.with_timezone(&Local).naive_local());
    let next_due_naive = backup::next_scheduled_backup(
        latest_auto_naive,
        anchor_local.naive_local(),
        policy.interval_days,
        &policy.schedule_time,
    );
    let next_due_utc = backup::local_naive_to_utc(next_due_naive);
    let overdue = now_utc > next_due_utc + chrono::Duration::hours(OVERDUE_GRACE_HOURS);
    let status = if overdue {
        "overdue"
    } else if latest_auto.is_none() {
        "scheduled"
    } else {
        "ready"
    };

    Ok(BackupInventorySummary {
        health: BackupHealth {
            auto_enabled: Some(true),
            last_success_at: latest.map(|time| time.to_rfc3339()),
            next_due_at: Some(next_due_utc.to_rfc3339()),
            status: status.into(),
        },
        last_auto_at: latest_auto.map(|time| time.to_rfc3339()),
        total_bytes,
        backup_count,
    })
}

pub(super) fn inspect(
    data: &Path,
    policy: &BackupConfig,
    sqlite: bool,
    now_utc: DateTime<Utc>,
    anchor_local: DateTime<Local>,
) -> io::Result<BackupHealth> {
    inspect_summary(data, policy, sqlite, now_utc, anchor_local).map(|summary| summary.health)
}
