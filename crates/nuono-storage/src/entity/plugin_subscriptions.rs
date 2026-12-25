use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, serde::Serialize)]
#[sea_orm(table_name = "nuono_plugin_subscriptions")]
pub struct Model {
    #[sea_orm(primary_key)]
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub id: i64,
    pub plugin_id: String,
    pub topic: String,
    pub subject_key: String,
    pub subject_label: String,
    #[serde(default, with = "nuono_domain::scalar::optional_i64_string")]
    pub group_id: Option<i64>,
    #[serde(default, with = "nuono_domain::scalar::optional_i64_string")]
    pub owner_user_id: Option<i64>,
    pub target_kind: String,
    pub platform: String,
    pub namespace: String,
    pub native_parent_id: String,
    pub native_target_id: String,
    pub preferred_instance_id: Option<String>,
    pub preferred_bot_id: Option<String>,
    pub enabled: bool,
    pub pause_reason: Option<String>,
    pub data_json: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub revision: i64,
    pub delivery_cursor: Option<String>,
    #[serde(default, with = "nuono_domain::scalar::optional_i64_string")]
    pub last_delivered_at_ms: Option<i64>,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub created_at_ms: i64,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub updated_at_ms: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
