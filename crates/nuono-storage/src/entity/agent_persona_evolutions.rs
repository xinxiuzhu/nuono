//! 按角色与作用域隔离的人格自我演化层表实体（`nuono_agent_persona_evolutions`）。
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "nuono_agent_persona_evolutions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub persona_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub scope_type: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub scope_key: String,
    pub notes: String,
    pub version: i64,
    pub locked: bool,
    pub history_json: String,
    pub source_fingerprint: String,
    pub updated_at: crate::clock::UtcMillis,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
