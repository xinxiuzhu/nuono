//! AI 异常站长告警：在推理失败、超时或投递异常时，通过同平台当前机器人私聊直达已绑定站长并同步写入站内通知，
//! 内置 5 分钟同类错误冷却与折叠计数，防止上游故障期间刷屏轰炸或触发聊天平台风控。

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use nuono_app::groups::GroupStore;
use tracing::{debug, warn};

use crate::{config::ConfigManager, core::event_kernel::RuntimeEventContext, db::Database};

/// 同类 AI 异常向站长推送告警的冷却时长（5 分钟）。
const OWNER_ALERT_COOLDOWN: Duration = Duration::from_secs(300);
/// 进程级冷却桶上限，避免异常字符串高度发散时占用过多内存。
const MAX_THROTTLE_BUCKETS: usize = 512;

/// 单次 AI 异常的告警上下文。
#[derive(Debug, Clone)]
pub(crate) struct OwnerErrorAlert {
    pub platform: String,
    pub bot_id: i64,
    pub group_id: Option<i64>,
    pub user_id: i64,
    pub persona_name: Option<String>,
    pub model: Option<String>,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy)]
struct ThrottleBucket {
    last_sent: Instant,
    suppressed: u64,
}

#[derive(Debug, Default)]
pub(crate) struct OwnerAlertThrottle {
    buckets: DashMap<String, ThrottleBucket>,
}

impl OwnerAlertThrottle {
    pub(crate) fn global() -> &'static Self {
        static INSTANCE: OnceLock<OwnerAlertThrottle> = OnceLock::new();
        INSTANCE.get_or_init(OwnerAlertThrottle::default)
    }

    /// 检查给定指纹当前是否允许发送告警。
    ///
    /// - 返回 `Some(suppressed)` 表示允许发送，`suppressed` 为自上次发送以来被折叠的同类次数；
    /// - 返回 `None` 表示仍在 5 分钟冷却窗口内，已累计折叠计数，本次跳过发送。
    pub(crate) fn check_and_record(
        &self,
        fingerprint: &str,
        now: Instant,
        cooldown: Duration,
    ) -> Option<u64> {
        if let Some(mut entry) = self.buckets.get_mut(fingerprint) {
            if now.saturating_duration_since(entry.last_sent) < cooldown {
                entry.suppressed = entry.suppressed.saturating_add(1);
                return None;
            }
            let suppressed = entry.suppressed;
            entry.last_sent = now;
            entry.suppressed = 0;
            return Some(suppressed);
        }
        if self.buckets.len() >= MAX_THROTTLE_BUCKETS {
            self.buckets
                .retain(|_, bucket| now.saturating_duration_since(bucket.last_sent) < cooldown);
        }
        self.buckets.insert(
            fingerprint.to_owned(),
            ThrottleBucket {
                last_sent: now,
                suppressed: 0,
            },
        );
        Some(0)
    }
}

/// 生成用于冷却聚合的稳定错误指纹：归一化首行错误文本并折叠 5 位及以上的连续数字编号，
/// 保留 HTTP 状态码与版本号（如 `400`、`1.1`），避免同因报错因请求 ID 不同而绕过冷却。
fn error_fingerprint(alert: &OwnerErrorAlert) -> String {
    let first_line = alert
        .detail
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(alert.status.as_str())
        .trim();
    let mut normalized = String::with_capacity(first_line.len().min(160));
    let mut digits = String::new();
    let flush_digits = |out: &mut String, buf: &mut String| {
        if buf.len() >= 5 {
            out.push_str("<id>");
        } else {
            out.push_str(buf);
        }
        buf.clear();
    };
    for ch in first_line.chars() {
        if normalized.chars().count() >= 160 {
            break;
        }
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            flush_digits(&mut normalized, &mut digits);
            normalized.push(ch);
        }
    }
    flush_digits(&mut normalized, &mut digits);
    format!(
        "{}:{}:{}:{}:{}",
        nuono_app::agent::output::normalize_platform_key(&alert.platform),
        alert.bot_id,
        alert.status,
        alert.model.as_deref().unwrap_or(""),
        normalized
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    let mut iter = clean.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn platform_display_name(platform: &str) -> &str {
    match nuono_app::agent::output::normalize_platform_key(platform).as_str() {
        "onebot" => "OneBot",
        "milky" => "Milky",
        "qq_official" => "QQ 官方",
        "telegram" => "Telegram",
        "discord" => "Discord",
        "feishu" => "飞书",
        _ => platform,
    }
}

/// 组装发送给站长的清晰告警正文。
pub(crate) fn format_owner_alert(
    alert: &OwnerErrorAlert,
    group_name: Option<&str>,
    suppressed: u64,
) -> (String, String) {
    let persona = alert
        .persona_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("默认助手");
    let platform = platform_display_name(&alert.platform);
    let location = match alert.group_id {
        Some(gid) => match group_name.filter(|s| !s.trim().is_empty()) {
            Some(name) => format!("群聊「{name}」({gid} · {platform})"),
            None => format!("群聊 {gid}（{platform}）"),
        },
        None if alert.user_id > 0 => format!("私聊用户 {}（{platform}）", alert.user_id),
        None => format!("私聊会话（{platform}）"),
    };
    let status_label = match alert.status.as_str() {
        "timed_out" => "推理超时",
        "delivery_failed" => "回复投递异常",
        _ => "模型调用失败",
    };
    let title = format!("AI {status_label}：{persona}");
    let mut lines = vec![
        format!("[AI {status_label}]"),
        format!("角色：{persona}"),
        format!("位置：{location}"),
    ];
    if let Some(model) = alert.model.as_deref().filter(|m| !m.trim().is_empty()) {
        lines.push(format!("模型：{model}"));
    }
    lines.push(format!("原因：{}", truncate_chars(&alert.detail, 400)));
    if suppressed > 0 {
        lines.push(format!("提示：过去 5 分钟内同类异常已折叠 {suppressed} 次"));
    }
    lines.push("详情请前往后台「AI → 会话与轨迹」查看。".to_owned());
    (title, lines.join("\n"))
}

/// 异步触发站长告警：先过 5 分钟同类冷却，再同步写入站内通知，并在开关开启时通过当前机器人私聊发给站长同平台已绑定账号。
/// 任意发送失败仅记录日志，绝不向原群聊抛出错误或引发循环。
pub(crate) async fn notify_owner_ai_error(
    db: &Database,
    config: &ConfigManager,
    reply_context: &RuntimeEventContext<'_>,
    alert: OwnerErrorAlert,
) {
    let fingerprint = error_fingerprint(&alert);
    let Some(suppressed) = OwnerAlertThrottle::global().check_and_record(
        &fingerprint,
        Instant::now(),
        OWNER_ALERT_COOLDOWN,
    ) else {
        debug!(
            platform = %alert.platform,
            bot_id = alert.bot_id,
            status = %alert.status,
            "AI 异常告警处于 5 分钟冷却窗口内，已折叠"
        );
        return;
    };

    let (owner_ids, native_targets) = match db.active_owner_alert_targets(&alert.platform).await {
        Ok(targets) => targets,
        Err(error) => {
            warn!(error = %error, "查询站长告警目标失败，跳过 AI 异常通知");
            return;
        }
    };
    if owner_ids.is_empty() && native_targets.is_empty() {
        return;
    }

    let group_name = if let Some(gid) = alert.group_id {
        let gid_str = gid.to_string();
        let norm_platform = nuono_app::agent::output::normalize_platform_key(&alert.platform);
        GroupStore::list_groups(db, None)
            .await
            .ok()
            .and_then(|groups| {
                groups.into_iter().find_map(|g| {
                    (nuono_app::agent::output::normalize_platform_key(&g.platform) == norm_platform
                        && g.native_group_id == gid_str)
                        .then_some(g.group_name)
                        .flatten()
                })
            })
    } else {
        None
    };

    let (title, body) = format_owner_alert(&alert, group_name.as_deref(), suppressed);

    // 1. 站内通知兜底（始终记录，不受私聊开关或平台主动私聊限制影响）。
    if !owner_ids.is_empty()
        && let Err(error) = db
            .push_notifications_atomic(
                &owner_ids,
                "ai_error",
                &[(title, body.clone(), "/ai/runs".to_owned())],
            )
            .await
    {
        warn!(error = %error, "写入站长 AI 异常站内通知失败");
    }

    // 2. 同平台当前机器人主动私聊直达站长已绑定账号（受 AI 设置 `notify_owner_on_error` 控制）。
    let dm_enabled = config.snapshot().await.ai.notify_owner_on_error;
    if !dm_enabled || native_targets.is_empty() {
        return;
    }
    for target_uid in native_targets {
        let ok = reply_context
            .send_private_text_to(&target_uid, body.clone(), "AgentAlert")
            .await;
        if !ok {
            warn!(
                platform = %alert.platform,
                bot_id = alert.bot_id,
                target_uid = %target_uid,
                "通过当前机器人私聊发送 AI 异常告警失败（已保留站内通知）"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_alert(detail: &str) -> OwnerErrorAlert {
        OwnerErrorAlert {
            platform: "onebot".into(),
            bot_id: 10001,
            group_id: Some(987654321),
            user_id: 22222,
            persona_name: Some("小菲比".into()),
            model: Some("meta/muse-ember-1.1".into()),
            status: "failed".into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn throttle_coalesces_same_error_within_five_minutes_and_reports_suppressed_count() {
        let throttle = OwnerAlertThrottle::default();
        let t0 = Instant::now();
        let fp_a = error_fingerprint(&sample_alert(
            "模型调用失败：HTTP 400: unknown provider for model meta/muse-ember-1.1 (req 123456789)",
        ));
        let fp_a_other_id = error_fingerprint(&sample_alert(
            "模型调用失败：HTTP 400: unknown provider for model meta/muse-ember-1.1 (req 987654321)",
        ));
        // 不同长数字请求编号折叠到同一指纹，避免绕过冷却。
        assert_eq!(fp_a, fp_a_other_id);

        assert_eq!(
            throttle.check_and_record(&fp_a, t0, OWNER_ALERT_COOLDOWN),
            Some(0)
        );
        assert_eq!(
            throttle.check_and_record(&fp_a, t0 + Duration::from_secs(30), OWNER_ALERT_COOLDOWN),
            None
        );
        assert_eq!(
            throttle.check_and_record(&fp_a, t0 + Duration::from_secs(120), OWNER_ALERT_COOLDOWN),
            None
        );

        // 不同错误指纹互不影响，立即放行。
        let fp_b = error_fingerprint(&sample_alert("任务推理超时"));
        assert_eq!(
            throttle.check_and_record(&fp_b, t0 + Duration::from_secs(40), OWNER_ALERT_COOLDOWN),
            Some(0)
        );

        // 冷却满 5 分钟后再次放行，并汇报期间被折叠的 2 次异常。
        assert_eq!(
            throttle.check_and_record(&fp_a, t0 + OWNER_ALERT_COOLDOWN, OWNER_ALERT_COOLDOWN),
            Some(2)
        );
        // 新窗口内重新进入冷却。
        assert_eq!(
            throttle.check_and_record(
                &fp_a,
                t0 + OWNER_ALERT_COOLDOWN + Duration::from_secs(1),
                OWNER_ALERT_COOLDOWN
            ),
            None
        );
    }

    #[test]
    fn formatted_owner_alert_contains_persona_group_model_detail_and_suppressed_note() {
        let alert = sample_alert("HTTP 400: unknown provider for model meta/muse-ember-1.1");
        let (title, body) = format_owner_alert(&alert, Some("菲比粉丝群"), 3);
        assert_eq!(title, "AI 模型调用失败：小菲比");
        assert!(body.contains("角色：小菲比"));
        assert!(body.contains("群聊「菲比粉丝群」(987654321 · OneBot)"));
        assert!(body.contains("模型：meta/muse-ember-1.1"));
        assert!(body.contains("HTTP 400: unknown provider for model meta/muse-ember-1.1"));
        assert!(body.contains("已折叠 3 次"));
    }
}
