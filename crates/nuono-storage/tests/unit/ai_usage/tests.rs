use super::*;
use nuono_ai::usage::{ReportedUsage, UsageContext, UsageOperation, UsageOutcome};
use sea_orm::{ColumnTrait, QueryFilter};
fn event(id: &str, at: DateTime<Utc>, usage: ReportedUsage, outcome: UsageOutcome) -> UsageEvent {
    UsageEvent {
        request_id: id.into(),
        started_at_ms: at.timestamp_millis() as u64,
        elapsed_ms: 42,
        context: UsageContext {
            model_id: Some(7),
            name: "Fixture model".into(),
            provider: "Local fixture".into(),
            source: "agent".into(),
            ..Default::default()
        },
        model: "fixture-chat".into(),
        operation: UsageOperation::Chat,
        outcome,
        usage,
    }
}
#[tokio::test]
async fn real_usage_aggregates_unknown_partial_failure_cancel_and_utc_boundaries() {
    let db = crate::test_support::test_db(2).await;
    let now = DateTime::parse_from_rfc3339("2026-10-14T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let observer = db.ai_usage_observer();
    observer.observe(event(
        "known",
        now - Duration::minutes(2),
        ReportedUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            cached_input_tokens: Some(40),
            reasoning_output_tokens: Some(5),
        },
        UsageOutcome::Succeeded,
    ));
    // 重放相同的请求事件 ID：验证持久化路径上的重试不会导致同一请求被重复统计。
    observer.observe(event(
        "known",
        now - Duration::minutes(2),
        ReportedUsage::default(),
        UsageOutcome::Failed,
    ));
    observer.observe(event(
        "unknown",
        now - Duration::days(1),
        ReportedUsage::default(),
        UsageOutcome::Succeeded,
    ));
    observer.observe(event(
        "failed",
        now - Duration::days(2),
        ReportedUsage::default(),
        UsageOutcome::Failed,
    ));
    observer.observe(event(
        "cancelled",
        now - Duration::days(2),
        ReportedUsage::default(),
        UsageOutcome::Cancelled,
    ));
    let mut embedding = event(
        "embedding",
        now - Duration::days(1),
        ReportedUsage {
            input_tokens: Some(9),
            total_tokens: Some(9),
            ..Default::default()
        },
        UsageOutcome::Succeeded,
    );
    embedding.operation = UsageOperation::Embedding;
    embedding.context.source = "memory_embedding".into();
    observer.observe(embedding);
    // 查询窗口应完整包含窗口起始那一天（UTC 自然日）的全部记录，但排除更早的日期以及晚于当前时间的未来记录。
    observer.observe(event(
        "first-day",
        now - Duration::days(6) - Duration::hours(12),
        ReportedUsage {
            total_tokens: Some(0),
            ..Default::default()
        },
        UsageOutcome::Succeeded,
    ));
    observer.observe(event(
        "outside",
        now - Duration::days(7),
        ReportedUsage {
            total_tokens: Some(999),
            ..Default::default()
        },
        UsageOutcome::Succeeded,
    ));
    observer.observe(event(
        "future",
        now + Duration::seconds(1),
        ReportedUsage {
            total_tokens: Some(999),
            ..Default::default()
        },
        UsageOutcome::Succeeded,
    ));
    let summary = db.ai_usage_summary_at(7, now).await.unwrap();
    assert_eq!(summary.totals.requests, 6);
    assert_eq!(summary.totals.successes, 4);
    assert_eq!(summary.totals.failures, 1);
    assert_eq!(summary.totals.cancelled, 1);
    assert_eq!(summary.totals.known_usage_requests, 3);
    assert_eq!(summary.totals.unknown_usage_requests, 3);
    assert_eq!(summary.totals.input_tokens, Some(109));
    assert_eq!(summary.totals.output_tokens, Some(20));
    assert_eq!(summary.totals.total_tokens, Some(129));
    assert_eq!(summary.totals.cached_input_tokens, Some(40));
    assert_eq!(summary.totals.reasoning_output_tokens, Some(5));
    assert_eq!(summary.totals.total_reported_requests, 3);
    assert_eq!(summary.totals.output_reported_requests, 1);
    assert_eq!(summary.daily.len(), 7);
    assert_eq!(summary.daily[0].counts.total_tokens, Some(0));
    assert!(
        summary
            .daily
            .iter()
            .any(|day| day.counts.requests == 0 && day.counts.total_tokens.is_none())
    );
    assert_eq!(summary.models.len(), 2);
    assert_eq!(summary.unrecorded_requests, 0);
    let row = ai_usage_events::Entity::find()
        .filter(ai_usage_events::Column::RequestId.eq("known"))
        .one(db.orm())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.outcome, "succeeded");
    assert_eq!(row.total_tokens, Some(120));
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn no_provider_reports_stay_null_and_bad_ranges_are_explicit_errors() {
    let db = crate::test_support::test_db(2).await;
    let summary = db.ai_usage_summary(30).await.unwrap();
    assert_eq!(summary.totals.requests, 0);
    assert_eq!(summary.totals.input_tokens, None);
    assert_eq!(summary.totals.total_tokens, None);
    assert_eq!(summary.daily.len(), 30);
    assert!(db.ai_usage_summary(8).await.is_err());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn requests_in_the_current_millisecond_are_included_without_including_the_next_one() {
    let db = crate::test_support::test_db(2).await;
    let at = DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
    let observer = db.ai_usage_observer();
    observer.observe(event(
        "current",
        at,
        ReportedUsage::default(),
        UsageOutcome::Succeeded,
    ));
    observer.observe(event(
        "next",
        at + Duration::milliseconds(1),
        ReportedUsage::default(),
        UsageOutcome::Succeeded,
    ));
    let summary = db.ai_usage_summary_at(7, at).await.unwrap();
    assert_eq!(summary.totals.requests, 1);
    assert_eq!(summary.totals.unknown_usage_requests, 1);
    db.shutdown().await.unwrap();
}
#[tokio::test]
async fn invalid_metadata_is_visible_as_loss_without_discarding_following_valid_records() {
    let db = crate::test_support::test_db(2).await;
    let at = Utc::now() - Duration::seconds(1);
    let observer = db.ai_usage_observer();
    let mut invalid = event("bad", at, ReportedUsage::default(), UsageOutcome::Succeeded);
    invalid.model = "invalid\0model".into();
    observer.observe(invalid);
    observer.observe(event(
        "good",
        at,
        ReportedUsage {
            total_tokens: Some(4),
            ..Default::default()
        },
        UsageOutcome::Succeeded,
    ));
    let summary = db.ai_usage_summary(7).await.unwrap();
    assert_eq!(summary.totals.requests, 1);
    assert_eq!(summary.totals.total_tokens, Some(4));
    assert_eq!(summary.unrecorded_requests, 1);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn excessive_model_groups_are_rejected_explicitly_and_a_shorter_range_still_works() {
    let db = crate::test_support::test_db(2).await;
    db.ensure_ai_module().await.unwrap();
    let at = Utc::now() - Duration::days(10);
    let mut rows = Vec::new();
    for index in 0..2001 {
        rows.push(ai_usage_events::ActiveModel {
            request_id: Set(format!("group-{index}")),
            started_at_ms: Set(at.timestamp_millis()),
            day: Set(at.format("%Y-%m-%d").to_string()),
            model_id: Set(None),
            model: Set(format!("model-{index}")),
            name: Set("Fixture".into()),
            provider: Set("Fixture".into()),
            source: Set("model_test".into()),
            operation: Set("chat".into()),
            outcome: Set("succeeded".into()),
            elapsed_ms: Set(1),
            input_tokens: Set(None),
            output_tokens: Set(None),
            total_tokens: Set(Some(1)),
            cached_input_tokens: Set(None),
            reasoning_output_tokens: Set(None),
            account_id: Set(None),
            group_id: Set(None),
            persona_id: Set(None),
            quota_counted: Set(false),
        });
    }
    for chunk in rows.chunks(200) {
        ai_usage_events::Entity::insert_many(chunk.iter().cloned())
            .exec(db.orm())
            .await
            .unwrap();
    }
    assert!(
        matches!(db.ai_usage_summary(30).await, Err(NuonoError::Validation(message)) if message.contains("2000") && message.contains("缩短"))
    );
    assert_eq!(db.ai_usage_summary(7).await.unwrap().totals.requests, 0);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn token_trend_and_multi_period_group_user_quotas_work_independently() {
    use chrono::TimeZone;
    use nuono_app::entitlement::{
        AiQuotaKind, AiTokenQuotaLimits, AiTokenQuotaPeriod, SUBJECT_GROUP, SUBJECT_USER,
    };

    let db = crate::test_support::test_db(2).await;
    db.ensure_ai_module().await.unwrap();
    let cst = FixedOffset::east_opt(8 * 3600).unwrap();
    let now_utc = cst
        .with_ymd_and_hms(2026, 11, 22, 10, 35, 20)
        .unwrap()
        .with_timezone(&Utc);
    let at_cst = |y, m, d, hh, mm, ss| {
        cst.with_ymd_and_hms(y, m, d, hh, mm, ss)
            .unwrap()
            .with_timezone(&Utc)
            .timestamp_millis() as u64
    };

    let observer = db.ai_usage_observer();
    // 同分钟对话（计入群 10 与用户 20 配额）
    observer.observe(UsageEvent {
        request_id: "q-min".into(),
        started_at_ms: at_cst(2026, 11, 22, 10, 35, 5),
        elapsed_ms: 80,
        context: UsageContext {
            model_id: Some(1),
            name: "Chat".into(),
            provider: "DeepSeek".into(),
            source: "agent".into(),
            account_id: Some(20),
            group_id: Some(10),
            persona_id: None,
            quota_counted: true,
        },
        model: "deepseek-chat".into(),
        operation: UsageOperation::Chat,
        outcome: UsageOutcome::Succeeded,
        usage: ReportedUsage {
            input_tokens: Some(120),
            output_tokens: Some(80),
            total_tokens: Some(200),
            ..Default::default()
        },
    });
    // 同小时上一分钟对话（计入群 10 与用户 20）
    observer.observe(UsageEvent {
        request_id: "q-hour".into(),
        started_at_ms: at_cst(2026, 11, 22, 10, 12, 0),
        elapsed_ms: 90,
        context: UsageContext {
            model_id: Some(1),
            name: "Chat".into(),
            provider: "DeepSeek".into(),
            source: "agent".into(),
            account_id: Some(20),
            group_id: Some(10),
            persona_id: None,
            quota_counted: true,
        },
        model: "deepseek-chat".into(),
        operation: UsageOperation::Chat,
        outcome: UsageOutcome::Succeeded,
        usage: ReportedUsage {
            input_tokens: Some(300),
            output_tokens: Some(200),
            total_tokens: Some(500),
            ..Default::default()
        },
    });
    // 今日更早小时的后台记忆整理（不计入用户/群配额，但计入全局趋势）
    observer.observe(UsageEvent {
        request_id: "q-bg".into(),
        started_at_ms: at_cst(2026, 11, 22, 8, 5, 0),
        elapsed_ms: 50,
        context: UsageContext {
            model_id: Some(1),
            name: "Chat".into(),
            provider: "DeepSeek".into(),
            source: "memory_maintenance".into(),
            account_id: Some(20),
            group_id: Some(10),
            persona_id: None,
            quota_counted: false,
        },
        model: "deepseek-chat".into(),
        operation: UsageOperation::Chat,
        outcome: UsageOutcome::Succeeded,
        usage: ReportedUsage {
            input_tokens: Some(800),
            output_tokens: Some(200),
            total_tokens: Some(1000),
            ..Default::default()
        },
    });
    // 本月更早一天的对话（仅计入月度）
    observer.observe(UsageEvent {
        request_id: "q-month".into(),
        started_at_ms: at_cst(2026, 11, 5, 9, 0, 0),
        elapsed_ms: 60,
        context: UsageContext {
            model_id: Some(1),
            name: "Chat".into(),
            provider: "DeepSeek".into(),
            source: "agent".into(),
            account_id: Some(20),
            group_id: Some(10),
            persona_id: None,
            quota_counted: true,
        },
        model: "deepseek-chat".into(),
        operation: UsageOperation::Chat,
        outcome: UsageOutcome::Succeeded,
        usage: ReportedUsage {
            input_tokens: Some(700),
            output_tokens: Some(300),
            total_tokens: Some(1000),
            ..Default::default()
        },
    });

    // 1. 总览 Token 趋势应包含全部全局调用（含后台整理），按东八区今日分桶。
    let trend = db
        .ai_token_trend_rows_at(crate::statistics::MessageTrendRange::Today, 480, now_utc)
        .await
        .unwrap();
    assert_eq!(trend.len(), 11); // 00:00 .. 10:00
    assert_eq!(trend[8].time, "2026-11-22 08:00");
    assert_eq!(trend[8].total_tokens, 1000);
    assert_eq!(trend[10].time, "2026-11-22 10:00");
    assert_eq!(trend[10].input_tokens, 420);
    assert_eq!(trend[10].output_tokens, 280);
    assert_eq!(trend[10].total_tokens, 700);

    // 2. 群/个人计费口径不包含后台记忆整理。
    let usage = db
        .ai_token_quota_usage_at(SUBJECT_GROUP, 10, 480, now_utc)
        .await
        .unwrap();
    assert_eq!(usage.minute_tokens, 200);
    assert_eq!(usage.hour_tokens, 700);
    assert_eq!(usage.day_tokens, 700);
    assert_eq!(usage.month_tokens, 1700);
    assert_eq!(usage.minute_requests, 1);
    assert_eq!(usage.hour_requests, 2);
    assert_eq!(usage.day_requests, 2);
    assert_eq!(usage.month_requests, 3);

    // 3. 个人分钟超限拦截，且不影响未超限的群成员。
    db.set_ai_token_quota(
        SUBJECT_USER,
        20,
        &AiTokenQuotaLimits {
            minute_tokens: Some(200),
            ..Default::default()
        },
        480,
    )
    .await
    .unwrap();
    let exceeded = db
        .check_ai_token_quota_at(Some(20), Some(10), 480, now_utc)
        .await
        .unwrap()
        .expect("个人分钟限额应触发拦截");
    assert_eq!(exceeded.subject_type, SUBJECT_USER);
    assert_eq!(exceeded.kind, AiQuotaKind::Tokens);
    assert_eq!(exceeded.period, AiTokenQuotaPeriod::Minute);
    assert!(
        db.check_ai_token_quota_at(Some(21), Some(10), 480, now_utc)
            .await
            .unwrap()
            .is_none()
    );

    // 4. 全站默认用户次数限额：清空账号 20 个人限额后，自动继承全站默认每日次数并被拦截；单独配置宽松限额后覆盖默认。
    db.set_ai_token_quota(SUBJECT_USER, 20, &AiTokenQuotaLimits::default(), 480)
        .await
        .unwrap();
    db.set_default_user_ai_quota(&AiTokenQuotaLimits {
        day_requests: Some(2),
        ..Default::default()
    })
    .await
    .unwrap();
    let default_exceeded = db
        .check_ai_token_quota_at(Some(20), Some(10), 480, now_utc)
        .await
        .unwrap()
        .expect("未单独配置限额的账号应继承全站默认每日次数上限");
    assert_eq!(default_exceeded.subject_type, SUBJECT_USER);
    assert_eq!(default_exceeded.kind, AiQuotaKind::Requests);
    assert_eq!(default_exceeded.period, AiTokenQuotaPeriod::Day);
    assert!(default_exceeded.user_message().contains("对话次数已用完"));

    // 为账号 20 单独设置更高的每日次数后，应覆盖全站默认限额并放行。
    db.set_ai_token_quota(
        SUBJECT_USER,
        20,
        &AiTokenQuotaLimits {
            day_requests: Some(10),
            ..Default::default()
        },
        480,
    )
    .await
    .unwrap();
    assert!(
        db.check_ai_token_quota_at(Some(20), Some(10), 480, now_utc)
            .await
            .unwrap()
            .is_none()
    );
    db.set_default_user_ai_quota(&AiTokenQuotaLimits::default())
        .await
        .unwrap();
    db.set_ai_token_quota(SUBJECT_USER, 20, &AiTokenQuotaLimits::default(), 480)
        .await
        .unwrap();

    // 5. 群月度超限会拦截群内所有成员。
    db.set_ai_token_quota(
        SUBJECT_GROUP,
        10,
        &AiTokenQuotaLimits {
            month_tokens: Some(1500),
            ..Default::default()
        },
        480,
    )
    .await
    .unwrap();
    let group_exceeded = db
        .check_ai_token_quota_at(Some(21), Some(10), 480, now_utc)
        .await
        .unwrap()
        .expect("群月度限额应触发拦截");
    assert_eq!(group_exceeded.subject_type, SUBJECT_GROUP);
    assert_eq!(group_exceeded.period, AiTokenQuotaPeriod::Month);

    // 6. 全清空即撤销限制。
    db.set_ai_token_quota(SUBJECT_GROUP, 10, &AiTokenQuotaLimits::default(), 480)
        .await
        .unwrap();
    assert!(
        db.check_ai_token_quota_at(Some(21), Some(10), 480, now_utc)
            .await
            .unwrap()
            .is_none()
    );
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_writer_join_is_reported_once_and_does_not_panic_on_shutdown_retry() {
    let db = crate::test_support::test_db(2).await;
    {
        let handle = db.ai_usage.handle.lock().await;
        handle.as_ref().unwrap().abort();
    }
    assert!(db.ai_usage.shutdown().await.is_err());
    db.ai_usage.shutdown().await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn cache_hit_rate_denominator_excludes_unreported_requests_and_clamps_overflow() {
    let db = crate::test_support::test_db(2).await;
    let now = DateTime::parse_from_rfc3339("2026-10-14T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let observer = db.ai_usage_observer();
    // 1. 正常命中：100 输入中命中 80 缓存。
    observer.observe(event(
        "hit",
        now - Duration::minutes(10),
        ReportedUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            cached_input_tokens: Some(80),
            reasoning_output_tokens: None,
        },
        UsageOutcome::Succeeded,
    ));
    // 2. 上报了 0 缓存：计入同口径分母与缓存上报次数，但不计入命中请求数。
    observer.observe(event(
        "miss",
        now - Duration::minutes(8),
        ReportedUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            cached_input_tokens: Some(0),
            reasoning_output_tokens: None,
        },
        UsageOutcome::Succeeded,
    ));
    // 3. 未上报缓存字段的大输入请求：不能污染缓存命中率分母。
    observer.observe(event(
        "no-cache-field",
        now - Duration::minutes(6),
        ReportedUsage {
            input_tokens: Some(1000),
            output_tokens: Some(100),
            total_tokens: Some(1100),
            cached_input_tokens: None,
            reasoning_output_tokens: None,
        },
        UsageOutcome::Succeeded,
    ));
    // 4. 异常网关上报 cached > input：分子按单次请求截断至不超过 input_tokens。
    observer.observe(event(
        "overflow",
        now - Duration::minutes(4),
        ReportedUsage {
            input_tokens: Some(50),
            output_tokens: Some(10),
            total_tokens: Some(60),
            cached_input_tokens: Some(90),
            reasoning_output_tokens: None,
        },
        UsageOutcome::Succeeded,
    ));

    let summary = db.ai_usage_summary_at(7, now).await.unwrap();
    assert_eq!(summary.totals.input_tokens, Some(1250));
    assert_eq!(summary.totals.cached_input_tokens, Some(170));
    // 同口径分母 = 100 + 100 + 50 = 250（排除未上报缓存的 1000）
    assert_eq!(summary.totals.cached_input_eligible_tokens, Some(250));
    // 同口径分子 = 80 + 0 + min(90, 50) = 130
    assert_eq!(summary.totals.cached_input_matched_tokens, Some(130));
    assert_eq!(summary.totals.cached_input_reported_requests, 3);
    assert_eq!(summary.totals.cache_hit_requests, 2);
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_token_quota_usage_tracks_day_and_month_windows() {
    let db = crate::test_support::test_db(2).await;
    let now = DateTime::parse_from_rfc3339("2026-10-14T12:00:00+08:00")
        .unwrap()
        .with_timezone(&Utc);
    let observer = db.ai_usage_observer();
    let persona_id = "11111111-1111-4111-8111-111111111111";

    let make =
        |id: &str, at: DateTime<Utc>, tokens: u64, counted: bool, pid: Option<&str>| UsageEvent {
            request_id: id.into(),
            started_at_ms: at.timestamp_millis() as u64,
            elapsed_ms: 20,
            context: UsageContext {
                model_id: Some(1),
                name: "Fixture".into(),
                provider: "Local".into(),
                source: "agent".into(),
                persona_id: pid.map(ToOwned::to_owned),
                quota_counted: counted,
                ..Default::default()
            },
            model: "fixture".into(),
            operation: UsageOperation::Chat,
            outcome: UsageOutcome::Succeeded,
            usage: ReportedUsage {
                total_tokens: Some(tokens),
                ..Default::default()
            },
        };

    // 当日计费请求：计入日与月
    observer.observe(make(
        "p-today",
        now - Duration::minutes(10),
        1200,
        true,
        Some(persona_id),
    ));
    // 本月前一日计费请求：只计入月，不计入今日
    observer.observe(make(
        "p-earlier-month",
        now - Duration::days(2),
        3000,
        true,
        Some(persona_id),
    ));
    // 后台记忆任务（quota_counted = false）：不计入配额
    observer.observe(make(
        "p-bg",
        now - Duration::minutes(5),
        5000,
        false,
        Some(persona_id),
    ));
    // 其他角色：互不干扰
    observer.observe(make(
        "p-other",
        now - Duration::minutes(3),
        9999,
        true,
        Some("22222222-2222-4222-8222-222222222222"),
    ));

    let usage = db
        .persona_token_quota_usage_at(persona_id, 480, now)
        .await
        .unwrap();
    assert_eq!(usage.day_tokens, 1200);
    assert_eq!(usage.month_tokens, 4200);
    db.shutdown().await.unwrap();
}
