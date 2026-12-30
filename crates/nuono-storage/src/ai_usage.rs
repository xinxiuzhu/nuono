//! 模型服务商上报的 AI 用量事件异步有界落盘队列，并在服务关闭时排空待写数据。
use crate::{
    db::Database,
    entity::{ai_usage_events, entitlements},
    error::{NuonoError, Result},
};
use chrono::{DateTime, Datelike, Duration, FixedOffset, Timelike, Utc};
use nuono_ai::usage::{UsageEvent, UsageObserver};
use nuono_app::entitlement::{
    AiTokenQuotaExceeded, AiTokenQuotaLimits, AiTokenQuotaSnapshot, AiTokenQuotaUsage,
    DEFAULT_GROUP_QUOTA_SUBJECT_ID, DEFAULT_USER_QUOTA_SUBJECT_ID, EntitlementUpsert,
    FEATURE_AI_DEFAULT_GROUP_QUOTA, FEATURE_AI_DEFAULT_USER_QUOTA, FEATURE_AI_TOKEN_QUOTA,
    SOURCE_MANUAL, STATUS_ACTIVE, SUBJECT_GROUP, SUBJECT_USER,
};
use sea_orm::{
    AccessMode, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    IsolationLevel, QueryFilter, QueryResult, Set, Statement, TransactionTrait,
    sea_query::OnConflict,
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot};

const QUEUE_CAPACITY: usize = 4096;
const TOKEN_FIELDS: [&str; 5] = [
    "input",
    "output",
    "total",
    "cached_input",
    "reasoning_output",
];

#[derive(Debug)]
enum Command {
    Record(Box<UsageEvent>),
    Flush(oneshot::Sender<()>),
}

#[derive(Debug)]
pub(crate) struct UsageWriter {
    tx: Mutex<Option<mpsc::Sender<Command>>>,
    handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    lost: Arc<AtomicU64>,
}
impl UsageWriter {
    pub(crate) fn start(conn: DatabaseConnection, ai_ready: Arc<AtomicU8>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel(QUEUE_CAPACITY);
        let lost = Arc::new(AtomicU64::new(0));
        let worker_lost = lost.clone();
        let handle = tokio::spawn(async move {
            let mut retry_after = None;
            while let Some(command) = rx.recv().await {
                match command {
                    Command::Record(event) => {
                        if retry_after.is_some_and(|at| std::time::Instant::now() < at) {
                            worker_lost.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let result =
                            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                                if ai_ready.load(Ordering::Acquire)
                                    != crate::db::AI_MODULE_INSTALLED
                                {
                                    crate::db::migrations::ensure_ai_module(&conn).await?;
                                    ai_ready
                                        .store(crate::db::AI_MODULE_INSTALLED, Ordering::Release);
                                }
                                insert(&conn, *event).await
                            })
                            .await;
                        if !matches!(&result, Ok(Ok(()))) {
                            worker_lost.fetch_add(1, Ordering::Relaxed);
                            // 单条格式非法的记录直接丢弃，不能影响后续正常记录的写入；
                            // 只有遇到数据库不可用或超时故障时才进入退避冷却。
                            if !matches!(&result, Ok(Err(NuonoError::Validation(_)))) {
                                retry_after = Some(
                                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                                );
                            }
                            tracing::warn!("AI 用量记录写入失败；统计不包含此请求");
                        }
                    }
                    Command::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            handle: tokio::sync::Mutex::new(Some(handle)),
            lost,
        })
    }
    async fn flush(&self) -> Result<()> {
        let tx = self.tx.lock().ok().and_then(|tx| tx.clone());
        if let Some(tx) = tx {
            let (done, completed) = oneshot::channel();
            tx.send(Command::Flush(done))
                .await
                .map_err(|_| NuonoError::DatabaseQuery("AI 用量记录队列已关闭".into()))?;
            completed
                .await
                .map_err(|_| NuonoError::DatabaseQuery("AI 用量记录队列已退出".into()))?;
        }
        Ok(())
    }
    pub(crate) async fn shutdown(&self) -> Result<()> {
        if let Ok(mut tx) = self.tx.lock() {
            tx.take();
        }
        // 在 await 等待期间将任务句柄保留在共享状态中：
        // 这样多个并发调用方可以共同等待同一次排空完成，且单个调用方中途取消也不会中断后台等待。
        let mut handle = self.handle.lock().await;
        if let Some(worker) = handle.as_mut() {
            let result = worker.await;
            *handle = None;
            result.map_err(|_| NuonoError::DatabaseQuery("等待 AI 用量记录任务失败".into()))?;
        }
        Ok(())
    }
}
impl UsageObserver for UsageWriter {
    fn observe(&self, event: UsageEvent) {
        let accepted = self
            .tx
            .lock()
            .ok()
            .and_then(|tx| {
                tx.as_ref()
                    .map(|tx| tx.try_send(Command::Record(Box::new(event))).is_ok())
            })
            .unwrap_or(false);
        if !accepted {
            self.lost.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("AI 用量记录队列不可用；统计不包含此请求");
        }
    }
}

fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| NuonoError::Validation("AI 用量计数超过存储范围".into()))
}
async fn insert(conn: &DatabaseConnection, event: UsageEvent) -> Result<()> {
    let started = integer(event.started_at_ms)?;
    let day = DateTime::from_timestamp_millis(started)
        .ok_or_else(|| NuonoError::Validation("AI 用量时间无效".into()))?
        .format("%Y-%m-%d")
        .to_string();
    for (value, limit) in [
        (&event.request_id, 64),
        (&event.model, 256),
        (&event.context.name, 512),
        (&event.context.provider, 256),
        (&event.context.source, 64),
    ] {
        if value.len() > limit || value.contains('\0') {
            return Err(NuonoError::Validation("AI 用量元数据无效".into()));
        }
    }
    if event.request_id.is_empty() {
        return Err(NuonoError::Validation("AI 用量请求编号缺失".into()));
    }
    if let Some(pid) = event.context.persona_id.as_deref()
        && (pid.len() > 64 || pid.contains('\0'))
    {
        return Err(NuonoError::Validation("AI 用量角色标识无效".into()));
    }
    let usage = event.usage;
    let row = ai_usage_events::ActiveModel {
        request_id: Set(event.request_id),
        started_at_ms: Set(started),
        day: Set(day),
        model_id: Set(event.context.model_id),
        model: Set(event.model),
        name: Set(event.context.name),
        provider: Set(event.context.provider),
        source: Set(event.context.source),
        operation: Set(event.operation.as_str().into()),
        outcome: Set(event.outcome.as_str().into()),
        elapsed_ms: Set(integer(event.elapsed_ms)?),
        input_tokens: Set(usage.input_tokens.map(integer).transpose()?),
        output_tokens: Set(usage.output_tokens.map(integer).transpose()?),
        total_tokens: Set(usage.total_tokens.map(integer).transpose()?),
        cached_input_tokens: Set(usage.cached_input_tokens.map(integer).transpose()?),
        reasoning_output_tokens: Set(usage.reasoning_output_tokens.map(integer).transpose()?),
        account_id: Set(event.context.account_id),
        group_id: Set(event.context.group_id),
        persona_id: Set(event.context.persona_id),
        quota_counted: Set(event.context.quota_counted),
    };
    ai_usage_events::Entity::insert(row)
        .on_conflict(
            OnConflict::column(ai_usage_events::Column::RequestId)
                .do_nothing()
                .to_owned(),
        )
        .try_insert()
        .exec(conn)
        .await?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageCounts {
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub cancelled: u64,
    pub known_usage_requests: u64,
    pub unknown_usage_requests: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    /// 仅统计同时上报了输入与缓存输入的请求，作为缓存命中率的同口径分母。
    pub cached_input_eligible_tokens: Option<u64>,
    /// 同口径下按单次请求截断至不超过 `input_tokens` 的缓存命中输入，作为缓存命中率分子。
    pub cached_input_matched_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
    pub input_reported_requests: u64,
    pub output_reported_requests: u64,
    pub total_reported_requests: u64,
    pub cached_input_reported_requests: u64,
    /// `cached_input_tokens > 0` 的请求次数，用于区分“上报了 0”和“真实命中”。
    pub cache_hit_requests: u64,
    pub reasoning_output_reported_requests: u64,
}
#[derive(Clone, Debug, Serialize)]
pub struct DailyUsage {
    pub date: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
}
#[derive(Clone, Debug, Serialize)]
pub struct ModelUsage {
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[serde(default)]
    pub model_id: Option<i64>,
    pub model: String,
    pub name: String,
    pub provider: String,
    pub operation: String,
    pub source: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
}
#[derive(Clone, Debug, Serialize)]
pub struct SubjectUsage {
    pub subject_type: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub subject_id: i64,
    pub label: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
}
#[derive(Clone, Debug, Serialize)]
pub struct UsageSummary {
    pub days: u32,
    pub from: String,
    pub to: String,
    pub totals: UsageCounts,
    pub daily: Vec<DailyUsage>,
    pub models: Vec<ModelUsage>,
    pub top_groups: Vec<SubjectUsage>,
    pub top_accounts: Vec<SubjectUsage>,
    pub unrecorded_requests: u64,
}
fn parsed(row: &QueryResult, field: &str) -> Result<u64> {
    let value: String = row.try_get("", field)?;
    value
        .parse()
        .map_err(|_| NuonoError::DatabaseQuery("AI 用量聚合超过计数范围".into()))
}
fn optional(row: &QueryResult, field: &str) -> Result<Option<u64>> {
    let value: Option<String> = row.try_get("", field)?;
    value
        .map(|v| {
            v.parse()
                .map_err(|_| NuonoError::DatabaseQuery("AI 用量聚合超过计数范围".into()))
        })
        .transpose()
}
fn counts(row: &QueryResult) -> Result<UsageCounts> {
    Ok(UsageCounts {
        requests: parsed(row, "requests")?,
        successes: parsed(row, "successes")?,
        failures: parsed(row, "failures")?,
        cancelled: parsed(row, "cancelled")?,
        known_usage_requests: parsed(row, "known_usage_requests")?,
        unknown_usage_requests: parsed(row, "unknown_usage_requests")?,
        input_tokens: optional(row, "input_tokens")?,
        output_tokens: optional(row, "output_tokens")?,
        total_tokens: optional(row, "total_tokens")?,
        cached_input_tokens: optional(row, "cached_input_tokens")?,
        cached_input_eligible_tokens: optional(row, "cached_input_eligible_tokens")?,
        cached_input_matched_tokens: optional(row, "cached_input_matched_tokens")?,
        reasoning_output_tokens: optional(row, "reasoning_output_tokens")?,
        input_reported_requests: parsed(row, "input_reported_requests")?,
        output_reported_requests: parsed(row, "output_reported_requests")?,
        total_reported_requests: parsed(row, "total_reported_requests")?,
        cached_input_reported_requests: parsed(row, "cached_input_reported_requests")?,
        cache_hit_requests: parsed(row, "cache_hit_requests")?,
        reasoning_output_reported_requests: parsed(row, "reasoning_output_reported_requests")?,
    })
}
fn aggregate_columns(alias: &str) -> String {
    let any = TOKEN_FIELDS
        .iter()
        .map(|field| format!("{alias}{field}_tokens IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut columns = vec!["CAST(COUNT(*) AS TEXT) AS requests".into()];
    for (name, predicate) in [
        ("successes", format!("{alias}outcome='succeeded'")),
        ("failures", format!("{alias}outcome='failed'")),
        ("cancelled", format!("{alias}outcome='cancelled'")),
        ("known_usage_requests", format!("({any})")),
        ("unknown_usage_requests", format!("NOT ({any})")),
    ] {
        columns.push(format!(
            "CAST(COALESCE(SUM(CASE WHEN {predicate} THEN 1 ELSE 0 END),0) AS TEXT) AS {name}"
        ));
    }
    for field in TOKEN_FIELDS {
        columns.push(format!(
            "CAST(SUM({alias}{field}_tokens) AS TEXT) AS {field}_tokens"
        ));
        columns.push(format!(
            "CAST(COUNT({alias}{field}_tokens) AS TEXT) AS {field}_reported_requests"
        ));
    }
    columns.push(format!(
        "CAST(SUM(CASE WHEN {alias}input_tokens IS NOT NULL AND {alias}cached_input_tokens IS NOT NULL THEN {alias}input_tokens END) AS TEXT) AS cached_input_eligible_tokens"
    ));
    columns.push(format!(
        "CAST(SUM(CASE WHEN {alias}input_tokens IS NOT NULL AND {alias}cached_input_tokens IS NOT NULL THEN (CASE WHEN {alias}cached_input_tokens > {alias}input_tokens THEN {alias}input_tokens ELSE {alias}cached_input_tokens END) END) AS TEXT) AS cached_input_matched_tokens"
    ));
    columns.push(format!(
        "CAST(COALESCE(SUM(CASE WHEN {alias}cached_input_tokens > 0 THEN 1 ELSE 0 END), 0) AS TEXT) AS cache_hit_requests"
    ));
    columns.join(", ")
}
fn aggregate_sql(group: &str) -> String {
    let columns = aggregate_columns("");
    let prefix = if group.is_empty() {
        String::new()
    } else {
        format!("{group}, ")
    };
    let suffix = if group.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {group}")
    };
    format!(
        "SELECT {prefix}{columns} FROM nuono_ai_usage_events WHERE started_at_ms >= $1 AND started_at_ms <= $2{suffix}"
    )
}
impl Database {
    pub fn ai_usage_observer(&self) -> Arc<dyn UsageObserver> {
        self.ai_usage.clone()
    }
    pub async fn flush_ai_usage(&self) -> Result<()> {
        self.ai_usage.flush().await
    }
    pub async fn ai_usage_summary(&self, days: u32) -> Result<UsageSummary> {
        self.ai_usage_summary_at(days, Utc::now()).await
    }
    pub async fn ai_usage_summary_at(&self, days: u32, now: DateTime<Utc>) -> Result<UsageSummary> {
        if !matches!(days, 7 | 30 | 90) {
            return Err(NuonoError::Validation("统计天数只支持 7、30 或 90".into()));
        }
        self.flush_ai_usage().await?;
        let from = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            - Duration::days(i64::from(days) - 1);
        if !self.is_ai_module_installed().await? {
            let daily = (0..days)
                .map(|day| DailyUsage {
                    date: (from + Duration::days(i64::from(day)))
                        .format("%Y-%m-%d")
                        .to_string(),
                    counts: UsageCounts::default(),
                })
                .collect();
            return Ok(UsageSummary {
                days,
                from: from.format("%Y-%m-%d").to_string(),
                to: now.format("%Y-%m-%d").to_string(),
                totals: UsageCounts::default(),
                daily,
                models: Vec::new(),
                top_groups: Vec::new(),
                top_accounts: Vec::new(),
                unrecorded_requests: self.ai_usage.lost.load(Ordering::Relaxed),
            });
        }
        let tx = if self.backend() == DbBackend::Postgres {
            self.orm()
                .begin_with_config(
                    Some(IsolationLevel::RepeatableRead),
                    Some(AccessMode::ReadOnly),
                )
                .await?
        } else {
            self.orm().begin().await?
        };
        if self.backend() == DbBackend::Postgres {
            tx.execute_unprepared("SET LOCAL statement_timeout = '10s'")
                .await?;
        }
        let values = vec![
            from.timestamp_millis().into(),
            now.timestamp_millis().into(),
        ];
        let all = tx
            .query_one_raw(Statement::from_sql_and_values(
                self.backend(),
                aggregate_sql(""),
                values.clone(),
            ))
            .await?
            .ok_or_else(|| NuonoError::DatabaseQuery("AI 用量汇总缺失".into()))?;
        let totals = counts(&all)?;
        let mut daily = BTreeMap::new();
        for day in 0..days {
            daily.insert(
                (from + Duration::days(i64::from(day)))
                    .format("%Y-%m-%d")
                    .to_string(),
                UsageCounts::default(),
            );
        }
        for row in tx
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                aggregate_sql("day"),
                values.clone(),
            ))
            .await?
        {
            daily.insert(row.try_get("", "day")?, counts(&row)?);
        }
        let mut models = Vec::new();
        let rows = tx
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                format!(
                    "{} LIMIT 2001",
                    aggregate_sql("model_id, model, name, provider, operation, source")
                ),
                values.clone(),
            ))
            .await?;
        if rows.len() > 2000 {
            return Err(NuonoError::Validation(
                "当前范围的模型用量分组超过 2000 项，请缩短统计范围后重试".into(),
            ));
        }
        for row in rows {
            models.push(ModelUsage {
                model_id: row.try_get("", "model_id")?,
                model: row.try_get("", "model")?,
                name: row.try_get("", "name")?,
                provider: row.try_get("", "provider")?,
                operation: row.try_get("", "operation")?,
                source: row.try_get("", "source")?,
                counts: counts(&row)?,
            });
        }
        models.sort_by(|a, b| {
            b.counts
                .requests
                .cmp(&a.counts.requests)
                .then(a.model.cmp(&b.model))
                .then(a.source.cmp(&b.source))
                .then(a.operation.cmp(&b.operation))
        });

        let group_sql = format!(
            "SELECT e.group_id AS subject_id, \
                    COALESCE(NULLIF(g.display_name, ''), NULLIF(g.native_group_id, ''), CAST(e.group_id AS TEXT)) AS label, \
                    {} \
             FROM nuono_ai_usage_events e \
             LEFT JOIN nuono_groups g ON g.id = e.group_id \
             WHERE e.started_at_ms >= $1 AND e.started_at_ms <= $2 AND e.group_id IS NOT NULL \
             GROUP BY e.group_id, g.display_name, g.native_group_id \
             ORDER BY COALESCE(SUM(COALESCE(e.total_tokens, COALESCE(e.input_tokens, 0) + COALESCE(e.output_tokens, 0))), 0) DESC, COUNT(*) DESC \
             LIMIT 20",
            aggregate_columns("e.")
        );
        let mut top_groups = Vec::new();
        for row in tx
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                group_sql,
                values.clone(),
            ))
            .await?
        {
            top_groups.push(SubjectUsage {
                subject_type: SUBJECT_GROUP.into(),
                subject_id: row.try_get("", "subject_id")?,
                label: row.try_get("", "label")?,
                counts: counts(&row)?,
            });
        }

        let account_sql = format!(
            "SELECT e.account_id AS subject_id, \
                    COALESCE(NULLIF(u.username, ''), CAST(e.account_id AS TEXT)) AS label, \
                    {} \
             FROM nuono_ai_usage_events e \
             LEFT JOIN nuono_users u ON u.id = e.account_id \
             WHERE e.started_at_ms >= $1 AND e.started_at_ms <= $2 AND e.account_id IS NOT NULL \
             GROUP BY e.account_id, u.username \
             ORDER BY COALESCE(SUM(COALESCE(e.total_tokens, COALESCE(e.input_tokens, 0) + COALESCE(e.output_tokens, 0))), 0) DESC, COUNT(*) DESC \
             LIMIT 20",
            aggregate_columns("e.")
        );
        let mut top_accounts = Vec::new();
        for row in tx
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                account_sql,
                values,
            ))
            .await?
        {
            top_accounts.push(SubjectUsage {
                subject_type: SUBJECT_USER.into(),
                subject_id: row.try_get("", "subject_id")?,
                label: row.try_get("", "label")?,
                counts: counts(&row)?,
            });
        }

        tx.commit().await?;
        Ok(UsageSummary {
            days,
            from: crate::clock::format_wire_ts(from),
            to: crate::clock::format_wire_ts(now),
            totals,
            daily: daily
                .into_iter()
                .map(|(date, counts)| DailyUsage { date, counts })
                .collect(),
            models,
            top_groups,
            top_accounts,
            unrecorded_requests: self.ai_usage.lost.load(Ordering::Relaxed),
        })
    }

    /// 按自然时区边界聚合总览 Token 趋势与窗口内各模型消耗（与消息趋势共用同一时间桶口径）。
    pub async fn ai_token_trend(
        &self,
        range: crate::statistics::MessageTrendRange,
        tz_offset_minutes: i32,
    ) -> Result<crate::statistics::TokenTrendReport> {
        self.ai_token_trend_at(range, tz_offset_minutes, *crate::clock::db_now())
            .await
    }

    pub(crate) async fn ai_token_trend_at(
        &self,
        range: crate::statistics::MessageTrendRange,
        tz_offset_minutes: i32,
        now_utc: DateTime<Utc>,
    ) -> Result<crate::statistics::TokenTrendReport> {
        let (start_ms, end_ms, step_ms, labels) =
            crate::db::trend_time_buckets(range, tz_offset_minutes, now_utc)?;
        self.flush_ai_usage().await?;
        if !self.is_ai_module_installed().await? {
            return Ok(crate::statistics::TokenTrendReport {
                items: labels
                    .into_iter()
                    .map(|time| crate::statistics::TokenTrend {
                        time,
                        input_tokens: 0,
                        output_tokens: 0,
                        total_tokens: 0,
                        requests: 0,
                        cached_input_eligible_tokens: 0,
                        cached_input_matched_tokens: 0,
                    })
                    .collect(),
                models: Vec::new(),
            });
        }
        let (sql, model_sql) = match self.backend() {
            DbBackend::Postgres => (
                "SELECT ((started_at_ms - $1) / $3)::BIGINT AS bucket, \
                        CAST(COALESCE(SUM(COALESCE(input_tokens, 0)), 0) AS TEXT) AS input_tokens, \
                        CAST(COALESCE(SUM(COALESCE(output_tokens, 0)), 0) AS TEXT) AS output_tokens, \
                        CAST(COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) AS TEXT) AS total_tokens, \
                        CAST(COUNT(*) AS TEXT) AS requests, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN input_tokens ELSE 0 END), 0) AS TEXT) AS cached_input_eligible_tokens, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN (CASE WHEN cached_input_tokens > input_tokens THEN input_tokens ELSE cached_input_tokens END) ELSE 0 END), 0) AS TEXT) AS cached_input_matched_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE started_at_ms >= $1 AND started_at_ms < $2 \
                 GROUP BY bucket ORDER BY bucket ASC",
                "SELECT model, provider, COALESCE(MAX(NULLIF(name, '')), '') AS name, \
                        CAST(COALESCE(SUM(COALESCE(input_tokens, 0)), 0) AS TEXT) AS input_tokens, \
                        CAST(COALESCE(SUM(COALESCE(output_tokens, 0)), 0) AS TEXT) AS output_tokens, \
                        CAST(COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) AS TEXT) AS total_tokens, \
                        CAST(COUNT(*) AS TEXT) AS requests, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN input_tokens ELSE 0 END), 0) AS TEXT) AS cached_input_eligible_tokens, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN (CASE WHEN cached_input_tokens > input_tokens THEN input_tokens ELSE cached_input_tokens END) ELSE 0 END), 0) AS TEXT) AS cached_input_matched_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE started_at_ms >= $1 AND started_at_ms < $2 \
                 GROUP BY model, provider \
                 ORDER BY COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) DESC, COUNT(*) DESC, model ASC \
                 LIMIT 50",
            ),
            DbBackend::Sqlite => (
                "SELECT CAST(((started_at_ms - ?1) / ?3) AS INTEGER) AS bucket, \
                        CAST(COALESCE(SUM(COALESCE(input_tokens, 0)), 0) AS TEXT) AS input_tokens, \
                        CAST(COALESCE(SUM(COALESCE(output_tokens, 0)), 0) AS TEXT) AS output_tokens, \
                        CAST(COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) AS TEXT) AS total_tokens, \
                        CAST(COUNT(*) AS TEXT) AS requests, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN input_tokens ELSE 0 END), 0) AS TEXT) AS cached_input_eligible_tokens, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN (CASE WHEN cached_input_tokens > input_tokens THEN input_tokens ELSE cached_input_tokens END) ELSE 0 END), 0) AS TEXT) AS cached_input_matched_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE started_at_ms >= ?1 AND started_at_ms < ?2 \
                 GROUP BY bucket ORDER BY bucket ASC",
                "SELECT model, provider, COALESCE(MAX(NULLIF(name, '')), '') AS name, \
                        CAST(COALESCE(SUM(COALESCE(input_tokens, 0)), 0) AS TEXT) AS input_tokens, \
                        CAST(COALESCE(SUM(COALESCE(output_tokens, 0)), 0) AS TEXT) AS output_tokens, \
                        CAST(COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) AS TEXT) AS total_tokens, \
                        CAST(COUNT(*) AS TEXT) AS requests, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN input_tokens ELSE 0 END), 0) AS TEXT) AS cached_input_eligible_tokens, \
                        CAST(COALESCE(SUM(CASE WHEN input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL THEN (CASE WHEN cached_input_tokens > input_tokens THEN input_tokens ELSE cached_input_tokens END) ELSE 0 END), 0) AS TEXT) AS cached_input_matched_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE started_at_ms >= ?1 AND started_at_ms < ?2 \
                 GROUP BY model, provider \
                 ORDER BY COALESCE(SUM(COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))), 0) DESC, COUNT(*) DESC, model ASC \
                 LIMIT 50",
            ),
            other => {
                return Err(NuonoError::NotImplemented(format!(
                    "Token 趋势不支持后端 {other:?}"
                )));
            }
        };
        let rows = self
            .orm()
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                sql,
                [start_ms.into(), end_ms.into(), step_ms.into()],
            ))
            .await?;
        let mut buckets = vec![(0_i64, 0_i64, 0_i64, 0_i64, 0_i64, 0_i64); labels.len()];
        for row in rows {
            let bucket: i64 = row.try_get("", "bucket")?;
            let input_tokens = i64::try_from(parsed(&row, "input_tokens")?).unwrap_or(i64::MAX);
            let output_tokens = i64::try_from(parsed(&row, "output_tokens")?).unwrap_or(i64::MAX);
            let total_tokens = i64::try_from(parsed(&row, "total_tokens")?).unwrap_or(i64::MAX);
            let requests = i64::try_from(parsed(&row, "requests")?).unwrap_or(i64::MAX);
            let cached_input_eligible_tokens =
                i64::try_from(parsed(&row, "cached_input_eligible_tokens")?).unwrap_or(i64::MAX);
            let cached_input_matched_tokens =
                i64::try_from(parsed(&row, "cached_input_matched_tokens")?).unwrap_or(i64::MAX);
            if let Ok(index) = usize::try_from(bucket)
                && let Some(slot) = buckets.get_mut(index)
            {
                *slot = (
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    requests,
                    cached_input_eligible_tokens,
                    cached_input_matched_tokens,
                );
            }
        }
        let items = labels
            .into_iter()
            .zip(buckets)
            .map(
                |(
                    time,
                    (
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        requests,
                        cached_input_eligible_tokens,
                        cached_input_matched_tokens,
                    ),
                )| {
                    crate::statistics::TokenTrend {
                        time,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        requests,
                        cached_input_eligible_tokens,
                        cached_input_matched_tokens,
                    }
                },
            )
            .collect();

        let model_rows = self
            .orm()
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                model_sql,
                [start_ms.into(), end_ms.into()],
            ))
            .await?;
        let mut models = Vec::with_capacity(model_rows.len());
        for row in model_rows {
            models.push(crate::statistics::TokenTrendModel {
                model: row.try_get("", "model")?,
                name: row.try_get("", "name")?,
                provider: row.try_get("", "provider")?,
                input_tokens: i64::try_from(parsed(&row, "input_tokens")?).unwrap_or(i64::MAX),
                output_tokens: i64::try_from(parsed(&row, "output_tokens")?).unwrap_or(i64::MAX),
                total_tokens: i64::try_from(parsed(&row, "total_tokens")?).unwrap_or(i64::MAX),
                requests: i64::try_from(parsed(&row, "requests")?).unwrap_or(i64::MAX),
                cached_input_eligible_tokens: i64::try_from(parsed(
                    &row,
                    "cached_input_eligible_tokens",
                )?)
                .unwrap_or(i64::MAX),
                cached_input_matched_tokens: i64::try_from(parsed(
                    &row,
                    "cached_input_matched_tokens",
                )?)
                .unwrap_or(i64::MAX),
            });
        }
        Ok(crate::statistics::TokenTrendReport { items, models })
    }

    /// 按指定功能键读取生效的 AI 周期配额上限（多条有效权益按「取最高值」合并，确保较高限额生效）。
    async fn get_ai_quota_limits_by_feature(
        &self,
        subject_type: &str,
        subject_id: i64,
        feature_key: &str,
    ) -> Result<AiTokenQuotaLimits> {
        if subject_id <= 0 {
            return Ok(AiTokenQuotaLimits::default());
        }
        let now_ms = crate::clock::db_now().timestamp_millis();
        let rows = entitlements::Entity::find()
            .filter(entitlements::Column::SubjectType.eq(subject_type))
            .filter(entitlements::Column::SubjectId.eq(subject_id))
            .filter(entitlements::Column::FeatureKey.eq(feature_key))
            .filter(entitlements::Column::Status.eq(STATUS_ACTIVE))
            .all(self.orm())
            .await?;
        let mut active_limits = Vec::new();
        for row in rows {
            if row.starts_at_ms <= now_ms
                && row.expires_at_ms.is_none_or(|expires| expires > now_ms)
            {
                let parsed = serde_json::from_str::<AiTokenQuotaLimits>(&row.limits_json)
                    .map_err(|_| NuonoError::DatabaseQuery("Token 配额配置格式异常".into()))?;
                if !parsed.is_empty() {
                    active_limits.push(parsed);
                }
            }
        }
        if active_limits.is_empty() {
            return Ok(AiTokenQuotaLimits::default());
        }
        Ok(AiTokenQuotaLimits::merge_highest(&active_limits))
    }

    /// 读取群组或个人当前生效的 AI 周期配额上限。
    pub async fn get_ai_token_quota_limits(
        &self,
        subject_type: &str,
        subject_id: i64,
    ) -> Result<AiTokenQuotaLimits> {
        self.get_ai_quota_limits_by_feature(subject_type, subject_id, FEATURE_AI_TOKEN_QUOTA)
            .await
    }

    /// 查询群组或个人在当前「分钟 / 自定义滚动窗口 / 小时 / 日 / 月」内已计入配额的 Token 与次数消耗。
    pub async fn ai_token_quota_usage_at(
        &self,
        subject_type: &str,
        subject_id: i64,
        tz_offset_minutes: i32,
        now_utc: DateTime<Utc>,
        window_secs: Option<u64>,
    ) -> Result<AiTokenQuotaUsage> {
        if subject_id <= 0 {
            return Ok(AiTokenQuotaUsage::default());
        }
        self.flush_ai_usage().await?;
        if !self.is_ai_module_installed().await? {
            return Ok(AiTokenQuotaUsage::default());
        }
        let (minute_start, hour_start, day_start, month_start) =
            quota_window_starts(tz_offset_minutes, now_utc)?;
        let now_ms = now_utc.timestamp_millis();
        let window_start = window_secs
            .filter(|secs| *secs > 0)
            .map(|secs| now_ms.saturating_sub((secs as i64).saturating_mul(1000)))
            .unwrap_or(i64::MAX);
        let min_start = month_start.min(window_start);
        let subject_col = match subject_type {
            SUBJECT_GROUP => "group_id",
            SUBJECT_USER => "account_id",
            _ => {
                return Err(NuonoError::Validation(
                    "配额主体类型仅支持 group 或 user".into(),
                ));
            }
        };
        let token_expr =
            "COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))";
        let sql = match self.backend() {
            DbBackend::Postgres => format!(
                "SELECT \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $2 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS minute_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $3 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS hour_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $4 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS day_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $5 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS month_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $6 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS window_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $2 THEN 1 ELSE 0 END), 0) AS TEXT) AS minute_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $3 THEN 1 ELSE 0 END), 0) AS TEXT) AS hour_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $4 THEN 1 ELSE 0 END), 0) AS TEXT) AS day_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $5 THEN 1 ELSE 0 END), 0) AS TEXT) AS month_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $6 THEN 1 ELSE 0 END), 0) AS TEXT) AS window_requests \
                 FROM nuono_ai_usage_events \
                 WHERE {subject_col} = $1 AND quota_counted = TRUE AND started_at_ms >= $7"
            ),
            DbBackend::Sqlite => format!(
                "SELECT \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?2 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS minute_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?3 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS hour_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?4 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS day_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?5 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS month_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?6 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS window_tokens, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?2 THEN 1 ELSE 0 END), 0) AS TEXT) AS minute_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?3 THEN 1 ELSE 0 END), 0) AS TEXT) AS hour_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?4 THEN 1 ELSE 0 END), 0) AS TEXT) AS day_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?5 THEN 1 ELSE 0 END), 0) AS TEXT) AS month_requests, \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?6 THEN 1 ELSE 0 END), 0) AS TEXT) AS window_requests \
                 FROM nuono_ai_usage_events \
                 WHERE {subject_col} = ?1 AND quota_counted = 1 AND started_at_ms >= ?7"
            ),
            other => {
                return Err(NuonoError::NotImplemented(format!(
                    "Token 配额查询不支持后端 {other:?}"
                )));
            }
        };
        let row = self
            .orm()
            .query_one_raw(Statement::from_sql_and_values(
                self.backend(),
                sql,
                [
                    subject_id.into(),
                    minute_start.into(),
                    hour_start.into(),
                    day_start.into(),
                    month_start.into(),
                    window_start.into(),
                    min_start.into(),
                ],
            ))
            .await?
            .ok_or_else(|| NuonoError::DatabaseQuery("Token 配额统计缺失".into()))?;
        Ok(AiTokenQuotaUsage {
            minute_tokens: parsed(&row, "minute_tokens")?,
            hour_tokens: parsed(&row, "hour_tokens")?,
            day_tokens: parsed(&row, "day_tokens")?,
            month_tokens: parsed(&row, "month_tokens")?,
            minute_requests: parsed(&row, "minute_requests")?,
            hour_requests: parsed(&row, "hour_requests")?,
            day_requests: parsed(&row, "day_requests")?,
            month_requests: parsed(&row, "month_requests")?,
            window_tokens: parsed(&row, "window_tokens")?,
            window_requests: parsed(&row, "window_requests")?,
        })
    }

    /// 获取群组或个人当前的 Token 配额配置与实测消耗快照。
    pub async fn get_ai_token_quota(
        &self,
        subject_type: &str,
        subject_id: i64,
        tz_offset_minutes: i32,
    ) -> Result<AiTokenQuotaSnapshot> {
        let limits = self
            .get_ai_token_quota_limits(subject_type, subject_id)
            .await?;
        let effective_window_secs = if limits.window_secs.is_some() {
            limits.window_secs
        } else if limits.is_empty() {
            match subject_type {
                SUBJECT_GROUP => self.get_default_group_ai_quota_limits().await?.window_secs,
                SUBJECT_USER => self.get_default_user_ai_quota_limits().await?.window_secs,
                _ => None,
            }
        } else {
            None
        };
        let usage = self
            .ai_token_quota_usage_at(
                subject_type,
                subject_id,
                tz_offset_minutes,
                *crate::clock::db_now(),
                effective_window_secs,
            )
            .await?;
        Ok(AiTokenQuotaSnapshot { limits, usage })
    }

    /// 保存或清空群组/个人的手动 Token 配额（全部留空时自动撤销配额限制）。
    pub async fn set_ai_token_quota(
        &self,
        subject_type: &str,
        subject_id: i64,
        limits: &AiTokenQuotaLimits,
        tz_offset_minutes: i32,
    ) -> Result<AiTokenQuotaSnapshot> {
        limits.validate()?;
        if limits.is_empty() {
            let _ = self
                .revoke_entitlement(
                    subject_type,
                    subject_id,
                    FEATURE_AI_TOKEN_QUOTA,
                    SOURCE_MANUAL,
                )
                .await?;
        } else {
            let limits_json = serde_json::to_string(limits)
                .map_err(|_| NuonoError::Validation("Token 配额序列化失败".into()))?;
            let now_ms = crate::clock::db_now().timestamp_millis();
            self.upsert_entitlement(&EntitlementUpsert {
                subject_type: subject_type.to_owned(),
                subject_id,
                feature_key: FEATURE_AI_TOKEN_QUOTA.to_owned(),
                source: SOURCE_MANUAL.to_owned(),
                source_ref: None,
                starts_at_ms: now_ms,
                expires_at_ms: None,
                limits_json,
            })
            .await?;
        }
        self.get_ai_token_quota(subject_type, subject_id, tz_offset_minutes)
            .await
    }

    /// 读取全站默认用户 AI 周期配额上限（未单独配置个人配额的账号自动继承）。
    pub async fn get_default_user_ai_quota_limits(&self) -> Result<AiTokenQuotaLimits> {
        self.get_ai_quota_limits_by_feature(
            SUBJECT_USER,
            DEFAULT_USER_QUOTA_SUBJECT_ID,
            FEATURE_AI_DEFAULT_USER_QUOTA,
        )
        .await
    }

    /// 保存或清空全站默认用户 AI 周期配额（全部留空时撤销默认限制）。
    pub async fn set_default_user_ai_quota(
        &self,
        limits: &AiTokenQuotaLimits,
    ) -> Result<AiTokenQuotaLimits> {
        limits.validate()?;
        if limits.is_empty() {
            let _ = self
                .revoke_entitlement(
                    SUBJECT_USER,
                    DEFAULT_USER_QUOTA_SUBJECT_ID,
                    FEATURE_AI_DEFAULT_USER_QUOTA,
                    SOURCE_MANUAL,
                )
                .await?;
        } else {
            let limits_json = serde_json::to_string(limits)
                .map_err(|_| NuonoError::Validation("默认用户配额序列化失败".into()))?;
            let now_ms = crate::clock::db_now().timestamp_millis();
            self.upsert_entitlement(&EntitlementUpsert {
                subject_type: SUBJECT_USER.to_owned(),
                subject_id: DEFAULT_USER_QUOTA_SUBJECT_ID,
                feature_key: FEATURE_AI_DEFAULT_USER_QUOTA.to_owned(),
                source: SOURCE_MANUAL.to_owned(),
                source_ref: None,
                starts_at_ms: now_ms,
                expires_at_ms: None,
                limits_json,
            })
            .await?;
        }
        self.get_default_user_ai_quota_limits().await
    }

    /// 读取全站默认群组 AI 周期配额上限（未单独配置单群配额的群组自动继承）。
    pub async fn get_default_group_ai_quota_limits(&self) -> Result<AiTokenQuotaLimits> {
        self.get_ai_quota_limits_by_feature(
            SUBJECT_GROUP,
            DEFAULT_GROUP_QUOTA_SUBJECT_ID,
            FEATURE_AI_DEFAULT_GROUP_QUOTA,
        )
        .await
    }

    /// 保存或清空全站默认群组 AI 周期配额（全部留空时撤销默认限制）。
    pub async fn set_default_group_ai_quota(
        &self,
        limits: &AiTokenQuotaLimits,
    ) -> Result<AiTokenQuotaLimits> {
        limits.validate()?;
        if limits.is_empty() {
            let _ = self
                .revoke_entitlement(
                    SUBJECT_GROUP,
                    DEFAULT_GROUP_QUOTA_SUBJECT_ID,
                    FEATURE_AI_DEFAULT_GROUP_QUOTA,
                    SOURCE_MANUAL,
                )
                .await?;
        } else {
            let limits_json = serde_json::to_string(limits)
                .map_err(|_| NuonoError::Validation("默认群组配额序列化失败".into()))?;
            let now_ms = crate::clock::db_now().timestamp_millis();
            self.upsert_entitlement(&EntitlementUpsert {
                subject_type: SUBJECT_GROUP.to_owned(),
                subject_id: DEFAULT_GROUP_QUOTA_SUBJECT_ID,
                feature_key: FEATURE_AI_DEFAULT_GROUP_QUOTA.to_owned(),
                source: SOURCE_MANUAL.to_owned(),
                source_ref: None,
                starts_at_ms: now_ms,
                expires_at_ms: None,
                limits_json,
            })
            .await?;
        }
        self.get_default_group_ai_quota_limits().await
    }

    /// 独立校验群组与个人 AI 周期配额（覆盖 Token、对话次数与自定义滚动窗口）；未单独设限时自动继承全站默认额度。
    pub async fn check_ai_token_quota(
        &self,
        account_id: Option<i64>,
        group_id: Option<i64>,
    ) -> Result<Option<AiTokenQuotaExceeded>> {
        let tz_offset = chrono::Local::now().offset().local_minus_utc() / 60;
        self.check_ai_token_quota_at(account_id, group_id, tz_offset, *crate::clock::db_now())
            .await
    }

    pub(crate) async fn check_ai_token_quota_at(
        &self,
        account_id: Option<i64>,
        group_id: Option<i64>,
        tz_offset_minutes: i32,
        now_utc: DateTime<Utc>,
    ) -> Result<Option<AiTokenQuotaExceeded>> {
        // 先校验群额度（未设限时回退全站默认群组额度），再校验个人额度（未设限时回退全站默认用户额度），任一超限即拦截。
        if let Some(id) = group_id.filter(|id| *id > 0) {
            let mut limits = self.get_ai_token_quota_limits(SUBJECT_GROUP, id).await?;
            if limits.is_empty() {
                limits = self.get_default_group_ai_quota_limits().await?;
            }
            if !limits.is_empty() {
                let usage = self
                    .ai_token_quota_usage_at(
                        SUBJECT_GROUP,
                        id,
                        tz_offset_minutes,
                        now_utc,
                        limits.window_secs,
                    )
                    .await?;
                if let Some(exceeded) = limits.first_exceeded(SUBJECT_GROUP, id, &usage) {
                    return Ok(Some(exceeded));
                }
            }
        }
        if let Some(id) = account_id.filter(|id| *id > 0) {
            let mut limits = self.get_ai_token_quota_limits(SUBJECT_USER, id).await?;
            if limits.is_empty() {
                limits = self.get_default_user_ai_quota_limits().await?;
            }
            if !limits.is_empty() {
                let usage = self
                    .ai_token_quota_usage_at(
                        SUBJECT_USER,
                        id,
                        tz_offset_minutes,
                        now_utc,
                        limits.window_secs,
                    )
                    .await?;
                if let Some(exceeded) = limits.first_exceeded(SUBJECT_USER, id, &usage) {
                    return Ok(Some(exceeded));
                }
            }
        }
        Ok(None)
    }

    /// 查询单个角色在当前自然日与自然月内已计入配额的 Token 消耗。
    pub async fn persona_token_quota_usage_at(
        &self,
        persona_id: &str,
        tz_offset_minutes: i32,
        now_utc: DateTime<Utc>,
    ) -> Result<nuono_app::persona::PersonaQuotaUsage> {
        if persona_id.trim().is_empty() {
            return Ok(nuono_app::persona::PersonaQuotaUsage::default());
        }
        self.flush_ai_usage().await?;
        if !self.is_ai_module_installed().await? {
            return Ok(nuono_app::persona::PersonaQuotaUsage::default());
        }
        let (_, _, day_start, month_start) = quota_window_starts(tz_offset_minutes, now_utc)?;
        let token_expr =
            "COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0))";
        let sql = match self.backend() {
            DbBackend::Postgres => format!(
                "SELECT \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= $2 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS day_tokens, \
                    CAST(COALESCE(SUM({token_expr}), 0) AS TEXT) AS month_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE persona_id = $1 AND quota_counted = TRUE AND started_at_ms >= $3"
            ),
            DbBackend::Sqlite => format!(
                "SELECT \
                    CAST(COALESCE(SUM(CASE WHEN started_at_ms >= ?2 THEN {token_expr} ELSE 0 END), 0) AS TEXT) AS day_tokens, \
                    CAST(COALESCE(SUM({token_expr}), 0) AS TEXT) AS month_tokens \
                 FROM nuono_ai_usage_events \
                 WHERE persona_id = ?1 AND quota_counted = 1 AND started_at_ms >= ?3"
            ),
            other => {
                return Err(NuonoError::NotImplemented(format!(
                    "角色 Token 配额查询不支持后端 {other:?}"
                )));
            }
        };
        let row = self
            .orm()
            .query_one_raw(Statement::from_sql_and_values(
                self.backend(),
                sql,
                [persona_id.into(), day_start.into(), month_start.into()],
            ))
            .await?
            .ok_or_else(|| NuonoError::DatabaseQuery("角色 Token 配额统计缺失".into()))?;
        Ok(nuono_app::persona::PersonaQuotaUsage {
            day_tokens: parsed(&row, "day_tokens")?,
            month_tokens: parsed(&row, "month_tokens")?,
        })
    }

    /// 按服务器本地时区查询角色当前自然日/自然月已消耗 Token。
    pub async fn persona_token_quota_usage(
        &self,
        persona_id: &str,
    ) -> Result<nuono_app::persona::PersonaQuotaUsage> {
        let tz_offset = chrono::Local::now().offset().local_minus_utc() / 60;
        self.persona_token_quota_usage_at(persona_id, tz_offset, *crate::clock::db_now())
            .await
    }

    /// 校验角色卡每日与每月 Token 周期配额；未配置配额时跳过统计查询。
    pub async fn check_persona_token_quota(
        &self,
        persona_id: &str,
        persona_name: &str,
        day_limit: Option<u64>,
        month_limit: Option<u64>,
    ) -> Result<Option<nuono_app::persona::PersonaTokenQuotaExceeded>> {
        if day_limit.is_none() && month_limit.is_none() {
            return Ok(None);
        }
        let usage = self.persona_token_quota_usage(persona_id).await?;
        if let Some(limit) = day_limit
            && usage.day_tokens >= limit
        {
            return Ok(Some(nuono_app::persona::PersonaTokenQuotaExceeded {
                persona_id: persona_id.to_owned(),
                persona_name: persona_name.to_owned(),
                period: nuono_app::entitlement::AiTokenQuotaPeriod::Day,
                used: usage.day_tokens,
                limit,
            }));
        }
        if let Some(limit) = month_limit
            && usage.month_tokens >= limit
        {
            return Ok(Some(nuono_app::persona::PersonaTokenQuotaExceeded {
                persona_id: persona_id.to_owned(),
                persona_name: persona_name.to_owned(),
                period: nuono_app::entitlement::AiTokenQuotaPeriod::Month,
                used: usage.month_tokens,
                limit,
            }));
        }
        Ok(None)
    }
}

fn quota_window_starts(
    tz_offset_minutes: i32,
    now_utc: DateTime<Utc>,
) -> Result<(i64, i64, i64, i64)> {
    let clamped = tz_offset_minutes.clamp(-720, 840);
    let offset = FixedOffset::east_opt(clamped * 60)
        .ok_or_else(|| NuonoError::Validation("时区偏移无效".into()))?;
    let local_now = now_utc.with_timezone(&offset);
    let to_utc_ms = |naive: chrono::NaiveDateTime| -> Result<i64> {
        let dt = naive
            .and_local_timezone(offset)
            .single()
            .ok_or_else(|| NuonoError::Validation("本地时区换算失败".into()))?;
        Ok(dt.with_timezone(&Utc).timestamp_millis())
    };
    let date = local_now.date_naive();
    let minute_naive = date
        .and_hms_opt(local_now.hour(), local_now.minute(), 0)
        .ok_or_else(|| NuonoError::Validation("分钟边界无效".into()))?;
    let hour_naive = date
        .and_hms_opt(local_now.hour(), 0, 0)
        .ok_or_else(|| NuonoError::Validation("小时边界无效".into()))?;
    let day_naive = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| NuonoError::Validation("日期边界无效".into()))?;
    let month_naive = date
        .with_day(1)
        .and_then(|first| first.and_hms_opt(0, 0, 0))
        .ok_or_else(|| NuonoError::Validation("月份边界无效".into()))?;
    Ok((
        to_utc_ms(minute_naive)?,
        to_utc_ms(hour_naive)?,
        to_utc_ms(day_naive)?,
        to_utc_ms(month_naive)?,
    ))
}

#[cfg(test)]
#[path = "../tests/unit/ai_usage/tests.rs"]
mod tests;
