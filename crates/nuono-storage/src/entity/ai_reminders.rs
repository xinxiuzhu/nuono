//! AI Agent 轻量定时提醒表实体（`nuono_ai_reminders`）。

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "nuono_ai_reminders")]
pub struct Model {
    #[sea_orm(primary_key)]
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

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
