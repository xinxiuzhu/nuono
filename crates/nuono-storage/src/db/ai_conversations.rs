//! AI 短期会话上下文与滚动摘要持久化（独立于平台消息流水表 `nuono_messages`，落盘至专表 `nuono_ai_context_messages`）。

use std::collections::HashMap;

use nuono_app::agent::input::USER_CONTEXT_ROLE;
use nuono_app::agent::store::SessionSummaryRecord;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set,
};

use super::Database;
use crate::conversation_store::{ConversationMessageRow, ROLE_ASSISTANT, ROLE_SYSTEM, ROLE_USER};
use crate::entity::{agent_session_summaries, ai_context_messages, messages};
use crate::error::{NuonoError, Result};

/// 在线滚动摘要推进后，仍保留给管理台「会话记录」回看的最近上下文条数上限。
/// 超出该窗口且已被压缩进滚动摘要的历史行会自动裁剪，保持 AI 上下文专表为有界热表。
const RETAINED_COMPACTED_CONTEXT_WINDOW: u64 = 200;

fn normalize_context_role(role: &str) -> &'static str {
    match role {
        USER_CONTEXT_ROLE => USER_CONTEXT_ROLE,
        ROLE_ASSISTANT => ROLE_ASSISTANT,
        ROLE_SYSTEM => ROLE_SYSTEM,
        _ => ROLE_USER,
    }
}

fn validate_session_id(session_id: &str) -> Result<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.contains('\0') {
        return Err(NuonoError::Validation(
            "AI 会话标识无效或超过长度上限".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_turn_id(turn_id: Option<&str>) -> Result<Option<String>> {
    match turn_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) if id.len() <= 64 && !id.contains('\0') => Ok(Some(id.to_owned())),
        Some(_) => Err(NuonoError::Validation(
            "对话轮次标识无效或超过长度上限".into(),
        )),
        None => Ok(None),
    }
}

fn row_to_projection(row: ai_context_messages::Model) -> ConversationMessageRow {
    ConversationMessageRow {
        id: row.id,
        session_id: row.session_id,
        role: row.role,
        content: row.content,
        timestamp: crate::clock::UtcMillis::from_millis(row.occurred_at_ms),
    }
}

/// 在调用方事务或连接上向 `nuono_ai_context_messages` 追加一条 AI 上下文消息。
pub async fn append_ai_context_message_on<C: ConnectionTrait>(
    conn: &C,
    session_id: &str,
    role: &str,
    content: &str,
    turn_id: Option<&str>,
    occurred_at_ms: i64,
) -> Result<i64> {
    let session_id = validate_session_id(session_id)?;
    let turn_id = validate_turn_id(turn_id)?;
    let role = normalize_context_role(role);
    let content = content.replace('\0', "");
    let inserted = ai_context_messages::ActiveModel {
        session_id: Set(session_id),
        role: Set(role.to_owned()),
        content: Set(content),
        turn_id: Set(turn_id),
        occurred_at_ms: Set(occurred_at_ms),
        ..Default::default()
    }
    .insert(conn)
    .await?;
    Ok(inserted.id)
}

async fn prune_compacted_context_on<C: ConnectionTrait>(
    conn: &C,
    session_id: &str,
    compacted_through_message_id: i64,
) -> Result<()> {
    if compacted_through_message_id <= 0 {
        return Ok(());
    }
    let retained_tail: Vec<i64> = ai_context_messages::Entity::find()
        .select_only()
        .column(ai_context_messages::Column::Id)
        .filter(ai_context_messages::Column::SessionId.eq(session_id))
        .order_by_desc(ai_context_messages::Column::Id)
        .limit(RETAINED_COMPACTED_CONTEXT_WINDOW)
        .into_tuple()
        .all(conn)
        .await?;
    if (retained_tail.len() as u64) < RETAINED_COMPACTED_CONTEXT_WINDOW {
        return Ok(());
    }
    let Some(&window_oldest_id) = retained_tail.last() else {
        return Ok(());
    };
    let prune_max_id = compacted_through_message_id.min(window_oldest_id.saturating_sub(1));
    if prune_max_id <= 0 {
        return Ok(());
    }
    ai_context_messages::Entity::delete_many()
        .filter(ai_context_messages::Column::SessionId.eq(session_id))
        .filter(ai_context_messages::Column::Id.lte(prune_max_id))
        .exec(conn)
        .await?;
    Ok(())
}

impl Database {
    #[tracing::instrument(skip(self, content), err(Debug))]
    pub async fn save_ai_conversation(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<()> {
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, session_id).await?;
        let now_ms = crate::clock::db_now().timestamp_millis();
        append_ai_context_message_on(&tx, session_id, role, content, None, now_ms).await?;
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_ai_conversations(&self) -> Result<Vec<ConversationMessageRow>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let rows = ai_context_messages::Entity::find()
            .filter(
                ai_context_messages::Column::SessionId
                    .not_like(format!("{}%", nuono_app::agent::ACCOUNT_CHAT_PREFIX)),
            )
            .order_by_asc(ai_context_messages::Column::Id)
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(row_to_projection).collect())
    }

    /// 取某会话最近 `limit` 条 AI 对话上下文，按 id 升序返回（数据库侧过滤与截断）。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn recent_ai_conversations(
        &self,
        session_id: &str,
        limit: u64,
    ) -> Result<Vec<ConversationMessageRow>> {
        if limit == 0 || !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let mut rows = ai_context_messages::Entity::find()
            .filter(ai_context_messages::Column::SessionId.eq(session_id))
            .order_by_desc(ai_context_messages::Column::Id)
            .limit(limit)
            .all(self.orm())
            .await?;
        rows.reverse();
        Ok(rows.into_iter().map(row_to_projection).collect())
    }

    /// 取某会话在指定消息编号之后的未压缩对话，按 id 升序返回（超出上限时保留最新部分）。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn ai_conversations_after(
        &self,
        session_id: &str,
        after_message_id: i64,
        limit: u64,
    ) -> Result<Vec<ConversationMessageRow>> {
        if limit == 0 || !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let mut rows = ai_context_messages::Entity::find()
            .filter(ai_context_messages::Column::SessionId.eq(session_id))
            .filter(ai_context_messages::Column::Id.gt(after_message_id))
            .order_by_desc(ai_context_messages::Column::Id)
            .limit(limit)
            .all(self.orm())
            .await?;
        rows.reverse();
        Ok(rows.into_iter().map(row_to_projection).collect())
    }

    /// 读取指定会话已持久化的在线压缩滚动摘要。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn session_summary(&self, session_id: &str) -> Result<Option<SessionSummaryRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(None);
        }
        let Some(row) = agent_session_summaries::Entity::find_by_id(session_id.to_owned())
            .one(self.orm())
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(SessionSummaryRecord {
            session_id: row.session_id,
            summary: row.summary,
            compacted_through_message_id: row.compacted_through_message_id,
            compacted_message_count: row.compacted_message_count,
            updated_at: crate::clock::load_time(row.updated_at),
        }))
    }

    /// 按最近更新时间倒序分页列出非隐私会话的滚动压缩摘要，供管理台只读展示。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_session_summaries(
        &self,
        exclude_prefix: Option<&str>,
        limit: u64,
    ) -> Result<Vec<SessionSummaryRecord>> {
        if !self.is_ai_module_installed().await? || limit == 0 {
            return Ok(Vec::new());
        }
        let mut query = agent_session_summaries::Entity::find()
            .order_by_desc(agent_session_summaries::Column::UpdatedAt)
            .limit(limit.min(200));
        if let Some(prefix) = exclude_prefix.filter(|p| !p.is_empty()) {
            query = query.filter(
                sea_orm::Condition::all()
                    .not()
                    .add(agent_session_summaries::Column::SessionId.starts_with(prefix)),
            );
        }
        let rows = query.all(self.orm()).await?;
        Ok(rows
            .into_iter()
            .map(|row| SessionSummaryRecord {
                session_id: row.session_id,
                summary: row.summary,
                compacted_through_message_id: row.compacted_through_message_id,
                compacted_message_count: row.compacted_message_count,
                updated_at: crate::clock::load_time(row.updated_at),
            })
            .collect())
    }

    /// 原子推进会话滚动摘要，并自动裁剪超出回看窗口的已压缩旧上下文，防止上下文专表无限增长。
    #[tracing::instrument(skip(self, record), err(Debug))]
    pub async fn save_session_summary(&self, record: SessionSummaryRecord) -> Result<bool> {
        self.ensure_ai_module().await?;
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, &record.session_id).await?;
        let mut query = agent_session_summaries::Entity::find_by_id(record.session_id.clone());
        if self.backend() == sea_orm::DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let existing = query.one(&tx).await?;
        let compacted_through = record.compacted_through_message_id.max(0);
        let session_id = record.session_id.clone();
        match existing {
            Some(current) => {
                if compacted_through <= current.compacted_through_message_id {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let mut active: agent_session_summaries::ActiveModel = current.into();
                active.summary = Set(record.summary);
                active.compacted_through_message_id = Set(compacted_through);
                active.compacted_message_count = Set(record.compacted_message_count.max(0));
                active.updated_at = Set(crate::clock::store_time(record.updated_at));
                active.update(&tx).await?;
            }
            None => {
                agent_session_summaries::ActiveModel {
                    session_id: Set(record.session_id),
                    summary: Set(record.summary),
                    compacted_through_message_id: Set(compacted_through),
                    compacted_message_count: Set(record.compacted_message_count.max(0)),
                    updated_at: Set(crate::clock::store_time(record.updated_at)),
                }
                .insert(&tx)
                .await?;
            }
        }
        prune_compacted_context_on(&tx, &session_id, compacted_through).await?;
        tx.commit().await?;
        Ok(true)
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn delete_ai_conversation_session(&self, session_id: &str) -> Result<()> {
        if !self.is_ai_module_installed().await? {
            return Ok(());
        }
        let tx = self.begin_write().await?;
        ai_context_messages::Entity::delete_many()
            .filter(ai_context_messages::Column::SessionId.eq(session_id))
            .exec(&tx)
            .await?;
        agent_session_summaries::Entity::delete_by_id(session_id.to_owned())
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 按平台与原生发言人标识批量查询最近记录的昵称/群名片（同群记录优先于跨群记录）。
    #[tracing::instrument(skip(self, sender_ids), err(Debug))]
    pub async fn resolve_sender_nicknames(
        &self,
        platform: &str,
        native_group_id: Option<&str>,
        sender_ids: &[String],
    ) -> Result<HashMap<String, String>> {
        let unique: Vec<String> = sender_ids
            .iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        let scan_limit = (unique.len() as u64).saturating_mul(8).clamp(64, 600);
        let mut names = HashMap::with_capacity(unique.len());
        if let Some(gid) = native_group_id.filter(|s| !s.trim().is_empty()) {
            let group_rows = messages::Entity::find()
                .filter(messages::Column::Platform.eq(platform))
                .filter(messages::Column::NativeGroupId.eq(gid))
                .filter(messages::Column::NativeSenderId.is_in(unique.clone()))
                .filter(messages::Column::SenderNickname.is_not_null())
                .order_by_desc(messages::Column::Id)
                .limit(scan_limit)
                .all(self.orm())
                .await?;
            for row in group_rows {
                if let (Some(uid), Some(nick)) = (row.native_sender_id, row.sender_nickname) {
                    let clean = nick.trim();
                    if !clean.is_empty() {
                        names.entry(uid).or_insert_with(|| clean.to_owned());
                    }
                }
            }
        }
        let missing: Vec<String> = unique
            .into_iter()
            .filter(|id| !names.contains_key(id))
            .collect();
        if !missing.is_empty() {
            let fallback_rows = messages::Entity::find()
                .filter(messages::Column::Platform.eq(platform))
                .filter(messages::Column::NativeSenderId.is_in(missing))
                .filter(messages::Column::SenderNickname.is_not_null())
                .order_by_desc(messages::Column::Id)
                .limit(scan_limit)
                .all(self.orm())
                .await?;
            for row in fallback_rows {
                if let (Some(uid), Some(nick)) = (row.native_sender_id, row.sender_nickname) {
                    let clean = nick.trim();
                    if !clean.is_empty() {
                        names.entry(uid).or_insert_with(|| clean.to_owned());
                    }
                }
            }
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_store::{
        DIRECTION_INBOUND, EnsureConversation, NewMessage, SCOPE_GROUP,
    };
    use crate::dashboard_stats::{get_command_stats, get_dashboard_counts};
    use crate::entity::conversations;
    use sea_orm::PaginatorTrait;

    #[tokio::test]
    async fn ai_context_messages_stay_isolated_from_platform_messages_and_stats() {
        let db = crate::test_support::test_db(2).await;
        let session_id = "group:isolated-session-hash";
        db.save_ai_conversation(
            session_id,
            USER_CONTEXT_ROLE,
            r#"{"speaker":"onebot:u1","content":"你好"}"#,
        )
        .await
        .unwrap();
        db.save_ai_conversation(session_id, ROLE_ASSISTANT, "你好呀")
            .await
            .unwrap();

        // AI 上下文专表应完整可读，且绝不污染平台消息表 `nuono_messages` 与假会话 `nuono_conversations`。
        let rows = db.recent_ai_conversations(session_id, 20).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].role, USER_CONTEXT_ROLE);
        assert_eq!(rows[1].role, ROLE_ASSISTANT);

        assert_eq!(messages::Entity::find().count(db.orm()).await.unwrap(), 0);
        assert_eq!(
            conversations::Entity::find().count(db.orm()).await.unwrap(),
            0
        );
        let counts = get_dashboard_counts(&db).await.unwrap();
        assert_eq!(counts.total_messages, 0);
        let stats = get_command_stats(&db).await.unwrap();
        assert_eq!(stats.receive, 0);
        assert_eq!(stats.send, 0);

        // 写入一条真实平台消息后，清空 AI 会话绝不能影响平台消息流水与统计。
        let now_ms = crate::clock::db_now().timestamp_millis();
        let conv = crate::conversation_store::ensure_active_conversation_on(
            db.orm(),
            EnsureConversation {
                platform: "onebot".into(),
                bot_instance_id: Some("bot-1".into()),
                scope_type: SCOPE_GROUP.into(),
                group_id: None,
                owner_user_id: None,
                native_chat_id: "10001".into(),
                native_thread_id: String::new(),
                title: None,
            },
        )
        .await
        .unwrap();
        crate::conversation_store::append_message_on(
            db.orm(),
            NewMessage {
                conversation_id: Some(conv.id),
                platform: "onebot".into(),
                bot_instance_id: Some("bot-1".into()),
                native_message_id: Some("m-1".into()),
                reply_to_native_message_id: None,
                sender_user_id: None,
                sender_identity_id: None,
                native_sender_id: Some("u1".into()),
                native_group_id: Some("10001".into()),
                sender_nickname: Some("测试群友".into()),
                direction: DIRECTION_INBOUND.into(),
                role: ROLE_USER.into(),
                text_content: "你好".into(),
                content_blocks_json: "[]".into(),
                raw_payload_json: None,
                occurred_at_ms: now_ms,
            },
        )
        .await
        .unwrap();

        db.delete_ai_conversation_session(session_id).await.unwrap();
        assert!(
            db.recent_ai_conversations(session_id, 20)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(get_dashboard_counts(&db).await.unwrap().total_messages, 1);
        assert_eq!(get_command_stats(&db).await.unwrap().receive, 1);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn save_session_summary_prunes_old_compacted_context_beyond_retained_window() {
        let db = crate::test_support::test_db(2).await;
        let session_id = "group:pruning-window-test";
        let total = (RETAINED_COMPACTED_CONTEXT_WINDOW + 35) as usize;
        for idx in 0..total {
            db.save_ai_conversation(session_id, ROLE_USER, &format!("msg-{idx}"))
                .await
                .unwrap();
        }
        let all_before = db
            .recent_ai_conversations(session_id, total as u64 + 10)
            .await
            .unwrap();
        assert_eq!(all_before.len(), total);

        // 先推进压缩游标到第 20 条（少于超出窗口的 35 条）：只应裁剪前 20 条，绝不误删未压缩消息。
        let first_cut_id = all_before[19].id;
        assert!(
            db.save_session_summary(SessionSummaryRecord {
                session_id: session_id.into(),
                summary: "阶段摘要一".into(),
                compacted_through_message_id: first_cut_id,
                compacted_message_count: 20,
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap()
        );
        let after_first = db
            .recent_ai_conversations(session_id, total as u64 + 10)
            .await
            .unwrap();
        assert_eq!(after_first.len(), total - 20);
        assert_eq!(after_first[0].id, all_before[20].id);

        // 再推进压缩游标到第 180 条：裁剪超出回看窗口的 15 条旧消息，最终恰好保留最近 RETAINED_COMPACTED_CONTEXT_WINDOW 条。
        let second_cut_id = all_before[179].id;
        assert!(
            db.save_session_summary(SessionSummaryRecord {
                session_id: session_id.into(),
                summary: "阶段摘要二".into(),
                compacted_through_message_id: second_cut_id,
                compacted_message_count: 180,
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap()
        );
        let after_second = db
            .recent_ai_conversations(session_id, total as u64 + 10)
            .await
            .unwrap();
        assert_eq!(after_second.len() as u64, RETAINED_COMPACTED_CONTEXT_WINDOW);
        assert_eq!(after_second[0].id, all_before[35].id);
        assert_eq!(
            after_second.last().unwrap().id,
            all_before.last().unwrap().id
        );
        db.shutdown().await.unwrap();
    }
}
