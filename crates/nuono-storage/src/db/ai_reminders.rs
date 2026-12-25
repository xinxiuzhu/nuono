//! AI Agent 定时提醒持久化接口：提供按用户/群聊限额创建、作用域隔离查询与取消、到期提醒扫描与状态更新。

use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set,
};

use super::Database;
use crate::{
    entity::ai_reminders,
    error::{NuonoError, Result},
};

pub const REMINDER_STATUS_PENDING: &str = "pending";
pub const REMINDER_STATUS_FIRED: &str = "fired";
pub const REMINDER_STATUS_CANCELLED: &str = "cancelled";
pub const REMINDER_STATUS_FAILED: &str = "failed";

/// 单个用户在当前会话内最多同时保留的待触发提醒条数，防止群聊刷屏滥用。
pub const MAX_PENDING_REMINDERS_PER_USER: u64 = 10;
/// 单个群聊最多同时保留的待触发提醒总数。
pub const MAX_PENDING_REMINDERS_PER_GROUP: u64 = 30;

/// 新建定时提醒的输入参数。
#[derive(Debug, Clone)]
pub struct NewAiReminder {
    pub platform: String,
    pub instance_id: String,
    pub bot_id: String,
    pub scope_type: String,
    pub group_id: Option<String>,
    pub user_id: String,
    pub user_name: String,
    pub content: String,
    pub fire_at_ms: i64,
}

/// 定时提醒记录对外投影。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiReminderRecord {
    pub id: i64,
    pub platform: String,
    pub instance_id: String,
    pub bot_id: String,
    pub scope_type: String,
    pub group_id: Option<String>,
    pub user_id: String,
    pub user_name: String,
    pub content: String,
    pub fire_at_ms: i64,
    pub status: String,
    pub error_message: Option<String>,
    pub created_at_ms: i64,
    pub fired_at_ms: Option<i64>,
}

impl From<ai_reminders::Model> for AiReminderRecord {
    fn from(row: ai_reminders::Model) -> Self {
        Self {
            id: row.id,
            platform: row.platform,
            instance_id: row.instance_id,
            bot_id: row.bot_id,
            scope_type: row.scope_type,
            group_id: row.group_id,
            user_id: row.user_id,
            user_name: row.user_name,
            content: row.content,
            fire_at_ms: row.fire_at_ms,
            status: row.status,
            error_message: row.error_message,
            created_at_ms: row.created_at_ms,
            fired_at_ms: row.fired_at_ms,
        }
    }
}

fn clean_bounded_text(field: &str, raw: &str, max_bytes: usize) -> Result<String> {
    let trimmed = raw.trim().replace('\0', "");
    if trimmed.is_empty() {
        return Err(NuonoError::Validation(format!("{field}不能为空")));
    }
    if trimmed.len() > max_bytes {
        return Err(NuonoError::Validation(format!(
            "{field}长度超出上限（最多 {max_bytes} 字节）"
        )));
    }
    Ok(trimmed)
}

fn truncate_bytes(raw: &str, max_bytes: usize) -> String {
    let cleaned = raw.replace('\0', "");
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

impl Database {
    /// 创建一条待触发的定时提醒，并校验单用户与单群聊待触发配额上限。
    pub async fn create_ai_reminder(&self, input: NewAiReminder) -> Result<AiReminderRecord> {
        self.ensure_ai_module().await?;
        let platform = clean_bounded_text("平台标识", &input.platform, 64)?;
        let instance_id = clean_bounded_text("实例 ID", &input.instance_id, 256)?;
        let bot_id = clean_bounded_text("机器人 ID", &input.bot_id, 256)?;
        let scope_type = match input.scope_type.as_str() {
            "group" | "private" => input.scope_type,
            _ => {
                return Err(NuonoError::Validation(
                    "提醒作用域仅支持 group 或 private".into(),
                ));
            }
        };
        let group_id = match (&scope_type[..], input.group_id.as_deref()) {
            ("group", Some(gid)) => Some(clean_bounded_text("群号", gid, 256)?),
            ("group", None) => return Err(NuonoError::Validation("群聊提醒缺少群号".into())),
            _ => None,
        };
        let user_id = clean_bounded_text("用户 ID", &input.user_id, 256)?;
        let user_name = truncate_bytes(input.user_name.trim(), 256);
        let content = clean_bounded_text("提醒内容", &input.content, 1024)?;

        let mut user_query = ai_reminders::Entity::find()
            .filter(ai_reminders::Column::Platform.eq(&platform))
            .filter(ai_reminders::Column::ScopeType.eq(&scope_type))
            .filter(ai_reminders::Column::UserId.eq(&user_id))
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING));
        user_query = match &group_id {
            Some(gid) => user_query.filter(ai_reminders::Column::GroupId.eq(gid)),
            None => user_query.filter(ai_reminders::Column::GroupId.is_null()),
        };
        if user_query.count(self.orm()).await? >= MAX_PENDING_REMINDERS_PER_USER {
            return Err(NuonoError::Validation(format!(
                "当前会话中你的待触发提醒已达上限（最多 {MAX_PENDING_REMINDERS_PER_USER} 条），请先取消旧提醒"
            )));
        }

        if let Some(gid) = &group_id {
            let group_count = ai_reminders::Entity::find()
                .filter(ai_reminders::Column::Platform.eq(&platform))
                .filter(ai_reminders::Column::ScopeType.eq("group"))
                .filter(ai_reminders::Column::GroupId.eq(gid))
                .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING))
                .count(self.orm())
                .await?;
            if group_count >= MAX_PENDING_REMINDERS_PER_GROUP {
                return Err(NuonoError::Validation(format!(
                    "当前群聊的待触发提醒总数已达上限（最多 {MAX_PENDING_REMINDERS_PER_GROUP} 条）"
                )));
            }
        }

        let now_ms = crate::clock::db_now().timestamp_millis();
        let inserted = ai_reminders::ActiveModel {
            platform: Set(platform),
            instance_id: Set(instance_id),
            bot_id: Set(bot_id),
            scope_type: Set(scope_type),
            group_id: Set(group_id),
            user_id: Set(user_id),
            user_name: Set(user_name),
            content: Set(content),
            fire_at_ms: Set(input.fire_at_ms),
            status: Set(REMINDER_STATUS_PENDING.to_owned()),
            error_message: Set(None),
            created_at_ms: Set(now_ms),
            fired_at_ms: Set(None),
            ..Default::default()
        }
        .insert(self.orm())
        .await?;
        Ok(inserted.into())
    }

    /// 列出当前用户在当前会话内尚未触发的定时提醒（按触发时间升序）。
    pub async fn list_pending_ai_reminders(
        &self,
        platform: &str,
        scope_type: &str,
        group_id: Option<&str>,
        user_id: &str,
        limit: u64,
    ) -> Result<Vec<AiReminderRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let mut query = ai_reminders::Entity::find()
            .filter(ai_reminders::Column::Platform.eq(platform))
            .filter(ai_reminders::Column::ScopeType.eq(scope_type))
            .filter(ai_reminders::Column::UserId.eq(user_id))
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING));
        query = match group_id {
            Some(gid) => query.filter(ai_reminders::Column::GroupId.eq(gid)),
            None => query.filter(ai_reminders::Column::GroupId.is_null()),
        };
        let rows = query
            .order_by_asc(ai_reminders::Column::FireAtMs)
            .order_by_asc(ai_reminders::Column::Id)
            .limit(limit.clamp(1, 50))
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// 取消当前用户在当前会话内的一条待触发提醒；非本人、跨群或已触发的提醒不会被修改。
    pub async fn cancel_ai_reminder(
        &self,
        id: i64,
        platform: &str,
        scope_type: &str,
        group_id: Option<&str>,
        user_id: &str,
    ) -> Result<bool> {
        if !self.is_ai_module_installed().await? {
            return Ok(false);
        }
        let mut query = ai_reminders::Entity::update_many()
            .set(ai_reminders::ActiveModel {
                status: Set(REMINDER_STATUS_CANCELLED.to_owned()),
                ..Default::default()
            })
            .filter(ai_reminders::Column::Id.eq(id))
            .filter(ai_reminders::Column::Platform.eq(platform))
            .filter(ai_reminders::Column::ScopeType.eq(scope_type))
            .filter(ai_reminders::Column::UserId.eq(user_id))
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING));
        query = match group_id {
            Some(gid) => query.filter(ai_reminders::Column::GroupId.eq(gid)),
            None => query.filter(ai_reminders::Column::GroupId.is_null()),
        };
        let result = query.exec(self.orm()).await?;
        Ok(result.rows_affected > 0)
    }

    /// 扫描已到期的待触发提醒（供后台定时提醒投递循环顺序处理）。
    pub async fn list_due_ai_reminders(
        &self,
        now_ms: i64,
        limit: u64,
    ) -> Result<Vec<AiReminderRecord>> {
        if !self.is_ai_module_installed().await? {
            return Ok(Vec::new());
        }
        let rows = ai_reminders::Entity::find()
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING))
            .filter(ai_reminders::Column::FireAtMs.lte(now_ms))
            .order_by_asc(ai_reminders::Column::FireAtMs)
            .order_by_asc(ai_reminders::Column::Id)
            .limit(limit.clamp(1, 50))
            .all(self.orm())
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// 将指定待触发提醒标记为已送达。
    pub async fn mark_ai_reminder_fired(&self, id: i64, fired_at_ms: i64) -> Result<bool> {
        if !self.is_ai_module_installed().await? {
            return Ok(false);
        }
        let result = ai_reminders::Entity::update_many()
            .set(ai_reminders::ActiveModel {
                status: Set(REMINDER_STATUS_FIRED.to_owned()),
                fired_at_ms: Set(Some(fired_at_ms)),
                error_message: Set(None),
                ..Default::default()
            })
            .filter(ai_reminders::Column::Id.eq(id))
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING))
            .exec(self.orm())
            .await?;
        Ok(result.rows_affected > 0)
    }

    /// 将指定待触发提醒标记为投递失败或超时过期。
    pub async fn mark_ai_reminder_failed(
        &self,
        id: i64,
        fired_at_ms: i64,
        error: &str,
    ) -> Result<bool> {
        if !self.is_ai_module_installed().await? {
            return Ok(false);
        }
        let msg = truncate_bytes(error.trim(), 1024);
        let result = ai_reminders::Entity::update_many()
            .set(ai_reminders::ActiveModel {
                status: Set(REMINDER_STATUS_FAILED.to_owned()),
                fired_at_ms: Set(Some(fired_at_ms)),
                error_message: Set((!msg.is_empty()).then_some(msg)),
                ..Default::default()
            })
            .filter(ai_reminders::Column::Id.eq(id))
            .filter(ai_reminders::Column::Status.eq(REMINDER_STATUS_PENDING))
            .exec(self.orm())
            .await?;
        Ok(result.rows_affected > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_group_reminder(user_id: &str, group_id: &str, fire_at_ms: i64) -> NewAiReminder {
        NewAiReminder {
            platform: "onebot".into(),
            instance_id: "10000".into(),
            bot_id: "10000".into(),
            scope_type: "group".into(),
            group_id: Some(group_id.into()),
            user_id: user_id.into(),
            user_name: "漂泊者".into(),
            content: "记得领体力".into(),
            fire_at_ms,
        }
    }

    #[tokio::test]
    async fn reminders_enforce_scope_isolation_quotas_and_lifecycle_transitions() {
        let db = crate::test_support::test_db(2).await;
        let now_ms = 1_795_540_000_000_i64;

        let created = db
            .create_ai_reminder(sample_group_reminder("20001", "30001", now_ms + 60_000))
            .await
            .unwrap();
        assert_eq!(created.status, REMINDER_STATUS_PENDING);

        // 另一位群友和隔壁群都无法取消这条提醒。
        assert!(
            !db.cancel_ai_reminder(created.id, "onebot", "group", Some("30001"), "20002")
                .await
                .unwrap()
        );
        assert!(
            !db.cancel_ai_reminder(created.id, "onebot", "group", Some("30002"), "20001")
                .await
                .unwrap()
        );

        // 本人在同群可查询并取消。
        let pending = db
            .list_pending_ai_reminders("onebot", "group", Some("30001"), "20001", 20)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, created.id);
        assert!(
            db.cancel_ai_reminder(created.id, "onebot", "group", Some("30001"), "20001")
                .await
                .unwrap()
        );
        assert!(
            db.list_pending_ai_reminders("onebot", "group", Some("30001"), "20001", 20)
                .await
                .unwrap()
                .is_empty()
        );

        // 到期扫描与已触发流转。
        let due_one = db
            .create_ai_reminder(sample_group_reminder("20001", "30001", now_ms - 1_000))
            .await
            .unwrap();
        let future_one = db
            .create_ai_reminder(sample_group_reminder("20001", "30001", now_ms + 300_000))
            .await
            .unwrap();
        let due = db.list_due_ai_reminders(now_ms, 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, due_one.id);
        assert!(db.mark_ai_reminder_fired(due_one.id, now_ms).await.unwrap());
        assert!(
            db.list_due_ai_reminders(now_ms, 10)
                .await
                .unwrap()
                .is_empty()
        );

        // 单用户配额上限校验（已存在 1 条 future_one，再创建 9 条达到 10 条上限，第 11 条被拒绝）。
        for idx in 1..MAX_PENDING_REMINDERS_PER_USER {
            db.create_ai_reminder(sample_group_reminder(
                "20001",
                "30001",
                now_ms + 60_000 * (idx as i64 + 10),
            ))
            .await
            .unwrap();
        }
        let overflow = db
            .create_ai_reminder(sample_group_reminder("20001", "30001", now_ms + 9_999_999))
            .await;
        assert!(overflow.is_err());
        assert!(
            db.mark_ai_reminder_failed(future_one.id, now_ms, "测试失败")
                .await
                .unwrap()
        );

        db.shutdown().await.unwrap();
    }
}
