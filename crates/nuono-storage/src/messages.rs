//! 消息历史记录显示与作用域受限检索（读取统一多平台消息表 `nuono_messages`）；趋势聚合共享数据库实现。
use sea_orm::{ConnectionTrait, EntityTrait, PaginatorTrait, QueryOrder, QuerySelect, Statement};

use crate::db::Database;
use crate::entity::messages;
use crate::error::Result;
pub use crate::statistics::{MessageTrend, MessageTrendRange};

/// 受限历史消息检索的会话作用域（强制隔离不同群聊与私聊，防止跨会话越权检索）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatHistoryScope {
    Group { platform: String, group_id: String },
    Private { platform: String, user_id: String },
}

/// 作用域受限的聊天历史检索条件。
#[derive(Debug, Clone)]
pub struct ChatHistorySearchFilter {
    pub scope: ChatHistoryScope,
    pub keyword: Option<String>,
    pub sender: Option<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub limit: u64,
}

/// 作用域受限历史检索命中的单条消息投影。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatHistorySearchHit {
    pub id: i64,
    pub message_id: Option<String>,
    pub sender_id: Option<String>,
    pub sender_nickname: Option<String>,
    pub direction: String,
    pub role: String,
    pub content: String,
    pub occurred_at_ms: i64,
}

/// 转义 SQL `LIKE` 通配符（统一使用 `!` 作为转义符，规避 PostgreSQL 与 SQLite 反斜杠解析差异）。
fn escape_like_contains(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('%');
    for ch in raw.to_lowercase().chars() {
        if matches!(ch, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// 在严格锁定的单个群聊或私聊作用域内检索历史消息，按发生时间升序返回。
pub async fn search_scoped_messages(
    db: &Database,
    filter: &ChatHistorySearchFilter,
) -> Result<Vec<ChatHistorySearchHit>> {
    let limit = filter.limit.clamp(1, 30) as i64;
    let mut sql = String::from(
        "SELECT id, native_message_id, native_sender_id, sender_nickname, direction, role, text_content, occurred_at_ms FROM nuono_messages WHERE ",
    );
    let mut params: Vec<sea_orm::Value> = Vec::new();
    let mut next_param = |val: sea_orm::Value| -> String {
        params.push(val);
        format!("${}", params.len())
    };

    match &filter.scope {
        ChatHistoryScope::Group { platform, group_id } => {
            let p_plat = next_param(platform.clone().into());
            let p_group = next_param(group_id.clone().into());
            sql.push_str(&format!(
                "platform = {p_plat} AND native_group_id = {p_group}"
            ));
        }
        ChatHistoryScope::Private { platform, user_id } => {
            let p_plat = next_param(platform.clone().into());
            let p_user = next_param(user_id.clone().into());
            sql.push_str(&format!(
                "platform = {p_plat} AND native_group_id IS NULL AND native_sender_id = {p_user}"
            ));
        }
    }

    if let Some(keyword) = filter
        .keyword
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pattern = escape_like_contains(keyword);
        let p_kw = next_param(pattern.into());
        sql.push_str(&format!(" AND LOWER(text_content) LIKE {p_kw} ESCAPE '!'"));
    }

    if let Some(sender) = filter
        .sender
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p_exact = next_param(sender.to_owned().into());
        let p_nick = next_param(escape_like_contains(sender).into());
        sql.push_str(&format!(
            " AND (native_sender_id = {p_exact} OR LOWER(COALESCE(sender_nickname, '')) LIKE {p_nick} ESCAPE '!')"
        ));
    }

    if let Some(since_ms) = filter.since_ms {
        let p_since = next_param(since_ms.into());
        sql.push_str(&format!(" AND occurred_at_ms >= {p_since}"));
    }

    if let Some(until_ms) = filter.until_ms {
        let p_until = next_param(until_ms.into());
        sql.push_str(&format!(" AND occurred_at_ms <= {p_until}"));
    }

    let p_limit = next_param(limit.into());
    sql.push_str(&format!(
        " ORDER BY occurred_at_ms DESC, id DESC LIMIT {p_limit}"
    ));

    let rows = db
        .orm()
        .query_all_raw(Statement::from_sql_and_values(db.backend(), sql, params))
        .await?;

    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        hits.push(ChatHistorySearchHit {
            id: row.try_get("", "id")?,
            message_id: row.try_get("", "native_message_id")?,
            sender_id: row.try_get("", "native_sender_id")?,
            sender_nickname: row.try_get("", "sender_nickname")?,
            direction: row.try_get("", "direction")?,
            role: row.try_get("", "role")?,
            content: row.try_get("", "text_content")?,
            occurred_at_ms: row.try_get("", "occurred_at_ms")?,
        });
    }
    hits.reverse();
    Ok(hits)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MessageRecord {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub id: i64,
    pub platform: String,
    pub bot_id: String,
    pub conversation_id: Option<String>,
    pub message_type: String,
    pub user_id: Option<String>,
    pub group_id: Option<String>,
    pub content: Option<String>,
    pub raw_message: Option<String>,
    pub direction: String,
    pub role: String,
    pub timestamp: Option<String>,
}

pub async fn get_messages(db: &Database, limit: u64) -> Result<Vec<MessageRecord>> {
    let rows = messages::Entity::find()
        .order_by_desc(messages::Column::Id)
        .limit(limit)
        .all(db.orm())
        .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let message_type = if r.native_group_id.is_some() {
                "group".to_owned()
            } else if r.platform == crate::conversation_store::PLATFORM_WEB {
                "web".to_owned()
            } else {
                "private".to_owned()
            };
            MessageRecord {
                id: r.id,
                platform: r.platform,
                bot_id: r.bot_instance_id.unwrap_or_default(),
                conversation_id: r.conversation_id,
                message_type,
                user_id: r.native_sender_id,
                group_id: r.native_group_id,
                content: Some(r.text_content),
                raw_message: r.raw_payload_json,
                direction: r.direction,
                role: r.role,
                timestamp: crate::clock::UtcMillis::from_millis(r.occurred_at_ms)
                    .map(crate::clock::format_wire_ts),
            }
        })
        .collect())
}

/// 按指定自然日窗口与时区偏移聚合消息趋势（返回完整连续时间桶）。
pub async fn get_message_trend(
    db: &Database,
    range: MessageTrendRange,
    tz_offset_minutes: i32,
) -> Result<Vec<MessageTrend>> {
    db.message_trend_rows(range, tz_offset_minutes).await
}

pub async fn count_messages(db: &Database) -> Result<i64> {
    let count = messages::Entity::find().count(db.orm()).await?;
    Ok(count as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_store::{
        DIRECTION_INBOUND, DIRECTION_OUTBOUND, ROLE_ASSISTANT, ROLE_USER,
    };
    use sea_orm::{ActiveModelTrait, Set};

    #[tokio::test]
    async fn history_keeps_descending_id_order_limits_and_nullable_projection() {
        let db = crate::test_support::test_db(2).await;
        let now = crate::clock::db_now();
        for (content, occurred_at_ms) in [
            ("older row", now.timestamp_millis()),
            ("", now.timestamp_millis() - 1000),
            (
                "newest row",
                (now - chrono::Duration::hours(1)).timestamp_millis(),
            ),
        ] {
            messages::ActiveModel {
                platform: Set("onebot".into()),
                bot_instance_id: Set(Some("history-bot".into())),
                direction: Set(DIRECTION_INBOUND.into()),
                role: Set(ROLE_USER.into()),
                text_content: Set(content.into()),
                content_blocks_json: Set("[]".into()),
                occurred_at_ms: Set(occurred_at_ms),
                created_at_ms: Set(now.timestamp_millis()),
                ..Default::default()
            }
            .insert(db.orm())
            .await
            .unwrap();
        }
        assert_eq!(count_messages(&db).await.unwrap(), 3);
        assert!(get_messages(&db, 0).await.unwrap().is_empty());
        let rows = get_messages(&db, 2).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].id > rows[1].id);
        assert_eq!(rows[0].content.as_deref(), Some("newest row"));
        assert_eq!(
            rows[0].timestamp.as_deref(),
            Some(crate::clock::format_wire_ts(now - chrono::Duration::hours(1)).as_str())
        );
        assert_eq!(rows[1].content.as_deref(), Some(""));
        assert!(rows[1].raw_message.is_none());
        assert!(rows[1].user_id.is_none());
        assert!(rows[1].group_id.is_none());
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn trend_buckets_follow_local_calendar_boundaries_across_all_four_ranges() {
        use chrono::{FixedOffset, TimeZone, Utc};

        let db = crate::test_support::test_db(3).await;
        // 模拟东八区 2026-11-22 01:36:00（即 UTC 2026-11-21 17:36:00），验证跨 UTC 午夜边界绝不错位。
        let cst = FixedOffset::east_opt(8 * 3600).unwrap();
        let now_utc = cst
            .with_ymd_and_hms(2026, 11, 22, 1, 36, 0)
            .unwrap()
            .with_timezone(&Utc);
        let at_cst = |y, m, d, hh, mm| {
            cst.with_ymd_and_hms(y, m, d, hh, mm, 0)
                .unwrap()
                .with_timezone(&Utc)
        };

        for (direction, role, timestamp) in [
            // 今天 00:15（收）与 01:20（收）、01:25（发）
            (DIRECTION_INBOUND, ROLE_USER, at_cst(2026, 11, 22, 0, 15)),
            (DIRECTION_INBOUND, ROLE_USER, at_cst(2026, 11, 22, 1, 20)),
            (
                DIRECTION_OUTBOUND,
                ROLE_ASSISTANT,
                at_cst(2026, 11, 22, 1, 25),
            ),
            // 昨天 23:30（东八区，UTC 上仍是同一天 15:30，但必须归入昨天 23:00）
            (
                DIRECTION_OUTBOUND,
                ROLE_ASSISTANT,
                at_cst(2026, 11, 21, 23, 30),
            ),
            // 5 天前（在一周内）
            (DIRECTION_INBOUND, ROLE_USER, at_cst(2026, 11, 17, 10, 0)),
            // 20 天前（在一个月内、一周外）
            (
                DIRECTION_OUTBOUND,
                ROLE_ASSISTANT,
                at_cst(2026, 11, 2, 9, 0),
            ),
            // 40 天前（超出一个月窗口）
            (DIRECTION_INBOUND, ROLE_USER, at_cst(2026, 10, 10, 12, 0)),
        ] {
            let ts_ms = timestamp.timestamp_millis();
            messages::ActiveModel {
                platform: Set("onebot".into()),
                bot_instance_id: Set(Some("trend-bot".into())),
                direction: Set(direction.into()),
                role: Set(role.into()),
                text_content: Set(String::new()),
                content_blocks_json: Set("[]".into()),
                occurred_at_ms: Set(ts_ms),
                created_at_ms: Set(ts_ms),
                ..Default::default()
            }
            .insert(db.orm())
            .await
            .unwrap();
        }

        let today = db
            .message_trend_rows_at(MessageTrendRange::Today, 480, now_utc)
            .await
            .unwrap();
        assert_eq!(today.len(), 2);
        assert_eq!(today[0].time, "2026-11-22 00:00");
        assert_eq!(today[0].received, 1);
        assert_eq!(today[0].sent, 0);
        assert_eq!(today[1].time, "2026-11-22 01:00");
        assert_eq!(today[1].received, 1);
        assert_eq!(today[1].sent, 1);

        let yesterday = db
            .message_trend_rows_at(MessageTrendRange::Yesterday, 480, now_utc)
            .await
            .unwrap();
        assert_eq!(yesterday.len(), 24);
        assert_eq!(yesterday[0].time, "2026-11-21 00:00");
        assert_eq!(yesterday[23].time, "2026-11-21 23:00");
        assert_eq!(yesterday[23].received, 0);
        assert_eq!(yesterday[23].sent, 1);
        assert_eq!(yesterday.iter().map(|r| r.sent).sum::<i64>(), 1);

        let week = db
            .message_trend_rows_at(MessageTrendRange::Week, 480, now_utc)
            .await
            .unwrap();
        assert_eq!(week.len(), 7);
        assert_eq!(week[0].time, "2026-11-16");
        assert_eq!(week[1].time, "2026-11-17");
        assert_eq!(week[1].received, 1);
        assert_eq!(week[1].sent, 0);
        assert_eq!(week[5].time, "2026-11-21");
        assert_eq!(week[5].received, 0);
        assert_eq!(week[5].sent, 1);
        assert_eq!(week[6].time, "2026-11-22");
        assert_eq!(week[6].received, 2);
        assert_eq!(week[6].sent, 1);
        assert_eq!(week.iter().map(|r| r.received).sum::<i64>(), 3);
        assert_eq!(week.iter().map(|r| r.sent).sum::<i64>(), 2);

        let month = db
            .message_trend_rows_at(MessageTrendRange::Month, 480, now_utc)
            .await
            .unwrap();
        assert_eq!(month.len(), 30);
        assert_eq!(month[0].time, "2026-10-24");
        assert_eq!(month[29].time, "2026-11-22");
        assert_eq!(month.iter().map(|r| r.received).sum::<i64>(), 3);
        assert_eq!(month.iter().map(|r| r.sent).sum::<i64>(), 3);

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn scoped_message_search_isolates_groups_and_private_chats_and_escapes_wildcards() {
        let db = crate::test_support::test_db(2).await;
        let base = 1_795_540_000_000_i64;
        for (idx, (group_id, sender_id, nickname, content, ts)) in [
            (
                Some("1001"),
                Some("2001"),
                Some("小菲比粉丝"),
                "今晚一起打 100% 副本！",
                base + 1_000,
            ),
            (
                Some("1001"),
                Some("2002"),
                Some("漂泊者"),
                "好呀，八点集合_别迟到",
                base + 2_000,
            ),
            (
                Some("1002"),
                Some("2001"),
                Some("小菲比粉丝"),
                "隔壁群的 100% 机密消息",
                base + 3_000,
            ),
            (
                None,
                Some("2001"),
                Some("小菲比粉丝"),
                "私聊的 100% 悄悄话",
                base + 4_000,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            messages::ActiveModel {
                platform: Set("onebot".into()),
                bot_instance_id: Set(Some("bot-1".into())),
                native_message_id: Set(Some(format!("m-{}", idx + 1))),
                native_group_id: Set(group_id.map(str::to_owned)),
                native_sender_id: Set(sender_id.map(str::to_owned)),
                sender_nickname: Set(nickname.map(str::to_owned)),
                direction: Set(DIRECTION_INBOUND.into()),
                role: Set(ROLE_USER.into()),
                text_content: Set(content.into()),
                content_blocks_json: Set("[]".into()),
                occurred_at_ms: Set(ts),
                created_at_ms: Set(ts),
                ..Default::default()
            }
            .insert(db.orm())
            .await
            .unwrap();
        }

        // 群 1001 按字面量 `100%` 搜索，不得泄露群 1002 或私聊消息，且 `%` 被安全转义。
        let group_hits = search_scoped_messages(
            &db,
            &ChatHistorySearchFilter {
                scope: ChatHistoryScope::Group {
                    platform: "onebot".into(),
                    group_id: "1001".into(),
                },
                keyword: Some("100%".into()),
                sender: None,
                since_ms: None,
                until_ms: None,
                limit: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(group_hits.len(), 1);
        assert_eq!(group_hits[0].content, "今晚一起打 100% 副本！");

        // 按发言人昵称子串 + 下划线字面量搜索。
        let nick_hits = search_scoped_messages(
            &db,
            &ChatHistorySearchFilter {
                scope: ChatHistoryScope::Group {
                    platform: "onebot".into(),
                    group_id: "1001".into(),
                },
                keyword: Some("_别迟到".into()),
                sender: Some("漂泊".into()),
                since_ms: Some(base + 1_500),
                until_ms: Some(base + 2_500),
                limit: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(nick_hits.len(), 1);
        assert_eq!(nick_hits[0].sender_id.as_deref(), Some("2002"));

        // 私聊搜索只命中私聊记录，绝不混入群消息。
        let private_hits = search_scoped_messages(
            &db,
            &ChatHistorySearchFilter {
                scope: ChatHistoryScope::Private {
                    platform: "onebot".into(),
                    user_id: "2001".into(),
                },
                keyword: Some("100%".into()),
                sender: None,
                since_ms: None,
                until_ms: None,
                limit: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(private_hits.len(), 1);
        assert_eq!(private_hits[0].content, "私聊的 100% 悄悄话");

        db.shutdown().await.unwrap();
    }
}
