//! 纯聊天跨平台账号双向绑定、账号视图查询与安全解绑。
//!
//! 流程采用三步双端握手（同时兼容群聊与私聊，防止群聊抢码）：
//! 1. 发起端（平台 A）签发 8 位防混淆绑定码（5 分钟有效、仅存 SHA-256 哈希）；
//! 2. 对端（平台 B）提交绑定码认领，仅登记待确认对端并返回 A 端身份、合并方向与 6 位确认码；
//! 3. 发起端（平台 A）本人发送确认码，在同一数据库事务内原子合并账号与插件数据并写入双方验证时间戳。

use nuono_domain::IdentityRef;
use rand::TryRng;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    sea_query::{Expr, ExprTrait},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    Database,
    account_merge::{merge_shadow_into_user_on, shadow_merge_plan_digest, shadow_merge_plan_on},
    account_state::{AuditEvent, append_audit_on, cancel_proofs_on, challenges},
    platform_identities::{
        PlatformIdentityView, detach_identity_to_fresh_shadow_on, identities, identity_parts,
        identity_query,
    },
};
use crate::{
    entity::users,
    error::{NuonoError, Result},
    identity_resolver::{
        is_non_human_identity, resolve_canonical_user_id_on, resolve_or_provision_on_tx,
    },
};

/// 绑定码与确认码有效期（5 分钟）。
pub const CHAT_BINDING_TTL_MS: i64 = 300_000;
/// 绑定码长度（8 位大写防混淆字母数字）。
pub const CHAT_BIND_CODE_LEN: usize = 8;
/// 确认码长度（6 位大写防混淆字母数字）。
pub const CHAT_CONFIRM_CODE_LEN: usize = 6;
/// 单账号 5 分钟内最多发起的绑定请求数。
const MAX_RECENT_CHAT_BINDINGS: u64 = 5;
/// 确认码允许的最大连续试错次数，达到上限自动作废本次绑定请求。
const MAX_CONFIRM_ATTEMPTS: i64 = 5;
/// 纯聊天绑定挑战模式标识（与 Web 控制台会话绑定区分）。
const CHAT_BINDING_MODE: &str = "chat_binding";
/// 防混淆字符集（去除 0/O/1/I/L）。
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// 两个活跃账号纯聊天绑定时的保留与合并方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatBindDirection {
    /// 双方均为游客账号，默认保留发起方账号（认领方并入发起方）。
    MergeCandidateIntoInitiator,
    /// 发起方为正式账号、认领方为游客账号，保留发起方正式账号。
    MergeShadowIntoInitiatorRegistered,
    /// 发起方为游客账号、认领方为正式账号，强制保留认领方正式账号。
    MergeInitiatorShadowIntoCandidateRegistered,
}

/// 发起纯聊天绑定后签发的一次性绑定码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatBindingIssued {
    pub challenge_id: String,
    pub bind_code: String,
    pub expires_in_secs: i64,
}

/// 另一平台认领绑定码后的待确认预览与确认码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatBindingClaimed {
    pub challenge_id: String,
    pub confirm_code: String,
    pub expires_in_secs: i64,
    pub initiator_identity: IdentityRef,
    pub initiator_nickname: Option<String>,
    pub initiator_account_kind: String,
    pub initiator_username: Option<String>,
    pub initiator_identity_count: usize,
    pub candidate_identity: IdentityRef,
    pub candidate_account_kind: String,
    pub candidate_username: Option<String>,
    pub candidate_identity_count: usize,
    pub direction: ChatBindDirection,
    pub affected_plugins: Vec<String>,
}

/// 发起端二次确认并完成原子合并后的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatBindingConfirmed {
    pub kept_user_id: i64,
    pub merged_user_id: i64,
    pub kept_account_kind: String,
    pub kept_username: Option<String>,
    pub direction: ChatBindDirection,
    pub bound_identities: Vec<PlatformIdentityView>,
    pub merged_steps: usize,
}

/// 当前聊天用户在框架内的账号概览与已绑定平台列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatAccountOverview {
    pub user_id: i64,
    pub account_kind: String,
    pub username: Option<String>,
    pub role: String,
    pub current_identity_id: i64,
    pub identities: Vec<PlatformIdentityView>,
    pub has_pending_binding: bool,
}

/// 纯聊天解绑成功后的返回信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatUnboundIdentity {
    pub unbound: PlatformIdentityView,
    pub remaining_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatBindingContext {
    mode: String,
    initiator_identity_id: i64,
    initiator_identity: IdentityRef,
    #[serde(default)]
    initiator_nickname: Option<String>,
    #[serde(default)]
    candidate_identity: Option<IdentityRef>,
    #[serde(default)]
    candidate_nickname: Option<String>,
    #[serde(default)]
    confirm_code_hash: Option<String>,
    #[serde(default)]
    merge_plan_digest: Option<String>,
}

/// 规范化用户输入或生成的绑定码/确认码（去空白与连字符、转大写并校验字符集与长度）。
#[must_use]
pub fn normalize_chat_code(raw: &str, expected_len: usize) -> Option<String> {
    let normalized: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    if normalized.len() != expected_len {
        return None;
    }
    normalized
        .as_bytes()
        .iter()
        .all(|byte| CODE_ALPHABET.contains(byte))
        .then_some(normalized)
}

fn generate_unambiguous_code(len: usize) -> Result<String> {
    let mut out = String::with_capacity(len);
    let alphabet_len = CODE_ALPHABET.len();
    let rejection_limit = (256 / alphabet_len) * alphabet_len;
    let mut buf = [0_u8; 32];
    while out.len() < len {
        rand::rngs::SysRng
            .try_fill_bytes(&mut buf)
            .map_err(|e| NuonoError::Internal(format!("系统随机数不可用: {e}")))?;
        for &byte in &buf {
            if usize::from(byte) < rejection_limit {
                out.push(CODE_ALPHABET[usize::from(byte) % alphabet_len] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn bind_token_hash(normalized_code: &str) -> Vec<u8> {
    Sha256::digest(format!("chat_bind:v1:{normalized_code}").as_bytes()).to_vec()
}

fn confirm_token_hash_hex(normalized_code: &str) -> String {
    hex::encode(Sha256::digest(
        format!("chat_confirm:v1:{normalized_code}").as_bytes(),
    ))
}

fn constant_time_eq_bytes(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn parse_chat_context(raw: &str) -> Option<ChatBindingContext> {
    let context: ChatBindingContext = serde_json::from_str(raw).ok()?;
    (context.mode == CHAT_BINDING_MODE).then_some(context)
}

fn resolve_merge_direction(
    initiator_user: &users::orm::Model,
    candidate_user: &users::orm::Model,
) -> Result<(i64, i64, ChatBindDirection)> {
    match (
        initiator_user.account_kind.as_str(),
        candidate_user.account_kind.as_str(),
    ) {
        (users::ACCOUNT_KIND_SHADOW, users::ACCOUNT_KIND_SHADOW) => Ok((
            candidate_user.id,
            initiator_user.id,
            ChatBindDirection::MergeCandidateIntoInitiator,
        )),
        (users::ACCOUNT_KIND_REGISTERED, users::ACCOUNT_KIND_SHADOW) => Ok((
            candidate_user.id,
            initiator_user.id,
            ChatBindDirection::MergeShadowIntoInitiatorRegistered,
        )),
        (users::ACCOUNT_KIND_SHADOW, users::ACCOUNT_KIND_REGISTERED) => Ok((
            initiator_user.id,
            candidate_user.id,
            ChatBindDirection::MergeInitiatorShadowIntoCandidateRegistered,
        )),
        _ => Err(NuonoError::Conflict(
            "双方均已注册为正式 Web 账号，涉及密码与权限校验，请前往 Web 控制台使用账号合并功能"
                .into(),
        )),
    }
}

async fn visible_identities_for_user_on<C: ConnectionTrait>(
    conn: &C,
    user_id: i64,
    account_kind: &str,
    current_identity_id: Option<i64>,
) -> Result<Vec<identities::Model>> {
    let mut rows = identities::Entity::find()
        .filter(identities::Column::UserId.eq(user_id))
        .order_by_asc(identities::Column::Id)
        .all(conn)
        .await?;
    if account_kind == users::ACCOUNT_KIND_SHADOW {
        rows.retain(|row| Some(row.id) == current_identity_id || row.verified_at_ms.is_some());
    } else {
        rows.retain(|row| row.verified_at_ms.is_some());
    }
    Ok(rows)
}

async fn cancel_active_chat_bindings_for_identity_on(
    tx: &DatabaseTransaction,
    requester_user_id: i64,
    identity_id: i64,
    now: i64,
) -> Result<u64> {
    let rows = challenges::Entity::find()
        .filter(challenges::Column::RequesterUserId.eq(requester_user_id))
        .filter(challenges::Column::Purpose.eq("platform_binding"))
        .filter(challenges::Column::SessionId.is_null())
        .filter(challenges::Column::State.is_in(["pending", "candidate"]))
        .all(tx)
        .await?;
    let mut cancelled = 0_u64;
    for row in rows {
        let Some(context) = parse_chat_context(&row.context_json) else {
            continue;
        };
        if context.initiator_identity_id != identity_id {
            continue;
        }
        let updated = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("cancelled"))
            .col_expr(
                challenges::Column::Revision,
                Expr::col(challenges::Column::Revision).add(1),
            )
            .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
            .filter(challenges::Column::Id.eq(&row.id))
            .filter(challenges::Column::Revision.eq(row.revision))
            .exec(tx)
            .await?;
        cancelled += updated.rows_affected;
    }
    Ok(cancelled)
}

async fn mark_identity_verified_on(
    tx: &DatabaseTransaction,
    identity_id: i64,
    target_user_id: i64,
    now: i64,
) -> Result<()> {
    let Some(row) = identities::Entity::find_by_id(identity_id).one(tx).await? else {
        return Ok(());
    };
    if row.user_id != target_user_id {
        return Ok(());
    }
    let verified_at = row.verified_at_ms.unwrap_or(now);
    identities::Entity::update_many()
        .col_expr(identities::Column::VerifiedAtMs, Expr::value(verified_at))
        .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
        .col_expr(
            identities::Column::Revision,
            Expr::col(identities::Column::Revision).add(1),
        )
        .filter(identities::Column::Id.eq(identity_id))
        .filter(identities::Column::UserId.eq(target_user_id))
        .exec(tx)
        .await?;
    Ok(())
}

impl Database {
    /// 发起纯聊天跨平台绑定，签发 8 位防混淆一次性绑定码（5 分钟有效）。
    ///
    /// # Errors
    /// 若身份非法或非真人、账号已停用、短期内请求过于频繁或数据库事务失败，则返回错误。
    pub async fn begin_chat_binding(
        &self,
        initiator: &IdentityRef,
        nickname: Option<&str>,
    ) -> Result<ChatBindingIssued> {
        identity_parts(initiator)?;
        if is_non_human_identity(initiator) {
            return Err(NuonoError::Validation("只能绑定真实用户平台身份".into()));
        }
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;
        let resolved = resolve_or_provision_on_tx(&tx, initiator, nickname).await?;
        crate::group_authorizations::lock_accounts(&tx, &[resolved.user_id]).await?;
        let user = users::orm::Entity::find_by_id(resolved.user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("当前账号不存在".into()))?;
        if user.status != "active" {
            return Err(NuonoError::PermissionDenied(
                "当前账号已停用，无法发起绑定".into(),
            ));
        }

        let recent = challenges::Entity::find()
            .filter(challenges::Column::RequesterUserId.eq(user.id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .filter(challenges::Column::CreatedAtMs.gt(now - CHAT_BINDING_TTL_MS))
            .count(&tx)
            .await?;
        if recent >= MAX_RECENT_CHAT_BINDINGS {
            return Err(NuonoError::Conflict("绑定请求过于频繁，请稍后再试".into()));
        }

        // 同一发起身份同时只保留一个待处理绑定请求，避免旧码与新码互相混淆。
        cancel_active_chat_bindings_for_identity_on(&tx, user.id, resolved.identity_id, now)
            .await?;

        let clean_nickname = nickname
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let context_json = serde_json::to_string(&ChatBindingContext {
            mode: CHAT_BINDING_MODE.to_owned(),
            initiator_identity_id: resolved.identity_id,
            initiator_identity: initiator.clone(),
            initiator_nickname: clean_nickname,
            candidate_identity: None,
            candidate_nickname: None,
            confirm_code_hash: None,
            merge_plan_digest: None,
        })?;

        let mut inserted_code = None;
        let challenge_id = uuid::Uuid::new_v4().to_string();
        for _ in 0..3 {
            let code = generate_unambiguous_code(CHAT_BIND_CODE_LEN)?;
            let hash = bind_token_hash(&code);
            let exists = challenges::Entity::find()
                .filter(challenges::Column::TokenHash.eq(hash.clone()))
                .one(&tx)
                .await?;
            if exists.is_some() {
                continue;
            }
            challenges::ActiveModel {
                id: Set(challenge_id.clone()),
                purpose: Set("platform_binding".into()),
                requester_user_id: Set(Some(user.id)),
                subject_user_id: Set(Some(user.id)),
                subject_auth_epoch: Set(Some(user.auth_epoch)),
                session_id: Set(None),
                token_hash: Set(hash),
                context_json: Set(context_json.clone()),
                candidate_identity_id: Set(None),
                state: Set("pending".into()),
                attempts: Set(0),
                expires_at_ms: Set(now + CHAT_BINDING_TTL_MS),
                consumed_at_ms: Set(None),
                revision: Set(1),
                created_at_ms: Set(now),
                updated_at_ms: Set(now),
            }
            .insert(&tx)
            .await?;
            inserted_code = Some(code);
            break;
        }
        let bind_code =
            inserted_code.ok_or_else(|| NuonoError::Internal("生成绑定码失败，请重试".into()))?;

        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(user.id),
                actor_plugin_id: None,
                action: "identity.chat_binding_started",
                result: "success",
                subject_user_id: Some(user.id),
                group_id: None,
                operation_id: Some(&challenge_id),
                details: serde_json::json!({
                    "initiator_identity_id": resolved.identity_id.to_string(),
                }),
            },
        )
        .await?;
        tx.commit().await?;

        Ok(ChatBindingIssued {
            challenge_id,
            bind_code,
            expires_in_secs: CHAT_BINDING_TTL_MS / 1000,
        })
    }

    /// 在另一平台认领绑定码：只登记待确认对端并返回合并预览与 6 位确认码，绝不在此步骤直接合并。
    ///
    /// # Errors
    /// 若绑定码格式无效、已过期、已被占用、属于同一账号、双方均为正式账号或数据库事务失败，则返回错误。
    pub async fn claim_chat_binding(
        &self,
        raw_bind_code: &str,
        candidate: &IdentityRef,
        nickname: Option<&str>,
    ) -> Result<ChatBindingClaimed> {
        identity_parts(candidate)?;
        if is_non_human_identity(candidate) {
            return Err(NuonoError::Validation("只能绑定真实用户平台身份".into()));
        }
        let code = normalize_chat_code(raw_bind_code, CHAT_BIND_CODE_LEN)
            .ok_or_else(|| NuonoError::Validation("绑定码格式无效，应为 8 位字母或数字".into()))?;
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;

        let mut query = challenges::Entity::find()
            .filter(challenges::Column::TokenHash.eq(bind_token_hash(&code)))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .filter(challenges::Column::SessionId.is_null());
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let Some(row) = query.one(&tx).await? else {
            return Err(NuonoError::NotFound(
                "绑定码无效或已过期，请重新发起".into(),
            ));
        };
        let Some(mut context) = parse_chat_context(&row.context_json) else {
            return Err(NuonoError::NotFound(
                "绑定码无效或已过期，请重新发起".into(),
            ));
        };

        if now >= row.expires_at_ms {
            if matches!(row.state.as_str(), "pending" | "candidate") {
                challenges::Entity::update_many()
                    .col_expr(challenges::Column::State, Expr::value("expired"))
                    .col_expr(
                        challenges::Column::Revision,
                        Expr::col(challenges::Column::Revision).add(1),
                    )
                    .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
                    .filter(challenges::Column::Id.eq(&row.id))
                    .filter(challenges::Column::Revision.eq(row.revision))
                    .exec(&tx)
                    .await?;
                tx.commit().await?;
            }
            return Err(NuonoError::Conflict("绑定码已过期，请重新发起".into()));
        }

        match row.state.as_str() {
            "pending" => {}
            "candidate" => {
                if context.candidate_identity.as_ref() == Some(candidate) {
                    return Err(NuonoError::Conflict(
                        "你已认领过该绑定码，请回到发起平台发送确认指令完成绑定".into(),
                    ));
                }
                return Err(NuonoError::Conflict(
                    "该绑定码已被他人尝试领取，疑似泄露，请回发起平台取消后重新获取".into(),
                ));
            }
            _ => {
                return Err(NuonoError::Conflict("绑定码已失效，请重新发起".into()));
            }
        }

        if &context.initiator_identity == candidate {
            return Err(NuonoError::Validation(
                "不能在同一个平台身份上认领自己的绑定码，请换到另一平台发送".into(),
            ));
        }

        let initiator_identity_row = identities::Entity::find_by_id(context.initiator_identity_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("发起方平台身份已失效，请重新发起".into()))?;
        let initiator_user_id =
            resolve_canonical_user_id_on(&tx, initiator_identity_row.user_id).await?;
        let candidate_resolved = resolve_or_provision_on_tx(&tx, candidate, nickname).await?;
        let candidate_user_id = candidate_resolved.user_id;

        if initiator_user_id == candidate_user_id {
            return Err(NuonoError::Conflict(
                "两个平台身份已经属于同一个账号，无需重复绑定".into(),
            ));
        }

        // 按账号 ID 升序加排他锁，消除并发互绑死锁。
        crate::group_authorizations::lock_accounts(&tx, &[initiator_user_id, candidate_user_id])
            .await?;

        let initiator_user = users::orm::Entity::find_by_id(initiator_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("发起方账号不存在".into()))?;
        let candidate_user = users::orm::Entity::find_by_id(candidate_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("当前账号不存在".into()))?;
        if initiator_user.status != "active" || candidate_user.status != "active" {
            return Err(NuonoError::PermissionDenied(
                "账号已停用或状态异常，无法完成绑定".into(),
            ));
        }

        let (source_user_id, target_user_id, direction) =
            resolve_merge_direction(&initiator_user, &candidate_user)?;

        let plugin_plan =
            shadow_merge_plan_on(&tx, source_user_id, target_user_id, &row.id).await?;
        let plan_digest = shadow_merge_plan_digest(&plugin_plan)?;
        let affected_plugins = plugin_plan
            .as_object()
            .map_or_default(|items| items.keys().cloned().collect::<Vec<_>>());

        let initiator_identities = visible_identities_for_user_on(
            &tx,
            initiator_user.id,
            &initiator_user.account_kind,
            Some(context.initiator_identity_id),
        )
        .await?;
        let candidate_identities = visible_identities_for_user_on(
            &tx,
            candidate_user.id,
            &candidate_user.account_kind,
            Some(candidate_resolved.identity_id),
        )
        .await?;

        let confirm_code = generate_unambiguous_code(CHAT_CONFIRM_CODE_LEN)?;
        context.candidate_identity = Some(candidate.clone());
        context.candidate_nickname = nickname
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        context.confirm_code_hash = Some(confirm_token_hash_hex(&confirm_code));
        context.merge_plan_digest = Some(plan_digest);

        let updated = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("candidate"))
            .col_expr(
                challenges::Column::CandidateIdentityId,
                Expr::value(Some(candidate_resolved.identity_id)),
            )
            .col_expr(
                challenges::Column::ContextJson,
                Expr::value(serde_json::to_string(&context)?),
            )
            .col_expr(
                challenges::Column::ExpiresAtMs,
                Expr::value(now + CHAT_BINDING_TTL_MS),
            )
            .col_expr(
                challenges::Column::Revision,
                Expr::col(challenges::Column::Revision).add(1),
            )
            .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
            .filter(challenges::Column::Id.eq(&row.id))
            .filter(challenges::Column::State.eq("pending"))
            .filter(challenges::Column::Revision.eq(row.revision))
            .exec(&tx)
            .await?;
        if updated.rows_affected != 1 {
            return Err(NuonoError::Conflict("绑定状态已变化，请重试".into()));
        }

        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(candidate_user.id),
                actor_plugin_id: None,
                action: "identity.chat_binding_claimed",
                result: "success",
                subject_user_id: Some(initiator_user.id),
                group_id: None,
                operation_id: Some(&row.id),
                details: serde_json::json!({
                    "initiator_identity_id": context.initiator_identity_id.to_string(),
                    "candidate_identity_id": candidate_resolved.identity_id.to_string(),
                    "affected_plugins": affected_plugins,
                }),
            },
        )
        .await?;
        tx.commit().await?;

        Ok(ChatBindingClaimed {
            challenge_id: row.id,
            confirm_code,
            expires_in_secs: CHAT_BINDING_TTL_MS / 1000,
            initiator_identity: context.initiator_identity,
            initiator_nickname: context.initiator_nickname,
            initiator_account_kind: initiator_user.account_kind,
            initiator_username: initiator_user.username,
            initiator_identity_count: initiator_identities.len(),
            candidate_identity: candidate.clone(),
            candidate_account_kind: candidate_user.account_kind,
            candidate_username: candidate_user.username,
            candidate_identity_count: candidate_identities.len(),
            direction,
            affected_plugins,
        })
    }

    /// 发起端本人发送 6 位确认码，在同一事务内原子完成跨平台账号合并并标记双方平台身份已验证。
    ///
    /// # Errors
    /// 若确认码无效/不匹配/超次作废、请求不存在或过期、发送者非原发起方、预览后插件数据已变化或合并事务失败，则返回错误。
    pub async fn confirm_chat_binding(
        &self,
        raw_confirm_code: &str,
        sender: &IdentityRef,
    ) -> Result<ChatBindingConfirmed> {
        identity_parts(sender)?;
        if is_non_human_identity(sender) {
            return Err(NuonoError::Validation("只能确认真实用户平台身份".into()));
        }
        let code = normalize_chat_code(raw_confirm_code, CHAT_CONFIRM_CODE_LEN)
            .ok_or_else(|| NuonoError::Validation("确认码格式无效，应为 6 位字母或数字".into()))?;
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;

        let Some(sender_identity_row) = identity_query(sender)?.one(&tx).await? else {
            return Err(NuonoError::NotFound(
                "当前平台没有待确认的绑定请求，请先发起绑定".into(),
            ));
        };
        let initiator_user_id =
            resolve_canonical_user_id_on(&tx, sender_identity_row.user_id).await?;

        let mut query = challenges::Entity::find()
            .filter(challenges::Column::RequesterUserId.eq(initiator_user_id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .filter(challenges::Column::SessionId.is_null())
            .filter(challenges::Column::State.eq("candidate"))
            .order_by_desc(challenges::Column::UpdatedAtMs);
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        let candidates = query.all(&tx).await?;
        let matched = candidates.into_iter().find_map(|row| {
            let context = parse_chat_context(&row.context_json)?;
            (context.initiator_identity_id == sender_identity_row.id
                && &context.initiator_identity == sender)
                .then_some((row, context))
        });
        let Some((row, context)) = matched else {
            return Err(NuonoError::NotFound(
                "当前平台没有待确认的绑定请求，请确认已在另一平台发送绑定码且回到原发起平台确认"
                    .into(),
            ));
        };

        if now >= row.expires_at_ms {
            challenges::Entity::update_many()
                .col_expr(challenges::Column::State, Expr::value("expired"))
                .col_expr(
                    challenges::Column::Revision,
                    Expr::col(challenges::Column::Revision).add(1),
                )
                .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
                .filter(challenges::Column::Id.eq(&row.id))
                .filter(challenges::Column::Revision.eq(row.revision))
                .exec(&tx)
                .await?;
            tx.commit().await?;
            return Err(NuonoError::Conflict("绑定确认已过期，请重新发起".into()));
        }

        let expected_hash = context
            .confirm_code_hash
            .as_deref()
            .ok_or_else(|| NuonoError::Conflict("绑定请求缺少确认凭据，请重新发起".into()))?;
        let provided_hash = confirm_token_hash_hex(&code);
        if !constant_time_eq_bytes(expected_hash.as_bytes(), provided_hash.as_bytes()) {
            let next_attempts = row.attempts + 1;
            let next_state = if next_attempts >= MAX_CONFIRM_ATTEMPTS {
                "cancelled"
            } else {
                "candidate"
            };
            challenges::Entity::update_many()
                .col_expr(challenges::Column::Attempts, Expr::value(next_attempts))
                .col_expr(challenges::Column::State, Expr::value(next_state))
                .col_expr(
                    challenges::Column::Revision,
                    Expr::col(challenges::Column::Revision).add(1),
                )
                .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
                .filter(challenges::Column::Id.eq(&row.id))
                .filter(challenges::Column::Revision.eq(row.revision))
                .exec(&tx)
                .await?;
            tx.commit().await?;
            if next_attempts >= MAX_CONFIRM_ATTEMPTS {
                return Err(NuonoError::Conflict(
                    "确认码错误次数过多，本次绑定请求已自动作废，请重新发起".into(),
                ));
            }
            return Err(NuonoError::Validation(
                "确认码不正确，请核对另一平台收到的 6 位确认码".into(),
            ));
        }

        let candidate_identity_id = row
            .candidate_identity_id
            .ok_or_else(|| NuonoError::Conflict("待确认对端身份缺失，请重新发起".into()))?;
        let candidate_identity_row = identities::Entity::find_by_id(candidate_identity_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("待确认对端身份已失效，请重新发起".into()))?;

        let initiator_user_id =
            resolve_canonical_user_id_on(&tx, sender_identity_row.user_id).await?;
        let candidate_user_id =
            resolve_canonical_user_id_on(&tx, candidate_identity_row.user_id).await?;
        if initiator_user_id == candidate_user_id {
            return Err(NuonoError::Conflict(
                "两个平台身份已经属于同一个账号，无需重复绑定".into(),
            ));
        }

        crate::group_authorizations::lock_accounts(&tx, &[initiator_user_id, candidate_user_id])
            .await?;

        let initiator_user = users::orm::Entity::find_by_id(initiator_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("发起方账号不存在".into()))?;
        let candidate_user = users::orm::Entity::find_by_id(candidate_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("对端账号不存在".into()))?;
        if initiator_user.status != "active" || candidate_user.status != "active" {
            return Err(NuonoError::PermissionDenied(
                "账号已停用或状态异常，无法完成绑定".into(),
            ));
        }

        let (source_user_id, target_user_id, direction) =
            resolve_merge_direction(&initiator_user, &candidate_user)?;

        // 复核插件合并计划摘要，防止预览之后、确认之前插件数据发生变化。
        let fresh_plan = shadow_merge_plan_on(&tx, source_user_id, target_user_id, &row.id).await?;
        if let Some(expected_digest) = context.merge_plan_digest.as_deref()
            && shadow_merge_plan_digest(&fresh_plan)? != expected_digest
        {
            return Err(NuonoError::Conflict(
                "待合并数据在预览后已变化，请重新发起绑定".into(),
            ));
        }

        // 先以乐观锁将本次挑战标记为 consumed，再执行合并，避免合并流程内部取消源账号未完成挑战时误伤当前记录。
        let consumed = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("consumed"))
            .col_expr(challenges::Column::ConsumedAtMs, Expr::value(now))
            .col_expr(
                challenges::Column::Revision,
                Expr::col(challenges::Column::Revision).add(1),
            )
            .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
            .filter(challenges::Column::Id.eq(&row.id))
            .filter(challenges::Column::State.eq("candidate"))
            .filter(challenges::Column::Revision.eq(row.revision))
            .exec(&tx)
            .await?;
        if consumed.rows_affected != 1 {
            return Err(NuonoError::Conflict("绑定请求状态已变化，请重试".into()));
        }

        let execution = merge_shadow_into_user_on(
            &tx,
            source_user_id,
            target_user_id,
            &row.id,
            Some(&fresh_plan),
        )
        .await?;

        // 双向握手已证实双端归属，统一补齐 verified_at_ms，确保游客多身份视图与后续 Web 原地转正自动继承全部平台。
        mark_identity_verified_on(&tx, sender_identity_row.id, target_user_id, now).await?;
        mark_identity_verified_on(&tx, candidate_identity_row.id, target_user_id, now).await?;

        let kept_user = users::orm::Entity::find_by_id(target_user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Internal("合并后目标账号读取失败".into()))?;
        let bound_rows = visible_identities_for_user_on(
            &tx,
            kept_user.id,
            &kept_user.account_kind,
            Some(sender_identity_row.id),
        )
        .await?;

        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(kept_user.id),
                actor_plugin_id: None,
                action: "identity.chat_binding_confirmed",
                result: "success",
                subject_user_id: Some(source_user_id),
                group_id: None,
                operation_id: Some(&row.id),
                details: serde_json::json!({
                    "kept_user_id": kept_user.id.to_string(),
                    "merged_user_id": source_user_id.to_string(),
                    "initiator_identity_id": sender_identity_row.id.to_string(),
                    "candidate_identity_id": candidate_identity_row.id.to_string(),
                }),
            },
        )
        .await?;
        tx.commit().await?;

        self.invalidate_identity_cache_for_user(source_user_id);
        self.invalidate_identity_cache_for_user(target_user_id);
        self.invalidate_identity_cache_for_ref(&context.initiator_identity);
        if let Some(ref candidate_ref) = context.candidate_identity {
            self.invalidate_identity_cache_for_ref(candidate_ref);
        }

        Ok(ChatBindingConfirmed {
            kept_user_id: kept_user.id,
            merged_user_id: source_user_id,
            kept_account_kind: kept_user.account_kind,
            kept_username: kept_user.username,
            direction,
            bound_identities: bound_rows.into_iter().map(Into::into).collect(),
            merged_steps: execution.steps.len(),
        })
    }

    /// 取消当前发起平台尚未完成的纯聊天绑定请求。
    ///
    /// # Errors
    /// 若平台身份非法或数据库事务失败，则返回错误。
    pub async fn cancel_chat_binding(&self, sender: &IdentityRef) -> Result<u64> {
        identity_parts(sender)?;
        if is_non_human_identity(sender) {
            return Err(NuonoError::Validation("无效的用户平台身份".into()));
        }
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;
        let Some(identity_row) = identity_query(sender)?.one(&tx).await? else {
            return Ok(0);
        };
        let user_id = resolve_canonical_user_id_on(&tx, identity_row.user_id).await?;
        let cancelled =
            cancel_active_chat_bindings_for_identity_on(&tx, user_id, identity_row.id, now).await?;
        if cancelled > 0 {
            append_audit_on(
                &tx,
                AuditEvent {
                    actor_user_id: Some(user_id),
                    actor_plugin_id: None,
                    action: "identity.chat_binding_cancelled",
                    result: "success",
                    subject_user_id: Some(user_id),
                    group_id: None,
                    operation_id: None,
                    details: serde_json::json!({
                        "initiator_identity_id": identity_row.id.to_string(),
                        "cancelled": cancelled,
                    }),
                },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(cancelled)
    }

    /// 查看当前聊天用户的账号状态与已绑定平台身份列表。
    ///
    /// # Errors
    /// 若平台身份非法、账号不存在或数据库查询失败，则返回错误。
    pub async fn chat_account_overview(
        &self,
        sender: &IdentityRef,
        nickname: Option<&str>,
    ) -> Result<ChatAccountOverview> {
        identity_parts(sender)?;
        if is_non_human_identity(sender) {
            return Err(NuonoError::Validation("无效的用户平台身份".into()));
        }
        let resolved = self.resolve_or_provision_identity(sender, nickname).await?;
        let now = crate::clock::db_now().timestamp_millis();
        let user = users::orm::Entity::find_by_id(resolved.user_id)
            .one(self.orm())
            .await?
            .ok_or_else(|| NuonoError::NotFound("当前账号不存在".into()))?;
        let rows = visible_identities_for_user_on(
            self.orm(),
            user.id,
            &user.account_kind,
            Some(resolved.identity_id),
        )
        .await?;
        let pending_rows = challenges::Entity::find()
            .filter(challenges::Column::RequesterUserId.eq(user.id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .filter(challenges::Column::SessionId.is_null())
            .filter(challenges::Column::State.is_in(["pending", "candidate"]))
            .filter(challenges::Column::ExpiresAtMs.gt(now))
            .all(self.orm())
            .await?;
        let has_pending_binding = pending_rows.into_iter().any(|row| {
            parse_chat_context(&row.context_json)
                .is_some_and(|ctx| ctx.initiator_identity_id == resolved.identity_id)
        });

        Ok(ChatAccountOverview {
            user_id: user.id,
            account_kind: user.account_kind,
            username: user.username,
            role: user.role,
            current_identity_id: resolved.identity_id,
            identities: rows.into_iter().map(Into::into).collect(),
            has_pending_binding,
        })
    }

    /// 按 `chat_account_overview` 展示的 1-based 序号安全解绑指定平台身份。
    ///
    /// # Errors
    /// 若序号无效/越界、账号已停用、游客仅剩最后一个平台身份、并发修改冲突或数据库事务失败，则返回错误。
    pub async fn chat_unbind_identity(
        &self,
        sender: &IdentityRef,
        one_based_index: usize,
    ) -> Result<ChatUnboundIdentity> {
        identity_parts(sender)?;
        if is_non_human_identity(sender) {
            return Err(NuonoError::Validation("无效的用户平台身份".into()));
        }
        if one_based_index == 0 {
            return Err(NuonoError::Validation("解绑序号必须从 1 开始".into()));
        }
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;
        let Some(sender_row) = identity_query(sender)?.one(&tx).await? else {
            return Err(NuonoError::NotFound("当前平台尚未建立账号记录".into()));
        };
        let user_id = resolve_canonical_user_id_on(&tx, sender_row.user_id).await?;
        crate::group_authorizations::lock_accounts(&tx, &[user_id]).await?;

        let user = users::orm::Entity::find_by_id(user_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("当前账号不存在".into()))?;
        if user.status != "active" {
            return Err(NuonoError::PermissionDenied(
                "当前账号已停用，无法解绑平台身份".into(),
            ));
        }

        let visible =
            visible_identities_for_user_on(&tx, user.id, &user.account_kind, Some(sender_row.id))
                .await?;
        let Some(target) = visible.get(one_based_index - 1) else {
            return Err(NuonoError::Validation(format!(
                "序号 {one_based_index} 超出范围（当前共 {} 个平台身份）",
                visible.len()
            )));
        };

        if user.account_kind == users::ACCOUNT_KIND_SHADOW && visible.len() <= 1 {
            return Err(NuonoError::Validation(
                "当前游客账号仅剩 1 个平台身份，无法解绑".into(),
            ));
        }

        let changed =
            detach_identity_to_fresh_shadow_on(&tx, target.id, user.id, Some(target.revision), now)
                .await?;
        if changed != 1 {
            return Err(NuonoError::Conflict(
                "平台绑定列表已变化，请重新查看后再试".into(),
            ));
        }

        cancel_proofs_on(&tx, user.id).await?;
        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(user.id),
                actor_plugin_id: None,
                action: "identity.chat_unbound",
                result: "success",
                subject_user_id: Some(user.id),
                group_id: None,
                operation_id: None,
                details: serde_json::json!({
                    "unbound_identity_id": target.id.to_string(),
                    "operator_identity_id": sender_row.id.to_string(),
                }),
            },
        )
        .await?;
        let unbound_view: PlatformIdentityView = target.clone().into();
        let remaining_count = visible.len().saturating_sub(1);
        tx.commit().await?;

        self.invalidate_identity_cache_for_user(user.id);
        self.invalidate_identity_cache_for_ref(sender);

        Ok(ChatUnboundIdentity {
            unbound: unbound_view,
            remaining_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewUser;
    use nuono_domain::{BotIdentity, IdentityKind, IdentityScheme, Platform};

    async fn test_db() -> Database {
        crate::test_support::test_db(4).await
    }

    async fn insert_account_kv(db: &Database, plugin: &str, user_id: i64, key: &str, value: &str) {
        use sea_orm::Statement;
        let now = crate::clock::db_now().timestamp_millis();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                db.backend(),
                "INSERT INTO nuono_plugin_kv (plugin_id, collection, scope_key, record_key, value_json, value_version, revision, created_at_ms, updated_at_ms, generation) VALUES ($1, 'prefs', $2, $3, $4, 1, 1, $5, $5, $6)",
                [
                    plugin.into(),
                    format!("account:{user_id}").into(),
                    key.into(),
                    value.into(),
                    now.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                ],
            ))
            .await
            .unwrap();
    }

    async fn read_account_kv(
        db: &Database,
        plugin: &str,
        user_id: i64,
        key: &str,
    ) -> Option<String> {
        crate::entity::plugin_kv::Entity::find()
            .filter(crate::entity::plugin_kv::Column::PluginId.eq(plugin))
            .filter(crate::entity::plugin_kv::Column::Collection.eq("prefs"))
            .filter(crate::entity::plugin_kv::Column::ScopeKey.eq(format!("account:{user_id}")))
            .filter(crate::entity::plugin_kv::Column::RecordKey.eq(key))
            .one(db.orm())
            .await
            .unwrap()
            .map(|row| row.value_json)
    }

    fn onebot_user(qq: &str) -> IdentityRef {
        IdentityRef::new(
            Platform::OneBot,
            IdentityKind::User,
            IdentityScheme::Native,
            qq,
            None::<String>,
        )
        .unwrap()
    }

    fn qq_official_user(openid: &str) -> IdentityRef {
        IdentityRef::new(
            Platform::QqOfficial,
            IdentityKind::User,
            IdentityScheme::OpenId,
            openid,
            Some("qq-app-1001"),
        )
        .unwrap()
    }

    fn telegram_user(id: &str) -> IdentityRef {
        IdentityRef::new(
            Platform::Telegram,
            IdentityKind::User,
            IdentityScheme::Native,
            id,
            None::<String>,
        )
        .unwrap()
    }

    fn onebot_bot() -> BotIdentity {
        BotIdentity::new(
            "ob-default",
            IdentityRef::new(
                Platform::OneBot,
                IdentityKind::Bot,
                IdentityScheme::Native,
                "10001",
                None::<String>,
            )
            .unwrap(),
            None,
        )
        .unwrap()
    }

    async fn create_registered_with_identity(
        db: &Database,
        username: &str,
        identity: &IdentityRef,
    ) -> i64 {
        let user = db
            .create_user(NewUser {
                username: username.into(),
                email: None,
                password: "chat-binding-password".into(),
                role: "user".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap();
        db.admin_bind_platform_identity(user.id, user.id, identity)
            .await
            .unwrap();
        user.id
    }

    #[tokio::test]
    async fn shadow_plus_shadow_handshake_merges_updates_plugin_identity_and_survives_web_promotion()
     {
        let db = test_db().await;
        let a = onebot_user("100001");
        let b = qq_official_user("OPENID_B_001");
        let attacker = telegram_user("999001");

        // 双方均已作为独立游客使用并写入各自插件 KV 数据。
        let resolved_a = db
            .resolve_or_provision_identity(&a, Some("甲"))
            .await
            .unwrap();
        let resolved_b = db
            .resolve_or_provision_identity(&b, Some("乙"))
            .await
            .unwrap();
        assert_ne!(resolved_a.user_id, resolved_b.user_id);

        db.register_plugin_storage(
            "demo-plugin",
            "1.0.0",
            &nuono_app::plugin_manifest::PluginStorageDeclaration {
                manifest: nuono_app::plugin_manifest::PortableManifest::empty("demo-plugin"),
                versions: Vec::new(),
            },
        )
        .await
        .unwrap();
        insert_account_kv(&db, "demo-plugin", resolved_a.user_id, "uid", "\"UID_A\"").await;
        insert_account_kv(&db, "demo-plugin", resolved_b.user_id, "score", "42").await;

        // 第 1 步：平台 A 发起绑定码。
        let issued = db.begin_chat_binding(&a, Some("甲")).await.unwrap();
        assert_eq!(issued.bind_code.len(), CHAT_BIND_CODE_LEN);

        // 不能在原平台认领自己的码。
        assert!(
            db.claim_chat_binding(&issued.bind_code, &a, None)
                .await
                .is_err()
        );

        // 第 2 步：平台 B 认领绑定码（仅登记待确认，不立刻合并）。
        let claimed = db
            .claim_chat_binding(&issued.bind_code.to_lowercase(), &b, Some("乙"))
            .await
            .unwrap();
        assert_eq!(claimed.confirm_code.len(), CHAT_CONFIRM_CODE_LEN);
        assert_eq!(
            claimed.direction,
            ChatBindDirection::MergeCandidateIntoInitiator
        );
        assert_eq!(claimed.initiator_identity, a);

        // 旁人尝试抢码或冒充确认均被拒绝。
        let steal_err = db
            .claim_chat_binding(&issued.bind_code, &attacker, None)
            .await
            .unwrap_err();
        assert!(steal_err.to_string().contains("疑似泄露"));
        assert!(
            db.confirm_chat_binding(&claimed.confirm_code, &attacker)
                .await
                .is_err()
        );
        assert!(
            db.confirm_chat_binding(&claimed.confirm_code, &b)
                .await
                .is_err()
        );

        // 确认前两个游客账号仍互相独立。
        assert_ne!(
            resolve_canonical_user_id_on(db.orm(), resolved_b.user_id)
                .await
                .unwrap(),
            resolved_a.user_id
        );

        // 第 3 步：发起方 A 发送正确确认码，原子合并。
        let confirmed = db
            .confirm_chat_binding(&claimed.confirm_code, &a)
            .await
            .unwrap();
        assert_eq!(confirmed.kept_user_id, resolved_a.user_id);
        assert_eq!(confirmed.merged_user_id, resolved_b.user_id);
        assert_eq!(confirmed.bound_identities.len(), 2);

        // 旧 B 账号已重定向到 A，且 B 的插件 KV 数据已迁移到 A 名下。
        assert_eq!(
            resolve_canonical_user_id_on(db.orm(), resolved_b.user_id)
                .await
                .unwrap(),
            resolved_a.user_id
        );
        assert_eq!(
            read_account_kv(&db, "demo-plugin", resolved_a.user_id, "score").await,
            Some("42".into())
        );
        assert_eq!(
            read_account_kv(&db, "demo-plugin", resolved_a.user_id, "uid").await,
            Some("\"UID_A\"".into())
        );

        // 插件身份视图对多平台游客账号返回全部已绑定身份与非空 bindings_revision。
        let access_a = db.resolve_plugin_identity(&a).await.unwrap();
        let access_b = db.resolve_plugin_identity(&b).await.unwrap();
        assert_eq!(access_a.active_user_id().unwrap(), resolved_a.user_id);
        assert_eq!(access_b.active_user_id().unwrap(), resolved_a.user_id);
        assert_eq!(access_a.bound_identities.len(), 2);
        assert_eq!(access_a.bound_identities, access_b.bound_identities);
        assert!(!access_a.bindings_revision.is_empty());
        assert_eq!(access_a.bindings_revision, access_b.bindings_revision);

        // 后续在 Web 端注册转正时原地保留 user_id，且此前聊天绑定的所有平台身份自动继承。
        let reg = db
            .begin_platform_registration(onebot_bot(), None)
            .await
            .unwrap();
        let reg_code = reg.command.strip_prefix("nuono 绑定 ").unwrap();
        assert!(
            db.observe_platform_binding(reg_code, &onebot_bot(), &a)
                .await
                .unwrap()
        );
        let promoted = db
            .complete_platform_registration(&reg.request.id, "alice_web", None, "secret-pass")
            .await
            .unwrap();
        assert_eq!(promoted.id, resolved_a.user_id);
        assert_eq!(promoted.account_kind, users::ACCOUNT_KIND_REGISTERED);
        assert_eq!(
            db.account_for_platform_identity(&a).await.unwrap(),
            Some(promoted.id)
        );
        assert_eq!(
            db.account_for_platform_identity(&b).await.unwrap(),
            Some(promoted.id)
        );
        let _ = db.shutdown().await;
    }

    #[tokio::test]
    async fn shadow_plus_registered_always_keeps_registered_regardless_of_initiator() {
        let db = test_db().await;

        // 场景 1：正式账号 A 发起，游客 B 认领 -> 保留 A。
        let reg_a = onebot_user("200001");
        let shadow_b = qq_official_user("OPENID_SHADOW_B");
        let reg_a_id = create_registered_with_identity(&db, "reg_a", &reg_a).await;

        let issued_1 = db.begin_chat_binding(&reg_a, None).await.unwrap();
        let claimed_1 = db
            .claim_chat_binding(&issued_1.bind_code, &shadow_b, None)
            .await
            .unwrap();
        assert_eq!(
            claimed_1.direction,
            ChatBindDirection::MergeShadowIntoInitiatorRegistered
        );
        let confirmed_1 = db
            .confirm_chat_binding(&claimed_1.confirm_code, &reg_a)
            .await
            .unwrap();
        assert_eq!(confirmed_1.kept_user_id, reg_a_id);
        assert_eq!(
            confirmed_1.kept_account_kind,
            users::ACCOUNT_KIND_REGISTERED
        );
        assert_eq!(
            db.account_for_platform_identity(&shadow_b).await.unwrap(),
            Some(reg_a_id)
        );

        // 场景 2：游客 C 发起，正式账号 D 认领 -> 强制保留正式账号 D（源账号 C 并入 D）。
        let shadow_c = telegram_user("300001");
        let reg_d = onebot_user("300002");
        let resolved_c = db
            .resolve_or_provision_identity(&shadow_c, None)
            .await
            .unwrap();
        let reg_d_id = create_registered_with_identity(&db, "reg_d", &reg_d).await;

        let issued_2 = db.begin_chat_binding(&shadow_c, None).await.unwrap();
        let claimed_2 = db
            .claim_chat_binding(&issued_2.bind_code, &reg_d, None)
            .await
            .unwrap();
        assert_eq!(
            claimed_2.direction,
            ChatBindDirection::MergeInitiatorShadowIntoCandidateRegistered
        );
        let confirmed_2 = db
            .confirm_chat_binding(&claimed_2.confirm_code, &shadow_c)
            .await
            .unwrap();
        assert_eq!(confirmed_2.kept_user_id, reg_d_id);
        assert_eq!(confirmed_2.merged_user_id, resolved_c.user_id);
        assert_eq!(
            db.account_for_platform_identity(&shadow_c).await.unwrap(),
            Some(reg_d_id)
        );
        assert_eq!(
            resolve_canonical_user_id_on(db.orm(), resolved_c.user_id)
                .await
                .unwrap(),
            reg_d_id
        );
    }

    #[tokio::test]
    async fn registered_plus_registered_is_rejected_for_chat_binding() {
        let db = test_db().await;
        let reg_a = onebot_user("400001");
        let reg_b = telegram_user("400002");
        create_registered_with_identity(&db, "reg_user_a", &reg_a).await;
        create_registered_with_identity(&db, "reg_user_b", &reg_b).await;

        let issued = db.begin_chat_binding(&reg_a, None).await.unwrap();
        let err = db
            .claim_chat_binding(&issued.bind_code, &reg_b, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Web 控制台"));
    }

    #[tokio::test]
    async fn confirm_attempts_exhausted_auto_cancels_and_cancel_voids_pending() {
        let db = test_db().await;
        let a = onebot_user("500001");
        let b = telegram_user("500002");

        let issued = db.begin_chat_binding(&a, None).await.unwrap();
        let claimed = db
            .claim_chat_binding(&issued.bind_code, &b, None)
            .await
            .unwrap();

        let wrong_code = if claimed.confirm_code == "AAAAAA" {
            "BBBBBB"
        } else {
            "AAAAAA"
        };
        for attempt in 1..=MAX_CONFIRM_ATTEMPTS {
            let err = db.confirm_chat_binding(wrong_code, &a).await.unwrap_err();
            if attempt == MAX_CONFIRM_ATTEMPTS {
                assert!(err.to_string().contains("自动作废"));
            }
        }
        // 超过试错上限后即使输入正确确认码也已作废。
        assert!(
            db.confirm_chat_binding(&claimed.confirm_code, &a)
                .await
                .is_err()
        );

        // 主动取消后无法再认领。
        let issued_2 = db.begin_chat_binding(&a, None).await.unwrap();
        assert_eq!(db.cancel_chat_binding(&a).await.unwrap(), 1);
        assert_eq!(db.cancel_chat_binding(&a).await.unwrap(), 0);
        assert!(
            db.claim_chat_binding(&issued_2.bind_code, &b, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn account_overview_and_safe_unbind_prevent_shadow_lockout() {
        let db = test_db().await;
        let a = onebot_user("600001");
        let b = qq_official_user("OPENID_600002");

        // 单身份游客禁止解绑。
        let overview = db.chat_account_overview(&a, Some("游客甲")).await.unwrap();
        assert_eq!(overview.identities.len(), 1);
        assert!(db.chat_unbind_identity(&a, 1).await.is_err());

        // 互绑后可安全解绑第 2 个平台，被解绑平台独立落入新游客账号。
        let issued = db.begin_chat_binding(&a, None).await.unwrap();
        let claimed = db
            .claim_chat_binding(&issued.bind_code, &b, None)
            .await
            .unwrap();
        db.confirm_chat_binding(&claimed.confirm_code, &a)
            .await
            .unwrap();

        let merged_overview = db.chat_account_overview(&a, None).await.unwrap();
        assert_eq!(merged_overview.identities.len(), 2);

        let unbound = db.chat_unbind_identity(&a, 2).await.unwrap();
        assert_eq!(unbound.remaining_count, 1);
        assert_eq!(unbound.unbound.platform, "qq_official");

        let after_a = db.chat_account_overview(&a, None).await.unwrap();
        let after_b = db.chat_account_overview(&b, None).await.unwrap();
        assert_eq!(after_a.identities.len(), 1);
        assert_eq!(after_b.identities.len(), 1);
        assert_ne!(after_a.user_id, after_b.user_id);

        // 正式 Web 账号解绑最后一个平台身份仍被允许（仍可通过 Web 登录）。
        let reg = onebot_user("600003");
        create_registered_with_identity(&db, "web_owner_600", &reg).await;
        let unbound_reg = db.chat_unbind_identity(&reg, 1).await.unwrap();
        assert_eq!(unbound_reg.remaining_count, 0);
    }
}
