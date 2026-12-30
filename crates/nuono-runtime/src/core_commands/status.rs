use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{FixedOffset, Utc};
use nuono_app::media::{ImageResolver, UserAvatarRequest};
use nuono_domain::{IdentityKind, IdentityRef, IdentityScheme, Platform};
use nuono_plugin::help::HelpAppearance;
use nuono_storage::status_stats::{StatusScopeStats, StatusStats, get_status_stats};

use super::CoreCommands;
use crate::core::{
    event_kernel::RuntimeEventContext, plugin_host::PluginHost, system_monitor::SystemStatus,
};

use nuono_status_card::{
    CallbackSummary, CardDay, CardMetric, CardPlugin, InteractionBlock, StatusCard, SystemVitals,
    TodayScope,
};

const BOT_AVATAR_CACHE_MAX_ENTRIES: usize = 32;
const BOT_AVATAR_CACHE_HIT_TTL: Duration = Duration::from_secs(30 * 60);
const BOT_AVATAR_CACHE_MISS_TTL: Duration = Duration::from_secs(2 * 60);
const BOT_AVATAR_FETCH_TIMEOUT: Duration = Duration::from_millis(1500);
const BOT_AVATAR_MAX_BYTES: usize = 512 * 1024;

#[derive(Clone)]
pub(super) struct CachedAvatar {
    fetched_at: Instant,
    bytes: Option<Vec<u8>>,
}

pub(super) struct StatusSource {
    pub db: crate::db::Database,
    pub host: Arc<PluginHost>,
    pub data_dir: PathBuf,
}

pub(super) async fn handle(commands: &CoreCommands, ctx: &RuntimeEventContext) {
    let Ok(_request) = commands.status_requests.clone().try_acquire_owned() else {
        ctx.send_reply_text("状态卡正在生成，请稍后重试。".into(), "CoreCommands")
            .await;
        return;
    };
    let system = commands.system_monitor.get_status();
    let snapshot = commands.config.snapshot().await;
    let card = collect(commands, ctx, &system, &snapshot.core_commands.help_card).await;
    let settings = snapshot.image_output;
    let data_dir = commands
        .status_source
        .as_ref()
        .map(|source| source.data_dir.clone());
    let rendered = tokio::time::timeout(
        Duration::from_secs(15),
        commands.status_render_scope.render("status-card", move || {
            let mut card = card;
            if let Some(disk) = data_dir
                .as_deref()
                .and_then(crate::core::system_monitor::disk_space)
                && disk.total_bytes > 0
            {
                let used = disk.total_bytes.saturating_sub(disk.available_bytes);
                let percent = used as f32 * 100.0 / disk.total_bytes as f32;
                card.vitals.disk_value = format!("{} / {}G", gib(used), gib(disk.total_bytes));
                card.vitals.disk_percent = Some(percent);
            }
            nuono_plugin::image_output::encode(&nuono_status_card::render(&card)?, &settings)
        }),
    )
    .await;
    match rendered {
        Ok(Ok(bytes)) if ctx.send_reply_image(&bytes, "CoreCommands").await => {}
        Ok(Ok(_)) => {
            ctx.send_reply_text(
                format!("{}\n状态图片发送失败，已回退文字。", render(&system)),
                "CoreCommands",
            )
            .await;
        }
        result => {
            tracing::warn!(bot_id = ctx.bot_id, error = ?result, "Nuono 状态卡生成失败");
            ctx.send_reply_text(
                format!("{}\n状态图片暂不可用，已回退文字。", render(&system)),
                "CoreCommands",
            )
            .await;
        }
    }
}

async fn collect(
    commands: &CoreCommands,
    ctx: &RuntimeEventContext,
    system: &SystemStatus,
    help_card_cfg: &crate::config::HelpCardConfig,
) -> StatusCard {
    let now = Utc::now();
    let bot_id = ctx
        .domain_event
        .as_ref()
        .map(|event| event.bot.account_id.value().as_str().to_owned())
        .unwrap_or_else(|| ctx.bot_id.to_string());
    let offset = FixedOffset::east_opt(8 * 3600).expect("valid UTC+08 offset");
    let timestamp_label = now
        .with_timezone(&offset)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    let appearance = match help_card_cfg.effective_appearance() {
        "light" => HelpAppearance::Light,
        _ => HelpAppearance::Dark,
    };

    let background = if let Some(source) = &commands.status_source {
        super::help::load_help_card_asset(
            &source.data_dir,
            help_card_cfg.background_file.as_deref(),
        )
        .await
    } else {
        None
    };

    let mut card = StatusCard {
        appearance,
        background,
        background_blur: help_card_cfg.background_blur,
        bot_avatar: None,
        version: format!("v{}", env!("CARGO_PKG_VERSION")),
        instance_label: format!("实例 {bot_id}"),
        timestamp_label,
        uptime: uptime(commands.status_started.elapsed().as_secs()),
        interaction: None,
        today_current: None,
        today_all: None,
        daily: Vec::new(),
        vitals: build_vitals(system),
        callbacks: None,
        plugins: Vec::new(),
    };

    let Some(source) = &commands.status_source else {
        card.bot_avatar = fetch_bot_avatar(&commands.bot_avatar_cache, ctx, &bot_id).await;
        return card;
    };

    let (statistics, rows, bot_avatar) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(3),
            get_status_stats(&source.db, &bot_id, now)
        ),
        source.host.status_rows_at(now),
        fetch_bot_avatar(&commands.bot_avatar_cache, ctx, &bot_id),
    );
    card.bot_avatar = bot_avatar;

    match statistics {
        Ok(Ok(stats)) => apply_statistics(&mut card, stats),
        result => {
            tracing::warn!(bot_id = ctx.bot_id, error = ?result, "状态卡历史统计暂不可用");
        }
    }

    let callbacks = source.host.callback_totals();
    card.callbacks = Some(CallbackSummary {
        completed: callbacks.completed_calls,
        in_flight: callbacks.in_flight,
        average_ms: callbacks.average_duration_ms,
        max_ms: callbacks.max_duration_ms,
    });

    card.plugins = rows
        .into_iter()
        .map(|row| CardPlugin {
            name: row.display_name,
            unavailable: row.availability
                != crate::core::plugin_host::PluginStatusAvailability::Available,
            status: {
                use crate::core::plugin_host::PluginStatusAvailability::*;
                match row.availability {
                    Available => None,
                    TimedOut => Some("统计超时".into()),
                    Busy => Some("统计繁忙".into()),
                    Failed => Some("统计暂不可用".into()),
                    Invalid => Some("统计格式无效".into()),
                }
            },
            metrics: row
                .metrics
                .into_iter()
                .map(|item| CardMetric {
                    label: item.label,
                    value: item.value,
                })
                .collect(),
        })
        .collect();

    card
}

pub(super) fn record_command(commands: &CoreCommands, ctx: &RuntimeEventContext, command: &str) {
    let Some(source) = &commands.status_source else {
        return;
    };
    let Ok(permit) = commands.status_command_slots.clone().try_acquire_owned() else {
        tracing::warn!("核心指令统计写入队列已满");
        return;
    };
    let db = source.db.clone();
    let bot_id = ctx
        .domain_event
        .as_ref()
        .map(|event| event.bot.account_id.value().as_str().to_owned())
        .unwrap_or_else(|| ctx.bot_id.to_string());
    let user_id = ctx
        .event
        .get("user_id")
        .and_then(|value| match value {
            serde_json::Value::String(value) => Some(value.clone()),
            serde_json::Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    let command = command.to_owned();
    commands
        .background_tasks
        .spawn("core-command-status-record", async move {
            let _permit = permit;
            if let Err(error) = nuono_storage::status_commands::record_status_command(
                &db, &bot_id, &user_id, &command,
            )
            .await
            {
                tracing::warn!(%error, "核心指令统计写入失败");
            }
        });
}

fn apply_statistics(card: &mut StatusCard, stats: StatusStats) {
    card.interaction = Some(InteractionBlock {
        dau: stats.interaction.dau,
        yesterday_dau: stats.interaction.yesterday_dau,
        wau: stats.interaction.wau,
        mau: stats.interaction.mau,
    });
    card.today_current = Some(to_today_scope(&stats.current));
    card.today_all = Some(to_today_scope(&stats.all));
    card.daily = stats
        .daily
        .into_iter()
        .map(|day| CardDay {
            label: day.date.format("%m-%d").to_string(),
            interaction_dau: day.interaction_dau,
            all_sent: day.sent,
            current_sent: day.current_sent,
        })
        .collect();
}

fn to_today_scope(scope: &StatusScopeStats) -> TodayScope {
    TodayScope {
        received: scope.received,
        sent: scope.sent,
        commands: scope.commands,
        active_groups: scope.active_groups,
    }
}

/// 复用跨平台适配器头像解析链路获取当前机器人头像，带短超时与有界内存缓存，失败时平滑回退品牌图标。
async fn fetch_bot_avatar(
    cache: &Mutex<HashMap<String, CachedAvatar>>,
    ctx: &RuntimeEventContext,
    bot_id: &str,
) -> Option<Vec<u8>> {
    let identity = if let Some(event) = ctx.domain_event.as_ref() {
        let account = &event.bot.account_id;
        IdentityRef::new(
            account.platform().clone(),
            IdentityKind::User,
            account.scheme().clone(),
            account.value().as_str(),
            account.namespace().map(|ns| ns.as_str()),
        )
        .ok()?
    } else if bot_id.parse::<i128>().is_ok() {
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Numeric,
            bot_id,
            None::<&str>,
        )
        .ok()?
    } else {
        return None;
    };

    let cache_key = format!(
        "{:?}:{}:{:?}",
        identity.platform(),
        identity.value().as_str(),
        identity.namespace().map(|ns| ns.as_str()),
    );
    if let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(&cache_key)
    {
        let ttl = if entry.bytes.is_some() {
            BOT_AVATAR_CACHE_HIT_TTL
        } else {
            BOT_AVATAR_CACHE_MISS_TTL
        };
        if entry.fetched_at.elapsed() < ttl {
            return entry.bytes.clone();
        }
    }

    let request = UserAvatarRequest {
        identity,
        size: 256,
        max_bytes: BOT_AVATAR_MAX_BYTES,
        source_hint: None,
    };
    if request.validate().is_err() {
        return None;
    }

    let source = nuono_adapter::running()
        .legacy_codec_provider()
        .and_then(|provider| provider.avatar_source(&request).ok().flatten())?;

    let resolver = crate::media::HostImageResolver::shared();
    let bytes = match tokio::time::timeout(
        BOT_AVATAR_FETCH_TIMEOUT,
        resolver.resolve_image(&source, request.max_bytes),
    )
    .await
    {
        Ok(Ok(upload)) => Some(upload.bytes),
        Ok(Err(error)) => {
            tracing::debug!(bot_id, %error, "状态卡获取机器人头像失败，已回退默认图标");
            None
        }
        Err(_) => {
            tracing::debug!(bot_id, "状态卡获取机器人头像超时，已回退默认图标");
            None
        }
    };

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= BOT_AVATAR_CACHE_MAX_ENTRIES
            && !guard.contains_key(&cache_key)
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(
            cache_key,
            CachedAvatar {
                fetched_at: Instant::now(),
                bytes: bytes.clone(),
            },
        );
    }

    bytes
}

fn build_vitals(system: &SystemStatus) -> SystemVitals {
    if system.timestamp_secs == 0 {
        return SystemVitals {
            cpu_value: "采集中".into(),
            cpu_percent: None,
            mem_value: "采集中".into(),
            mem_percent: None,
            disk_value: "暂不可用".into(),
            disk_percent: None,
            rss_value: "采集中".into(),
            rss_note: "等待首次采样".into(),
        };
    }
    let mem_percent = (system.total_memory_mb > 0)
        .then_some(system.used_memory_mb as f32 * 100.0 / system.total_memory_mb as f32);
    let rss_note = if system.total_memory_mb > 0 {
        let ratio = system.process_memory_mb as f64 * 100.0 / system.total_memory_mb as f64;
        format!("占系统内存 {ratio:.1}%")
    } else {
        "当前进程常驻内存".to_owned()
    };
    SystemVitals {
        cpu_value: format!("{:.1}%", system.cpu_percent),
        cpu_percent: Some(system.cpu_percent),
        mem_value: format!(
            "{:.1} / {:.1}G",
            system.used_memory_mb as f64 / 1024.0,
            system.total_memory_mb as f64 / 1024.0
        ),
        mem_percent,
        disk_value: "暂不可用".into(),
        disk_percent: None,
        rss_value: format!("{} MiB", system.process_memory_mb),
        rss_note,
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn uptime(seconds: u64) -> String {
    let days = seconds / 86400;
    let hours = seconds / 3600 % 24;
    let minutes = seconds / 60 % 60;
    if days > 0 {
        format!("{days}天 {hours:02}:{minutes:02}")
    } else if hours > 0 {
        format!("{hours}小时 {minutes:02}分")
    } else {
        format!("{minutes}分钟")
    }
}

/// 图片渲染或发送失败时的纯文本回退渲染
pub(super) fn render(status: &SystemStatus) -> String {
    let heading = format!("nuono 运行状态\n版本：{}", env!("CARGO_PKG_VERSION"));
    if status.timestamp_secs == 0 {
        return format!("{heading}\n系统指标采集中，请稍后查看。");
    }
    format!(
        "{heading}\nCPU：{:.1}%\n系统内存：{} / {} MiB\n进程内存：{} MiB",
        status.cpu_percent, status.used_memory_mb, status.total_memory_mb, status.process_memory_mb,
    )
}
