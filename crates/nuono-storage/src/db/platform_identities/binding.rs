//! 外部平台注册转正与已登录账号绑定挑战流程。

use nuono_domain::{BotIdentity, IdentityRef};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseTransaction, DbBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QuerySelect, Set,
    sea_query::{Expr, ExprTrait},
};
use sha2::{Digest, Sha256};

use super::{
    BINDING_TTL_MS, BindingContext, MAX_RECENT_REQUESTS, PlatformBindingIssued,
    PlatformBindingView, identities, identity_parts, identity_query, synthetic_candidate_view,
};
use crate::db::Database;
use crate::db::account_merge::{
    merge_shadow_into_user_on, shadow_merge_plan_digest, shadow_merge_plan_on,
};
use crate::db::account_state::{
    AuditEvent, append_audit_on, challenges, session_on, sessions, token_hash,
};
use crate::db::users::account_unique_conflict;
use crate::{
    entity::users,
    error::{NuonoError, Result},
    identity_resolver::{resolve_canonical_user_id_on, resolve_or_provision_on_tx},
};

impl Database {
    pub(super) async fn binding_account(
        &self,
        tx: &DatabaseTransaction,
        user_id: i64,
    ) -> Result<users::orm::Model> {
        let mut query = users::orm::Entity::find_by_id(user_id);
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        query
            .one(tx)
            .await?
            .filter(|u| {
                u.status == "active"
                    && u.account_kind == users::ACCOUNT_KIND_REGISTERED
                    && u.password_hash.is_some()
            })
            .ok_or_else(|| NuonoError::PermissionDenied("请使用有效正式账号登录".into()))
    }

    pub(super) async fn require_binding_session(
        &self,
        tx: &DatabaseTransaction,
        user: &users::orm::Model,
        session: &str,
    ) -> Result<sessions::Model> {
        session_on(tx, token_hash(session), true)
            .await?
            .filter(|row| row.user_id == user.id && row.auth_epoch == user.auth_epoch)
            .ok_or_else(|| NuonoError::PermissionDenied("登录会话已失效，请重新登录后绑定".into()))
    }

    /// 分支 A（原地转正）第 1 步：未登录用户在网站注册页签发一次性平台身份验证口令。
    pub async fn begin_platform_registration(
        &self,
        bot: Option<BotIdentity>,
        expected_sender: Option<IdentityRef>,
    ) -> Result<PlatformBindingIssued> {
        if let Some(sender) = &expected_sender {
            identity_parts(sender)?;
            if let Some(expected_bot) = &bot
                && sender.platform() != expected_bot.platform()
            {
                return Err(NuonoError::Validation("绑定平台与机器人不一致".into()));
            }
        }
        let now = crate::clock::db_now().timestamp_millis();
        let code = uuid::Uuid::new_v4().simple().to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let tx = self.begin_write().await?;
        challenges::ActiveModel {
            id: Set(id.clone()),
            purpose: Set("registration".into()),
            requester_user_id: Set(None),
            subject_user_id: Set(None),
            subject_auth_epoch: Set(None),
            session_id: Set(None),
            token_hash: Set(Sha256::digest(code.as_bytes()).to_vec()),
            context_json: Set(serde_json::to_string(&BindingContext {
                bot,
                expected_sender,
                observed_sender: None,
            })?),
            candidate_identity_id: Set(None),
            state: Set("pending".into()),
            attempts: Set(0),
            expires_at_ms: Set(now + BINDING_TTL_MS),
            consumed_at_ms: Set(None),
            revision: Set(1),
            created_at_ms: Set(now),
            updated_at_ms: Set(now),
        }
        .insert(&tx)
        .await?;
        tx.commit().await?;
        Ok(PlatformBindingIssued {
            request: PlatformBindingView {
                id,
                state: "pending".into(),
                expires_at_ms: (now + BINDING_TTL_MS).to_string(),
                candidate: None,
                data_claim_plan: None,
                data_claim_digest: None,
            },
            command: format!("nuono 绑定 {code}"),
        })
    }

    /// 分支 A（原地转正）第 2 步：查询未登录注册验证请求的核验状态与候选平台身份。
    pub async fn platform_registration_status(
        &self,
        challenge_id: &str,
    ) -> Result<PlatformBindingView> {
        let row = challenges::Entity::find_by_id(challenge_id)
            .filter(challenges::Column::Purpose.eq("registration"))
            .one(self.orm())
            .await?
            .ok_or_else(|| NuonoError::NotFound("注册验证请求不存在".into()))?;
        let now = crate::clock::db_now().timestamp_millis();
        let candidate_row = match row.candidate_identity_id {
            Some(id) => identities::Entity::find_by_id(id).one(self.orm()).await?,
            None => None,
        };
        if row.state == "candidate"
            && row.expires_at_ms > now
            && let Some(identity) = &candidate_row
        {
            let canonical_id = resolve_canonical_user_id_on(self.orm(), identity.user_id).await?;
            let owner = users::orm::Entity::find_by_id(canonical_id)
                .one(self.orm())
                .await?
                .ok_or_else(|| NuonoError::Internal("平台身份所属账号不存在".into()))?;
            if owner.account_kind == users::ACCOUNT_KIND_REGISTERED {
                return Err(NuonoError::Conflict(
                    "该平台账号已绑定其他注册账号，请直接登录".into(),
                ));
            }
            if owner.status != "active" {
                return Err(NuonoError::PermissionDenied(
                    "该平台关联的占位账号已被停用，无法注册".into(),
                ));
            }
        }
        let state =
            if row.expires_at_ms <= now && matches!(row.state.as_str(), "pending" | "candidate") {
                "expired".to_owned()
            } else {
                row.state
            };
        Ok(PlatformBindingView {
            id: row.id,
            state,
            expires_at_ms: row.expires_at_ms.to_string(),
            candidate: candidate_row.map(Into::into),
            data_claim_plan: None,
            data_claim_digest: None,
        })
    }

    /// 分支 A（原地转正）第 3 步：核验平台身份归属后，直接把对应 `shadow` 占位记录原地升级为正式账号，
    /// 保持原 `user_id` 不变，无需迁移任何子表数据。
    pub async fn complete_platform_registration(
        &self,
        challenge_id: &str,
        username: &str,
        email: Option<&str>,
        password: &str,
    ) -> Result<users::Model> {
        let username = username.trim().to_owned();
        nuono_app::auth::validate_username(&username).map_err(NuonoError::Validation)?;
        nuono_app::auth::validate_password(password).map_err(NuonoError::Validation)?;
        let email = email
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        if let Some(ref addr) = email {
            nuono_app::auth::validate_email(addr).map_err(NuonoError::Validation)?;
        }
        let password_hash = self.password_work.hash(password).await?;

        let tx = self.begin_write().await?;
        let initial = challenges::Entity::find_by_id(challenge_id)
            .filter(challenges::Column::Purpose.eq("registration"))
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("注册验证请求不存在".into()))?;
        let identity_id = initial
            .candidate_identity_id
            .ok_or_else(|| NuonoError::Conflict("尚未收到平台身份验证消息".into()))?;
        let identity_snapshot = identities::Entity::find_by_id(identity_id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("平台身份不存在".into()))?;
        let canonical_owner_id =
            resolve_canonical_user_id_on(&tx, identity_snapshot.user_id).await?;

        // 严格遵循「先锁账号，再锁身份与挑战」锁序。
        let mut user_query = users::orm::Entity::find_by_id(canonical_owner_id);
        if self.backend() == DbBackend::Postgres {
            user_query = user_query.lock_exclusive();
        }
        let owner = user_query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("占位账号不存在".into()))?;
        let mut challenge_query = challenges::Entity::find_by_id(challenge_id);
        if self.backend() == DbBackend::Postgres {
            challenge_query = challenge_query.lock_exclusive();
        }
        let row = challenge_query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("注册验证请求不存在".into()))?;
        let now = crate::clock::db_now().timestamp_millis();
        if row.state != "candidate" || row.expires_at_ms <= now {
            return Err(NuonoError::Conflict(
                "注册验证请求未就绪、已过期或已使用".into(),
            ));
        }
        let mut id_query = identities::Entity::find_by_id(identity_id);
        if self.backend() == DbBackend::Postgres {
            id_query = id_query.lock_exclusive();
        }
        let identity = id_query
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Conflict("平台身份不存在".into()))?;
        if resolve_canonical_user_id_on(&tx, identity.user_id).await? != owner.id {
            return Err(NuonoError::Conflict(
                "平台身份归属已发生变化，请重试".into(),
            ));
        }
        if owner.account_kind != users::ACCOUNT_KIND_SHADOW {
            return Err(NuonoError::Conflict(
                "该平台账号已绑定其他注册账号，请直接登录".into(),
            ));
        }
        if owner.status != "active" {
            return Err(NuonoError::PermissionDenied(
                "该平台关联账号已被停用，无法注册转正".into(),
            ));
        }

        // 原地转正：直接更新原 shadow 行，user_id 保持不变，零子表迁移。
        let username_key = username.to_ascii_lowercase();
        let email_verified_at_ms = email.as_ref().map(|_| now);
        let updated = users::orm::Entity::update_many()
            .col_expr(
                users::orm::Column::AccountKind,
                Expr::value(users::ACCOUNT_KIND_REGISTERED),
            )
            .col_expr(users::orm::Column::Username, Expr::value(username.clone()))
            .col_expr(users::orm::Column::UsernameKey, Expr::value(username_key))
            .col_expr(users::orm::Column::Email, Expr::value(email.clone()))
            .col_expr(users::orm::Column::EmailKey, Expr::value(email.clone()))
            .col_expr(
                users::orm::Column::EmailVerifiedAtMs,
                Expr::value(email_verified_at_ms),
            )
            .col_expr(users::orm::Column::PasswordHash, Expr::value(password_hash))
            .col_expr(
                users::orm::Column::Revision,
                Expr::col(users::orm::Column::Revision).add(1),
            )
            .col_expr(users::orm::Column::UpdatedAtMs, Expr::value(now))
            .filter(users::orm::Column::Id.eq(owner.id))
            .filter(users::orm::Column::AccountKind.eq(users::ACCOUNT_KIND_SHADOW))
            .filter(users::orm::Column::Status.eq("active"))
            .exec(&tx)
            .await
            .map_err(account_unique_conflict)?;
        if updated.rows_affected != 1 {
            return Err(NuonoError::Conflict("占位账号状态已变化，请重试".into()));
        }

        identities::Entity::update_many()
            .col_expr(identities::Column::UserId, Expr::value(owner.id))
            .col_expr(identities::Column::VerifiedAtMs, Expr::value(now))
            .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
            .col_expr(
                identities::Column::Revision,
                Expr::col(identities::Column::Revision).add(1),
            )
            .filter(identities::Column::Id.eq(identity.id))
            .exec(&tx)
            .await?;

        let consumed = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("consumed"))
            .col_expr(challenges::Column::ConsumedAtMs, Expr::value(now))
            .col_expr(challenges::Column::SubjectUserId, Expr::value(owner.id))
            .col_expr(
                challenges::Column::SubjectAuthEpoch,
                Expr::value(owner.auth_epoch),
            )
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
            return Err(NuonoError::Conflict("注册验证请求已失效".into()));
        }

        append_audit_on(
            &tx,
            AuditEvent {
                actor_user_id: Some(owner.id),
                actor_plugin_id: None,
                action: "account.shadow_promoted",
                result: "success",
                subject_user_id: Some(owner.id),
                group_id: None,
                operation_id: Some(&row.id),
                details: serde_json::json!({
                    "identity_id": identity.id.to_string(),
                }),
            },
        )
        .await?;

        let promoted = users::orm::Entity::find_by_id(owner.id)
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::Internal("转正后账号读取失败".into()))?;
        tx.commit().await?;
        self.invalidate_identity_cache_for_user(owner.id);
        Ok(promoted.into())
    }

    /// 签发与当前已认证浏览器登录会话绑定的短期一次性平台绑定口令。
    ///
    /// 当 `bot` 为 `None` 时不限定接收机器人，任意已连接机器人收到该口令均可登记发送者候选身份；
    /// 若调用方明确传入 `Some(bot)`（如专用助手绑定流程），则仅接受该指定机器人转发的口令。
    ///
    /// # Errors
    /// 若账号未激活、登录会话无效、预期发送者平台与机器人不匹配或短期内请求过于频繁，则返回错误。
    pub async fn begin_platform_binding(
        &self,
        user_id: i64,
        bot: Option<BotIdentity>,
        session: &str,
        expected_sender: Option<IdentityRef>,
    ) -> Result<PlatformBindingIssued> {
        if session.is_empty() {
            return Err(NuonoError::PermissionDenied(
                "绑定需要已验证登录会话".into(),
            ));
        }
        if let Some(sender) = &expected_sender {
            identity_parts(sender)?;
            if let Some(expected_bot) = &bot
                && sender.platform() != expected_bot.platform()
            {
                return Err(NuonoError::Validation("绑定平台与机器人不一致".into()));
            }
        }
        let now = crate::clock::db_now().timestamp_millis();
        let tx = self.begin_write().await?;
        let user = self.binding_account(&tx, user_id).await?;
        let session_row = self.require_binding_session(&tx, &user, session).await?;
        let recent = challenges::Entity::find()
            .filter(challenges::Column::RequesterUserId.eq(user_id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .filter(challenges::Column::CreatedAtMs.gt(now - BINDING_TTL_MS))
            .count(&tx)
            .await?;
        if recent >= MAX_RECENT_REQUESTS {
            return Err(NuonoError::Conflict("绑定请求过于频繁，请稍后再试".into()));
        }
        let code = uuid::Uuid::new_v4().simple().to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let row = challenges::ActiveModel {
            id: Set(id.clone()),
            purpose: Set("platform_binding".into()),
            requester_user_id: Set(Some(user_id)),
            subject_user_id: Set(Some(user_id)),
            subject_auth_epoch: Set(Some(user.auth_epoch)),
            session_id: Set(Some(session_row.id)),
            token_hash: Set(Sha256::digest(code.as_bytes()).to_vec()),
            context_json: Set(serde_json::to_string(&BindingContext {
                bot,
                expected_sender,
                observed_sender: None,
            })?),
            candidate_identity_id: Set(None),
            state: Set("pending".into()),
            attempts: Set(0),
            expires_at_ms: Set(now + BINDING_TTL_MS),
            consumed_at_ms: Set(None),
            revision: Set(1),
            created_at_ms: Set(now),
            updated_at_ms: Set(now),
        };
        row.insert(&tx).await?;
        tx.commit().await?;
        Ok(PlatformBindingIssued {
            request: PlatformBindingView {
                id,
                state: "pending".into(),
                expires_at_ms: (now + BINDING_TTL_MS).to_string(),
                candidate: None,
                data_claim_plan: None,
                data_claim_digest: None,
            },
            command: format!("nuono 绑定 {code}"),
        })
    }

    /// 记录首个携带有效绑定或注册口令的聊天平台发送者身份（仅登记为待确认候选 `candidate`，不会直接完成绑定）。
    ///
    /// - 对已登录绑定（`platform_binding`）：若该平台身份尚未入库（分支 B），仅记录发送者信息而不提前创建废弃占位账号；
    ///   若已存在占位或正式记录（分支 C/D），记录对应 `candidate_identity_id` 供确认阶段处理。
    /// - 对未登录注册（`registration`，分支 A）：幂等解析或准备对应占位账号，供网站侧原地转正。
    pub async fn observe_platform_binding(
        &self,
        code: &str,
        bot: &BotIdentity,
        sender: &IdentityRef,
    ) -> Result<bool> {
        if code.len() != 32
            || !code.bytes().all(|c| c.is_ascii_hexdigit())
            || sender.platform() != bot.platform()
            || crate::identity_resolver::is_non_human_identity(sender)
        {
            return Ok(false);
        }
        let tx = self.begin_write().await?;
        let now = crate::clock::db_now().timestamp_millis();
        let mut query = challenges::Entity::find()
            .filter(challenges::Column::TokenHash.eq(Sha256::digest(code.as_bytes()).to_vec()))
            .filter(challenges::Column::Purpose.is_in(["platform_binding", "registration"]))
            .filter(challenges::Column::State.eq("pending"))
            .filter(challenges::Column::ExpiresAtMs.gt(now));
        let Some(snapshot) = query.clone().one(&tx).await? else {
            return Ok(false);
        };
        let is_registration = snapshot.purpose == "registration";
        let requester_user = if is_registration {
            None
        } else {
            let Some(user_id) = snapshot.requester_user_id else {
                return Ok(false);
            };
            // 与确认绑定、解绑及凭据变更保持相同的「先锁账号、后锁挑战记录」顺序，避免死锁。
            match self.binding_account(&tx, user_id).await {
                Ok(user) => Some(user),
                Err(NuonoError::PermissionDenied(_)) => return Ok(false),
                Err(error) => return Err(error),
            }
        };
        if self.backend() == DbBackend::Postgres {
            query = query.lock_exclusive();
        }
        // 等待账号锁期间时间可能已推进或挑战状态已变更，此处重新校验实时状态与过期时间。
        query = query
            .filter(challenges::Column::ExpiresAtMs.gt(crate::clock::db_now().timestamp_millis()));
        let Some(challenge) = query.one(&tx).await? else {
            return Ok(false);
        };
        if let Some(user) = &requester_user
            && challenge.subject_auth_epoch != Some(user.auth_epoch)
        {
            return Ok(false);
        }
        let mut context: BindingContext = serde_json::from_str(&challenge.context_json)?;
        if context.bot.as_ref().is_some_and(|expected| expected != bot)
            || context
                .expected_sender
                .as_ref()
                .is_some_and(|expected| expected != sender)
        {
            return Ok(false);
        }
        identity_parts(sender)?;
        context.observed_sender = Some(sender.clone());

        let candidate_identity_id = if is_registration {
            let resolved = resolve_or_provision_on_tx(&tx, sender, None).await?;
            Some(resolved.identity_id)
        } else {
            // 分支 B：若发送者尚未在 nuono_platform_identities 中出现，保持 candidate_identity_id 为 None，
            // 避免凭空建一条立刻要销毁的占位用户；分支 C/D 则直接关联已有记录。
            identity_query(sender)?
                .one(&tx)
                .await?
                .map(|existing| existing.id)
        };

        let changed = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("candidate"))
            .col_expr(
                challenges::Column::CandidateIdentityId,
                Expr::value(candidate_identity_id),
            )
            .col_expr(
                challenges::Column::ContextJson,
                Expr::value(serde_json::to_string(&context)?),
            )
            .col_expr(challenges::Column::UpdatedAtMs, Expr::value(now))
            .col_expr(
                challenges::Column::Revision,
                Expr::col(challenges::Column::Revision).add(1),
            )
            .filter(challenges::Column::Id.eq(challenge.id))
            .filter(challenges::Column::State.eq("pending"))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(changed.rows_affected == 1)
    }

    async fn owned_binding(
        &self,
        tx: &DatabaseTransaction,
        user_id: i64,
        id: &str,
        session: &str,
    ) -> Result<challenges::Model> {
        let user = self.binding_account(tx, user_id).await?;
        let session_row = self.require_binding_session(tx, &user, session).await?;
        let row = challenges::Entity::find_by_id(id)
            .filter(challenges::Column::RequesterUserId.eq(user_id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .one(tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("绑定请求不存在".into()))?;
        if session.is_empty()
            || row.session_id.as_deref() != Some(session_row.id.as_str())
            || row.subject_auth_epoch != Some(user.auth_epoch)
        {
            return Err(NuonoError::PermissionDenied(
                "请在发起绑定的原登录会话中操作".into(),
            ));
        }
        Ok(row)
    }

    /// 查询绑定请求详情与待确认候选身份（仅允许发起该绑定请求的原登录会话读取）。
    pub async fn platform_binding(
        &self,
        user_id: i64,
        id: &str,
        session: &str,
    ) -> Result<PlatformBindingView> {
        let tx = self.begin_write().await?;
        let row = self.owned_binding(&tx, user_id, id, session).await?;
        let context: BindingContext = serde_json::from_str(&row.context_json)?;
        let candidate_row = match row.candidate_identity_id {
            Some(identity_id) => {
                let mut query = identities::Entity::find_by_id(identity_id);
                if self.backend() == DbBackend::Postgres {
                    query = query.lock_exclusive();
                }
                query.one(&tx).await?
            }
            None => match &context.observed_sender {
                Some(sender) => {
                    let mut query = identity_query(sender)?;
                    if self.backend() == DbBackend::Postgres {
                        query = query.lock_exclusive();
                    }
                    query.one(&tx).await?
                }
                None => None,
            },
        };
        let mut data_claim_plan = None;
        let mut data_claim_digest = None;
        let now = crate::clock::db_now().timestamp_millis();
        if row.state == "candidate"
            && row.expires_at_ms > now
            && let Some(identity) = &candidate_row
        {
            let canonical_owner_id = resolve_canonical_user_id_on(&tx, identity.user_id).await?;
            if canonical_owner_id != user_id {
                let owner = users::orm::Entity::find_by_id(canonical_owner_id)
                    .one(&tx)
                    .await?
                    .ok_or_else(|| NuonoError::Conflict("平台身份归属账号不存在".into()))?;
                if owner.account_kind == users::ACCOUNT_KIND_REGISTERED {
                    // 分支 D：目标平台身份已归属另一正式注册账号，默认拒绝自动合并。
                    return Err(NuonoError::Conflict(
                        "该平台账号已绑定其他注册账号，请使用双端确认的账号合并流程".into(),
                    ));
                }
                // 分支 C：平台身份归属占位账号，预检该占位账号名下是否存在需确认合并的插件数据。
                let plan = shadow_merge_plan_on(&tx, owner.id, user_id, &row.id).await?;
                if plan.as_object().is_some_and(|p| !p.is_empty()) {
                    data_claim_digest = Some(shadow_merge_plan_digest(&plan)?);
                    data_claim_plan = Some(plan);
                }
            }
        }
        let candidate = match candidate_row {
            Some(existing) => Some(existing.into()),
            None if row.state == "candidate" => context
                .observed_sender
                .as_ref()
                .map(synthetic_candidate_view)
                .transpose()?,
            None => None,
        };
        let state =
            if row.expires_at_ms <= now && matches!(row.state.as_str(), "pending" | "candidate") {
                "expired".to_owned()
            } else {
                row.state
            };
        tx.commit().await?;
        Ok(PlatformBindingView {
            id: row.id,
            state,
            expires_at_ms: row.expires_at_ms.to_string(),
            candidate,
            data_claim_plan,
            data_claim_digest,
        })
    }

    /// 校验候选平台身份的乐观锁版本号（`identity_revision`）并确认绑定到当前账号。
    pub async fn confirm_platform_binding(
        &self,
        user_id: i64,
        id: &str,
        session: &str,
        identity_revision: i64,
    ) -> Result<()> {
        self.confirm_platform_binding_with_claim(user_id, id, session, identity_revision, None)
            .await
    }

    /// 确认平台身份绑定（覆盖分支 B 直接绑定、分支 C 占位合并、分支 D 已注册冲突拒绝）。
    pub async fn confirm_platform_binding_with_claim(
        &self,
        user_id: i64,
        id: &str,
        session: &str,
        identity_revision: i64,
        data_claim_digest: Option<&str>,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        // 先读取无锁快照以确定是否涉及占位账号合并，从而在加排他锁前按账号 ID 升序上锁，彻底消除死锁。
        let pre_row = challenges::Entity::find_by_id(id)
            .filter(challenges::Column::RequesterUserId.eq(user_id))
            .filter(challenges::Column::Purpose.eq("platform_binding"))
            .one(&tx)
            .await?
            .ok_or_else(|| NuonoError::NotFound("绑定请求不存在".into()))?;
        let pre_context: BindingContext = serde_json::from_str(&pre_row.context_json)?;
        let pre_identity = match pre_row.candidate_identity_id {
            Some(identity_id) => identities::Entity::find_by_id(identity_id).one(&tx).await?,
            None => match &pre_context.observed_sender {
                Some(sender) => identity_query(sender)?.one(&tx).await?,
                None => None,
            },
        };
        let mut lock_user_ids = vec![user_id];
        if let Some(ref existing) = pre_identity {
            let owner_id = resolve_canonical_user_id_on(&tx, existing.user_id).await?;
            lock_user_ids.push(owner_id);
        }
        crate::group_authorizations::lock_accounts(&tx, &lock_user_ids).await?;

        let row = self.owned_binding(&tx, user_id, id, session).await?;
        let now = crate::clock::db_now().timestamp_millis();
        if row.state != "candidate" || row.expires_at_ms <= now {
            return Err(NuonoError::Conflict(
                "绑定请求未收到候选、已过期或已使用".into(),
            ));
        }
        let context: BindingContext = serde_json::from_str(&row.context_json)?;
        let existing_identity = match row.candidate_identity_id {
            Some(identity_id) => {
                let mut query = identities::Entity::find_by_id(identity_id);
                if self.backend() == DbBackend::Postgres {
                    query = query.lock_exclusive();
                }
                query.one(&tx).await?
            }
            None => match &context.observed_sender {
                Some(sender) => {
                    let mut query = identity_query(sender)?;
                    if self.backend() == DbBackend::Postgres {
                        query = query.lock_exclusive();
                    }
                    query.one(&tx).await?
                }
                None => None,
            },
        };

        let mut merged_shadow_id: Option<i64> = None;
        let bound_identity_id: i64;
        let mut claim_plan_for_audit: Option<serde_json::Value> = None;

        match existing_identity {
            None => {
                // 分支 B（直接绑定）：该平台身份尚未入库，直接插入并指向 target_user_id，不创建占位账号。
                let sender = context
                    .observed_sender
                    .as_ref()
                    .ok_or_else(|| NuonoError::Conflict("缺少待确认身份".into()))?;
                if identity_revision != 1 {
                    return Err(NuonoError::Conflict("身份版本不匹配，请刷新后重试".into()));
                }
                let (platform, namespace, kind, native) = identity_parts(sender)?;
                bound_identity_id = identities::Entity::insert(identities::ActiveModel {
                    platform: Set(platform),
                    namespace: Set(namespace),
                    identity_kind: Set(kind),
                    native_user_id: Set(native),
                    user_id: Set(user_id),
                    verified_at_ms: Set(Some(now)),
                    revision: Set(1),
                    created_at_ms: Set(now),
                    updated_at_ms: Set(now),
                    ..Default::default()
                })
                .exec(&tx)
                .await?
                .last_insert_id;
            }
            Some(identity) => {
                if identity.revision != identity_revision {
                    return Err(NuonoError::Conflict("身份已变化，请刷新后重试".into()));
                }
                let canonical_owner_id =
                    resolve_canonical_user_id_on(&tx, identity.user_id).await?;
                if canonical_owner_id == user_id {
                    // 已归属当前账号时仅补齐验证时间戳。
                    let changed = identities::Entity::update_many()
                        .col_expr(identities::Column::UserId, Expr::value(user_id))
                        .col_expr(identities::Column::VerifiedAtMs, Expr::value(now))
                        .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
                        .col_expr(
                            identities::Column::Revision,
                            Expr::col(identities::Column::Revision).add(1),
                        )
                        .filter(identities::Column::Id.eq(identity.id))
                        .filter(identities::Column::Revision.eq(identity_revision))
                        .exec(&tx)
                        .await?;
                    if changed.rows_affected != 1 {
                        return Err(NuonoError::Conflict("身份已变化，请刷新后重试".into()));
                    }
                    bound_identity_id = identity.id;
                } else {
                    // 若并发期间归属账号与无锁预读不一致，先确保按规范锁定该账号。
                    if !lock_user_ids.contains(&canonical_owner_id) {
                        crate::group_authorizations::lock_accounts(&tx, &[canonical_owner_id])
                            .await?;
                    }
                    let owner = users::orm::Entity::find_by_id(canonical_owner_id)
                        .one(&tx)
                        .await?
                        .ok_or_else(|| NuonoError::Conflict("平台身份归属账号不存在".into()))?;
                    if owner.account_kind == users::ACCOUNT_KIND_REGISTERED {
                        // 分支 D（已注册冲突）：默认拒绝自动合并，引导至双端确认合并流程。
                        return Err(NuonoError::Conflict(
                            "该平台账号已绑定其他注册账号，请使用双端确认的账号合并流程".into(),
                        ));
                    }
                    // 分支 C（占位合并）：单事务内将占位账号的数据、对话、权益与插件数据并入当前正式账号。
                    let claim_plan = shadow_merge_plan_on(&tx, owner.id, user_id, &row.id).await?;
                    if claim_plan.as_object().is_some_and(|p| !p.is_empty()) {
                        let expected_digest = shadow_merge_plan_digest(&claim_plan)?;
                        if data_claim_digest != Some(expected_digest.as_str()) {
                            return Err(NuonoError::Conflict(
                                "占位账号插件数据或合并计划已变化，请查看预览后确认归入账号".into(),
                            ));
                        }
                        claim_plan_for_audit = Some(claim_plan.clone());
                    }
                    merge_shadow_into_user_on(&tx, owner.id, user_id, &row.id, Some(&claim_plan))
                        .await?;
                    // 合并引擎已将身份迁移至 user_id 并递增 revision，此处补写 verified_at_ms。
                    identities::Entity::update_many()
                        .col_expr(identities::Column::VerifiedAtMs, Expr::value(now))
                        .col_expr(identities::Column::UpdatedAtMs, Expr::value(now))
                        .col_expr(
                            identities::Column::Revision,
                            Expr::col(identities::Column::Revision).add(1),
                        )
                        .filter(identities::Column::Id.eq(identity.id))
                        .filter(identities::Column::UserId.eq(user_id))
                        .exec(&tx)
                        .await?;
                    merged_shadow_id = Some(owner.id);
                    bound_identity_id = identity.id;
                }
            }
        }

        let consumed = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("consumed"))
            .col_expr(challenges::Column::ConsumedAtMs, Expr::value(now))
            .col_expr(
                challenges::Column::CandidateIdentityId,
                Expr::value(bound_identity_id),
            )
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
            return Err(NuonoError::Conflict("绑定请求已变化".into()));
        }
        if let Some(claim_plan) = claim_plan_for_audit {
            append_audit_on(
                &tx,
                AuditEvent {
                    actor_user_id: Some(user_id),
                    actor_plugin_id: None,
                    action: "identity.data_claimed",
                    result: "success",
                    subject_user_id: Some(user_id),
                    group_id: None,
                    operation_id: Some(&row.id),
                    details: serde_json::json!({
                        "identity_id": bound_identity_id.to_string(),
                        "plugins": claim_plan.as_object().map(|p| p.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
                        "digest": shadow_merge_plan_digest(&claim_plan)?,
                    }),
                },
            )
            .await?;
        }
        self.binding_audit(
            &tx,
            user_id,
            "identity.bound",
            &row.id,
            bound_identity_id,
            now,
        )
        .await?;
        tx.commit().await?;

        // 提交后立即清除相关账号与身份的进程内 LRU 缓存。
        if let Some(shadow_id) = merged_shadow_id {
            self.invalidate_identity_cache_for_user(shadow_id);
        }
        self.invalidate_identity_cache_for_user(user_id);
        if let Some(ref sender) = context.observed_sender {
            self.invalidate_identity_cache_for_ref(sender);
        }
        Ok(())
    }

    /// 取消尚未完成的平台绑定请求（不影响候选平台身份当前的归属状态）。
    pub async fn cancel_platform_binding(
        &self,
        user_id: i64,
        id: &str,
        session: &str,
    ) -> Result<()> {
        let tx = self.begin_write().await?;
        self.owned_binding(&tx, user_id, id, session).await?;
        let changed = challenges::Entity::update_many()
            .col_expr(challenges::Column::State, Expr::value("cancelled"))
            .col_expr(
                challenges::Column::Revision,
                Expr::col(challenges::Column::Revision).add(1),
            )
            .col_expr(
                challenges::Column::UpdatedAtMs,
                Expr::value(crate::clock::db_now().timestamp_millis()),
            )
            .filter(challenges::Column::Id.eq(id))
            .filter(challenges::Column::State.is_in(["pending", "candidate"]))
            .exec(&tx)
            .await?;
        if changed.rows_affected > 0 {
            append_audit_on(
                &tx,
                AuditEvent {
                    actor_user_id: Some(user_id),
                    actor_plugin_id: None,
                    action: "identity.binding_cancelled",
                    result: "success",
                    subject_user_id: Some(user_id),
                    group_id: None,
                    operation_id: Some(id),
                    details: serde_json::json!({}),
                },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
