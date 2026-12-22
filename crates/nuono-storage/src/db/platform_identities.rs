//! 外部聊天平台用户身份绑定、网站注册原地转正（分支 A）与已登录绑定/合并（分支 B/C/D）。

mod binding;
mod manage;
#[cfg(test)]
mod tests;

use nuono_domain::{BotIdentity, IdentityKind, IdentityRef};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
    sea_query::{Expr, ExprTrait},
};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::Database;
#[cfg(test)]
use super::account_state::challenges;
use super::users::new_shadow_user_active_model;
use crate::{
    entity::users,
    error::{NuonoError, Result},
};

const BINDING_TTL_MS: i64 = 300_000;
const MAX_RECENT_REQUESTS: u64 = 5;
const CHALLENGE_RETENTION_MS: i64 = 86_400_000;

pub(crate) mod identities {
    use sea_orm::entity::prelude::*;
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "nuono_platform_identities")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub platform: String,
        pub namespace: String,
        pub identity_kind: String,
        pub native_user_id: String,
        pub user_id: i64,
        pub verified_at_ms: Option<i64>,
        pub revision: i64,
        pub created_at_ms: i64,
        pub updated_at_ms: i64,
    }
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Serialize, Deserialize)]
struct BindingContext {
    /// 可选的限定机器人：为空时允许任意在线机器人接收口令，身份由收到的事件直接提供。
    #[serde(default)]
    bot: Option<BotIdentity>,
    expected_sender: Option<IdentityRef>,
    /// 聊天侧核验后记录的发送者身份（分支 B 下尚未入库时不提前创建占位账号）。
    #[serde(default)]
    observed_sender: Option<IdentityRef>,
}

/// 已验证的外部平台身份视图（整型 ID 与版本号均以无损十进制字符串序列化）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct PlatformIdentityView {
    pub id: String,
    pub platform: String,
    pub namespace: String,
    pub identity_kind: String,
    pub native_user_id: String,
    pub revision: String,
}
impl From<identities::Model> for PlatformIdentityView {
    fn from(row: identities::Model) -> Self {
        Self {
            id: row.id.to_string(),
            platform: row.platform,
            namespace: row.namespace,
            identity_kind: row.identity_kind,
            native_user_id: row.native_user_id,
            revision: row.revision.to_string(),
        }
    }
}

/// 面向站长与管理员的全局平台身份视图，汇总每个已验证身份所属站点账号及生效聊天权限。
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct AccountPlatformIdentityView {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub user_role: String,
    pub user_status: String,
    pub platform: String,
    pub namespace: String,
    pub identity_kind: String,
    pub native_user_id: String,
    pub revision: String,
    pub verified_at_ms: Option<String>,
    pub chat_permission: String,
}

/// 平台身份绑定或注册认领请求视图（收到候选平台身份后，仍须在发起操作的原端确认）。
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PlatformBindingView {
    pub id: String,
    pub state: String,
    pub expires_at_ms: String,
    pub candidate: Option<PlatformIdentityView>,
    pub data_claim_plan: Option<serde_json::Value>,
    pub data_claim_digest: Option<String>,
}

/// 发起平台身份绑定或注册认领后的响应（一次性验证口令 `command` 仅在签发时返回一次）。
#[derive(Serialize, utoipa::ToSchema)]
pub struct PlatformBindingIssued {
    pub request: PlatformBindingView,
    pub command: String,
}

impl PlatformBindingIssued {
    /// 按当前系统核心指令前缀重写一次性绑定口令（与纯聊天 `绑定` 指令保持同一前缀）。
    #[must_use]
    pub fn with_command_prefix(mut self, prefix: &str) -> Self {
        let prefix = prefix.trim();
        if !prefix.is_empty()
            && let Some(rest) = self.command.strip_prefix("nuono ")
        {
            self.command = format!("{prefix} {rest}");
        }
        self
    }
}

pub(crate) fn identity_parts(identity: &IdentityRef) -> Result<(String, String, String, String)> {
    if *identity.kind() != IdentityKind::User {
        return Err(NuonoError::Validation("只能绑定平台用户身份".into()));
    }
    let fields = (
        identity.platform().as_str().to_owned(),
        identity
            .namespace()
            .map_or_else(String::new, |id| id.as_str().to_owned()),
        serde_json::to_string(identity.scheme())?,
        identity.value().as_str().to_owned(),
    );
    if fields.0.len() + fields.1.len() + fields.2.len() + fields.3.len() > 1024
        || [&fields.0, &fields.1, &fields.2, &fields.3]
            .iter()
            .any(|v| v.contains('\0'))
    {
        return Err(NuonoError::Validation("平台身份超出可存储范围".into()));
    }
    Ok(fields)
}

pub(crate) fn identity_query(
    identity: &IdentityRef,
) -> Result<sea_orm::Select<identities::Entity>> {
    let (platform, namespace, kind, native) = identity_parts(identity)?;
    Ok(identities::Entity::find()
        .filter(identities::Column::Platform.eq(platform))
        .filter(identities::Column::Namespace.eq(namespace))
        .filter(identities::Column::IdentityKind.eq(kind))
        .filter(identities::Column::NativeUserId.eq(native)))
}

fn synthetic_candidate_view(identity: &IdentityRef) -> Result<PlatformIdentityView> {
    let (platform, namespace, identity_kind, native_user_id) = identity_parts(identity)?;
    Ok(PlatformIdentityView {
        id: "0".into(),
        platform,
        namespace,
        identity_kind,
        native_user_id,
        revision: "1".into(),
    })
}

/// 将某条已绑定的平台身份从原正式账号解绑并回退到一条全新独立的 `shadow` 占位账号，
/// 既维持 `nuono_platform_identities.user_id NOT NULL` 强约束，又保留不可变的 `identity_id` 历史锚点。
pub(crate) async fn detach_identity_to_fresh_shadow_on(
    tx: &DatabaseTransaction,
    identity_id: i64,
    from_user_id: i64,
    expected_revision: Option<i64>,
    now: i64,
) -> Result<u64> {
    let fresh_shadow_id = users::orm::Entity::insert(new_shadow_user_active_model("", now))
        .exec(tx)
        .await?
        .last_insert_id;
    let mut update = identities::Entity::update_many()
        .col_expr(identities::Column::UserId, Expr::value(fresh_shadow_id))
        .col_expr(identities::Column::VerifiedAtMs, Expr::value(None::<i64>))
        .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
        .col_expr(
            identities::Column::Revision,
            Expr::col(identities::Column::Revision).add(1),
        )
        .filter(identities::Column::Id.eq(identity_id))
        .filter(identities::Column::UserId.eq(from_user_id));
    if let Some(revision) = expected_revision {
        update = update.filter(identities::Column::Revision.eq(revision));
    }
    let changed = update.exec(tx).await?.rows_affected;
    if changed == 0 {
        // 乐观锁未命中时回删刚插入的空占位行，避免留下孤儿记录。
        users::orm::Entity::delete_by_id(fresh_shadow_id)
            .exec(tx)
            .await?;
    }
    Ok(changed)
}

/// 账号删除时将其名下所有平台身份分别剥离至全新的独立占位账号（供 `account_store` 复用）。
pub(crate) async fn detach_all_identities_for_user_on(
    tx: &DatabaseTransaction,
    user_id: i64,
    now: i64,
) -> Result<()> {
    let rows = identities::Entity::find()
        .filter(identities::Column::UserId.eq(user_id))
        .order_by_asc(identities::Column::Id)
        .all(tx)
        .await?;
    for row in rows {
        detach_identity_to_fresh_shadow_on(tx, row.id, user_id, None, now).await?;
    }
    Ok(())
}

pub(super) fn qq_identity(qq: &str) -> Result<IdentityRef> {
    IdentityRef::new(
        nuono_domain::Platform::OneBot,
        IdentityKind::User,
        nuono_domain::IdentityScheme::Native,
        qq,
        None::<String>,
    )
    .map_err(|_| NuonoError::Validation("QQ 身份无效".into()))
}

pub(super) async fn identity_binding_on<C: ConnectionTrait>(
    conn: &C,
    user_id: i64,
    identity: &IdentityRef,
) -> Result<bool> {
    Ok(identity_query(identity)?
        .filter(identities::Column::UserId.eq(user_id))
        .filter(identities::Column::VerifiedAtMs.is_not_null())
        .one(conn)
        .await?
        .is_some())
}

pub(super) async fn qq_binding_on<C: ConnectionTrait>(
    conn: &C,
    user_id: i64,
    qq: &str,
) -> Result<bool> {
    identity_binding_on(conn, user_id, &qq_identity(qq)?).await
}
