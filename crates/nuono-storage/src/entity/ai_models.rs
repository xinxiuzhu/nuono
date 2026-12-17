use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "nuono_ai_models")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub provider_id: i64,
    pub name: String,
    pub model_id: String,
    pub capability: String,
    pub enabled: bool,
    pub protocol_override: Option<String>,
    pub reasoning_effort: Option<String>,
    pub supports_vision: bool,
    pub supports_audio: bool,
    pub supports_video: bool,
    pub supports_tools: bool,
    pub max_concurrency: Option<i32>,
    pub context_window: Option<i32>,
    pub created_at: Option<crate::clock::UtcMillis>,
    pub updated_at: Option<crate::clock::UtcMillis>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
