//! AI 对话历史持久化（基于核心表 `nuono_conversations` 与 `nuono_messages`）。

use std::collections::HashMap;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

use super::Database;
use crate::conversation_store::{
    CONVERSATION_STATUS_ACTIVE, ConversationMessageRow, DIRECTION_INBOUND, DIRECTION_OUTBOUND,
    NewMessage, ROLE_ASSISTANT, append_message_on, decode_message_payload, encode_message_payload,
    ensure_session_conversation_on, find_session_conversation_on,
};
use crate::entity::{agent_session_summaries, conversations, messages};
use crate::error::Result;
use nuono_app::agent::store::SessionSummaryRecord;

impl Database {
    #[tracing::instrument(skip(self, content), err(Debug))]
    pub async fn save_ai_conversation(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        super::account_state::lock_private_account_on(&tx, session_id).await?;
        let conv = ensure_session_conversation_on(&tx, session_id).await?;
        let (db_role, text_content, content_blocks_json) = encode_message_payload(role, content)?;
        let direction = if db_role == ROLE_ASSISTANT {
            DIRECTION_OUTBOUND
        } else {
            DIRECTION_INBOUND
        };
        let now_ms = crate::clock::db_now().timestamp_millis();
        append_message_on(
            &tx,
            NewMessage {
                conversation_id: Some(conv.id),
                platform: conv.platform,
                bot_instance_id: None,
                native_message_id: None,
                reply_to_native_message_id: None,
                sender_user_id: (direction == DIRECTION_INBOUND)
                    .then_some(conv.owner_user_id)
                    .flatten(),
                sender_identity_id: None,
                native_sender_id: None,
                native_group_id: None,
                sender_nickname: None,
                direction: direction.to_owned(),
                role: db_role.to_owned(),
                text_content,
                content_blocks_json,
                raw_payload_json: None,
                occurred_at_ms: now_ms,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn list_ai_conversations(&self) -> Result<Vec<ConversationMessageRow>> {
        let convs = conversations::Entity::find()
            .filter(conversations::Column::BotInstanceId.is_null())
            .filter(conversations::Column::Status.eq(CONVERSATION_STATUS_ACTIVE))
            .filter(
                conversations::Column::NativeChatId
                    .not_like(format!("{}%", nuono_app::agent::ACCOUNT_CHAT_PREFIX)),
            )
            .all(self.orm())
            .await?;
        if convs.is_empty() {
            return Ok(Vec::new());
        }
        let session_by_id: HashMap<String, String> = convs
            .into_iter()
            .map(|conv| (conv.id, conv.native_chat_id))
            .collect();
        let conv_ids: Vec<String> = session_by_id.keys().cloned().collect();
        let rows = messages::Entity::find()
            .filter(messages::Column::ConversationId.is_in(conv_ids))
            .order_by_asc(messages::Column::Id)
            .all(self.orm())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let conversation_id = row.conversation_id.clone()?;
                let session_id = session_by_id.get(&conversation_id)?.clone();
                let (role, content) = decode_message_payload(&row);
                Some(ConversationMessageRow {
                    id: row.id,
                    conversation_id,
                    session_id,
                    role,
                    content,
                    timestamp: crate::clock::UtcMillis::from_millis(row.occurred_at_ms),
                })
            })
            .collect())
    }

    /// 取某会话最近 `limit` 条 AI 对话，按 id 升序返回（数据库侧过滤与截断）。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn recent_ai_conversations(
        &self,
        session_id: &str,
        limit: u64,
    ) -> Result<Vec<ConversationMessageRow>> {
        let Some(conv) = find_session_conversation_on(self.orm(), session_id).await? else {
            return Ok(Vec::new());
        };
        let mut rows = messages::Entity::find()
            .filter(messages::Column::ConversationId.eq(&conv.id))
            .order_by_desc(messages::Column::Id)
            .limit(limit)
            .all(self.orm())
            .await?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .map(|row| {
                let (role, content) = decode_message_payload(&row);
                ConversationMessageRow {
                    id: row.id,
                    conversation_id: conv.id.clone(),
                    session_id: conv.native_chat_id.clone(),
                    role,
                    content,
                    timestamp: crate::clock::UtcMillis::from_millis(row.occurred_at_ms),
                }
            })
            .collect())
    }

    /// 取某会话在指定消息编号之后的未压缩对话，按 id 升序返回（超出上限时保留最新部分）。
    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn ai_conversations_after(
        &self,
        session_id: &str,
        after_message_id: i64,
        limit: u64,
    ) -> Result<Vec<ConversationMessageRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(conv) = find_session_conversation_on(self.orm(), session_id).await? else {
            return Ok(Vec::new());
        };
        let mut rows = messages::Entity::find()
            .filter(messages::Column::ConversationId.eq(&conv.id))
            .filter(messages::Column::Id.gt(after_message_id))
            .order_by_desc(messages::Column::Id)
            .limit(limit)
            .all(self.orm())
            .await?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .map(|row| {
                let (role, content) = decode_message_payload(&row);
                ConversationMessageRow {
                    id: row.id,
                    conversation_id: conv.id.clone(),
                    session_id: conv.native_chat_id.clone(),
                    role,
                    content,
                    timestamp: crate::clock::UtcMillis::from_millis(row.occurred_at_ms),
                }
            })
            .collect())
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

    /// 原子推进会话滚动摘要：仅当新压缩游标大于已存游标（或首次写入）时落库，防止并发旧任务回退摘要。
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
        match existing {
            Some(current) => {
                if record.compacted_through_message_id <= current.compacted_through_message_id {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let mut active: agent_session_summaries::ActiveModel = current.into();
                active.summary = Set(record.summary);
                active.compacted_through_message_id = Set(record.compacted_through_message_id);
                active.compacted_message_count = Set(record.compacted_message_count.max(0));
                active.updated_at = Set(crate::clock::store_time(record.updated_at));
                active.update(&tx).await?;
            }
            None => {
                agent_session_summaries::ActiveModel {
                    session_id: Set(record.session_id),
                    summary: Set(record.summary),
                    compacted_through_message_id: Set(record.compacted_through_message_id.max(0)),
                    compacted_message_count: Set(record.compacted_message_count.max(0)),
                    updated_at: Set(crate::clock::store_time(record.updated_at)),
                }
                .insert(&tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    #[tracing::instrument(skip(self), err(Debug))]
    pub async fn delete_ai_conversation_session(&self, session_id: &str) -> Result<()> {
        let tx = self.begin_write().await?;
        let convs = conversations::Entity::find()
            .filter(conversations::Column::BotInstanceId.is_null())
            .filter(conversations::Column::NativeChatId.eq(session_id))
            .all(&tx)
            .await?;
        let ids: Vec<String> = convs.into_iter().map(|c| c.id).collect();
        if !ids.is_empty() {
            messages::Entity::delete_many()
                .filter(messages::Column::ConversationId.is_in(ids.clone()))
                .exec(&tx)
                .await?;
            conversations::Entity::delete_many()
                .filter(conversations::Column::Id.is_in(ids))
                .exec(&tx)
                .await?;
        }
        if self.is_ai_module_installed().await? {
            agent_session_summaries::Entity::delete_by_id(session_id.to_owned())
                .exec(&tx)
                .await?;
        }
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
