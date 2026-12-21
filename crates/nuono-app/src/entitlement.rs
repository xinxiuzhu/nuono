//! 部署级服务策略与统一功能权益模型。框架维护开源授权层（`nuono_entitlements`），
//! 服务周期、订单与价格由外部计费插件维护并通过事务接口写入授权层。
//!
//! 开源构建默认不注册任何策略提供者，所有群默认开放且不要求个人助手授权。
use std::sync::{Arc, OnceLock};

/// 权益主体类型：群组。
pub const SUBJECT_GROUP: &str = "group";
/// 权益主体类型：个人账号。
pub const SUBJECT_USER: &str = "user";
/// 全站默认用户额度对应的固定主体主键（通过独立 `FEATURE_AI_DEFAULT_USER_QUOTA` 键与单账号配额隔离）。
pub const DEFAULT_USER_QUOTA_SUBJECT_ID: i64 = 1;
/// 全站默认群组额度对应的固定主体主键（通过独立 `FEATURE_AI_DEFAULT_GROUP_QUOTA` 键与单群配额隔离）。
pub const DEFAULT_GROUP_QUOTA_SUBJECT_ID: i64 = 1;

/// 标准功能权益键：群机器人准入权限。
pub const FEATURE_GROUP_BOT_ACCESS: &str = "group:bot_access";
/// 标准功能权益键：网页端个人 AI 对话权限。
pub const FEATURE_USER_WEB_AI: &str = "user:web_ai";
/// 标准功能权益键：IM 平台私聊机器人权限。
pub const FEATURE_USER_PRIVATE_BOT: &str = "user:private_bot";
/// 标准功能权益键：群组或个人 AI 周期配额（Token / 次数）。
pub const FEATURE_AI_TOKEN_QUOTA: &str = "ai:token_quota";
/// 标准功能权益键：全站默认用户 AI 周期配额（未单独配置个人配额的账号自动继承）。
pub const FEATURE_AI_DEFAULT_USER_QUOTA: &str = "ai:default_user_quota";
/// 标准功能权益键：全站默认群组 AI 周期配额（未单独配置单群配额的群组自动继承）。
pub const FEATURE_AI_DEFAULT_GROUP_QUOTA: &str = "ai:default_group_quota";

/// AI Token 配额周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiTokenQuotaPeriod {
    Minute,
    Window,
    Hour,
    Day,
    Month,
}

/// 将滚动窗口秒数格式化为自然中文描述（如 1800 秒显示为「近 30 分钟」）。
#[must_use]
pub fn format_window_duration(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(86_400) {
        format!("近 {} 天", secs / 86_400)
    } else if secs > 0 && secs.is_multiple_of(3_600) {
        format!("近 {} 小时", secs / 3_600)
    } else if secs > 0 && secs.is_multiple_of(60) {
        format!("近 {} 分钟", secs / 60)
    } else {
        format!("近 {secs} 秒")
    }
}

impl AiTokenQuotaPeriod {
    pub fn label(self) -> &'static str {
        match self {
            Self::Minute => "本分钟",
            Self::Window => "滚动窗口",
            Self::Hour => "本小时",
            Self::Day => "今日",
            Self::Month => "本月",
        }
    }

    pub fn retry_hint(self) -> &'static str {
        match self {
            Self::Minute | Self::Window => "请稍后再试",
            Self::Hour => "请下小时再试",
            Self::Day => "请明日再试",
            Self::Month => "请下月再试",
        }
    }
}

/// AI 配额计量维度（按 Token 或按对话次数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiQuotaKind {
    #[default]
    Tokens,
    Requests,
}

/// 群组或个人可配置的 AI 周期上限（支持自然周期与自定义滚动窗口，任意项留空表示该周期不限制）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AiTokenQuotaLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minute_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hour_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minute_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hour_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month_requests: Option<u64>,
    /// 自定义滚动窗口时长（秒，60–2592000，例如 1800 表示每 30 分钟）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    /// 自定义滚动窗口内的 Token 上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
    /// 自定义滚动窗口内的对话次数上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_requests: Option<u64>,
}

/// 群组或个人在各周期内已消耗的计费 Token 数与请求次数。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AiTokenQuotaUsage {
    pub minute_tokens: u64,
    pub hour_tokens: u64,
    pub day_tokens: u64,
    pub month_tokens: u64,
    #[serde(default)]
    pub minute_requests: u64,
    #[serde(default)]
    pub hour_requests: u64,
    #[serde(default)]
    pub day_requests: u64,
    #[serde(default)]
    pub month_requests: u64,
    #[serde(default)]
    pub window_tokens: u64,
    #[serde(default)]
    pub window_requests: u64,
}

/// 群组或个人 AI 配额快照（含当前配置上限与各周期实测消耗）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AiTokenQuotaSnapshot {
    pub limits: AiTokenQuotaLimits,
    pub usage: AiTokenQuotaUsage,
}

/// 触发 AI 配额拦截时的具体超限明细。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AiTokenQuotaExceeded {
    pub subject_type: String,
    pub subject_id: i64,
    #[serde(default)]
    pub kind: AiQuotaKind,
    pub period: AiTokenQuotaPeriod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    pub used: u64,
    pub limit: u64,
}

impl AiTokenQuotaExceeded {
    /// 生成面向聊天或网页用户的清晰限额提示文案。
    pub fn user_message(&self) -> String {
        let scope = if self.subject_type == SUBJECT_GROUP {
            "本群"
        } else {
            "您的"
        };
        let period_label = match (self.period, self.window_secs) {
            (AiTokenQuotaPeriod::Window, Some(secs)) => format_window_duration(secs),
            _ => self.period.label().to_owned(),
        };
        match self.kind {
            AiQuotaKind::Tokens => format!(
                "{scope}{period_label} AI Token 额度已用完（已用 {} / 上限 {}），{}",
                self.used,
                self.limit,
                self.period.retry_hint()
            ),
            AiQuotaKind::Requests => format!(
                "{scope}{period_label} AI 对话次数已用完（已用 {} / 上限 {} 次），{}",
                self.used,
                self.limit,
                self.period.retry_hint()
            ),
        }
    }
}

impl AiTokenQuotaLimits {
    /// 全部周期均为不限。
    pub fn is_empty(&self) -> bool {
        self.minute_tokens.is_none()
            && self.hour_tokens.is_none()
            && self.day_tokens.is_none()
            && self.month_tokens.is_none()
            && self.minute_requests.is_none()
            && self.hour_requests.is_none()
            && self.day_requests.is_none()
            && self.month_requests.is_none()
            && self.window_tokens.is_none()
            && self.window_requests.is_none()
    }

    /// 合并同一主体下多条有效配额权益：按「取最高值」规则结算，
    /// 确保更高额度的有效授权自动覆盖较低的基础限额。
    #[must_use]
    pub fn merge_highest(items: &[Self]) -> Self {
        let max_opt = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        let mut merged = Self::default();
        // 滚动窗口单独按单位时间吞吐率选出最宽松的窗口，同窗口时长则直接取较高上限。
        let mut best_window: Option<(u64, Option<u64>, Option<u64>)> = None;
        for item in items {
            merged.minute_tokens = max_opt(merged.minute_tokens, item.minute_tokens);
            merged.hour_tokens = max_opt(merged.hour_tokens, item.hour_tokens);
            merged.day_tokens = max_opt(merged.day_tokens, item.day_tokens);
            merged.month_tokens = max_opt(merged.month_tokens, item.month_tokens);
            merged.minute_requests = max_opt(merged.minute_requests, item.minute_requests);
            merged.hour_requests = max_opt(merged.hour_requests, item.hour_requests);
            merged.day_requests = max_opt(merged.day_requests, item.day_requests);
            merged.month_requests = max_opt(merged.month_requests, item.month_requests);

            if let Some(secs) = item.window_secs.filter(|s| *s > 0)
                && (item.window_tokens.is_some() || item.window_requests.is_some())
            {
                best_window = match best_window {
                    None => Some((secs, item.window_tokens, item.window_requests)),
                    Some((cur_secs, cur_tok, cur_req)) if cur_secs == secs => Some((
                        cur_secs,
                        max_opt(cur_tok, item.window_tokens),
                        max_opt(cur_req, item.window_requests),
                    )),
                    Some((cur_secs, cur_tok, cur_req)) => {
                        let cur_rate = cur_tok
                            .or(cur_req)
                            .map_or(0.0, |v| v as f64 / cur_secs as f64);
                        let new_rate = item
                            .window_tokens
                            .or(item.window_requests)
                            .map_or(0.0, |v| v as f64 / secs as f64);
                        if new_rate > cur_rate
                            || ((new_rate - cur_rate).abs() < f64::EPSILON
                                && item.window_tokens.unwrap_or(0) > cur_tok.unwrap_or(0))
                        {
                            Some((secs, item.window_tokens, item.window_requests))
                        } else {
                            Some((cur_secs, cur_tok, cur_req))
                        }
                    }
                };
            }
        }
        if let Some((secs, tok, req)) = best_window {
            merged.window_secs = Some(secs);
            merged.window_tokens = tok;
            merged.window_requests = req;
        }
        merged
    }

    /// 校验所有已填配额均为正整数且不超过数据库计数上限。
    pub fn validate(&self) -> nuono_error::Result<()> {
        const MAX_TOKEN_LIMIT: u64 = 1_000_000_000_000;
        const MAX_REQUEST_LIMIT: u64 = 10_000_000;
        const MIN_WINDOW_SECS: u64 = 60;
        const MAX_WINDOW_SECS: u64 = 30 * 86_400;
        let has_window_limit = self.window_tokens.is_some() || self.window_requests.is_some();
        if has_window_limit {
            let secs = self.window_secs.ok_or_else(|| {
                nuono_error::NuonoError::Validation(
                    "配置滚动窗口配额时必须填写窗口时长（秒）".into(),
                )
            })?;
            if !(MIN_WINDOW_SECS..=MAX_WINDOW_SECS).contains(&secs) {
                return Err(nuono_error::NuonoError::Validation(format!(
                    "滚动窗口时长须为 {MIN_WINDOW_SECS} 至 {MAX_WINDOW_SECS} 秒（1 分钟至 30 天）"
                )));
            }
        } else if let Some(secs) = self.window_secs
            && !(MIN_WINDOW_SECS..=MAX_WINDOW_SECS).contains(&secs)
        {
            return Err(nuono_error::NuonoError::Validation(format!(
                "滚动窗口时长须为 {MIN_WINDOW_SECS} 至 {MAX_WINDOW_SECS} 秒（1 分钟至 30 天）"
            )));
        }
        for (name, value) in [
            ("每分钟 Token 上限", self.minute_tokens),
            ("滚动窗口 Token 上限", self.window_tokens),
            ("每小时 Token 上限", self.hour_tokens),
            ("每日 Token 上限", self.day_tokens),
            ("每月 Token 上限", self.month_tokens),
        ] {
            if let Some(limit) = value
                && (limit == 0 || limit > MAX_TOKEN_LIMIT)
            {
                return Err(nuono_error::NuonoError::Validation(format!(
                    "{name} 须为 1 至 {MAX_TOKEN_LIMIT} 之间的整数"
                )));
            }
        }
        for (name, value) in [
            ("每分钟次数上限", self.minute_requests),
            ("滚动窗口次数上限", self.window_requests),
            ("每小时次数上限", self.hour_requests),
            ("每日次数上限", self.day_requests),
            ("每月次数上限", self.month_requests),
        ] {
            if let Some(limit) = value
                && (limit == 0 || limit > MAX_REQUEST_LIMIT)
            {
                return Err(nuono_error::NuonoError::Validation(format!(
                    "{name} 须为 1 至 {MAX_REQUEST_LIMIT} 之间的整数"
                )));
            }
        }
        Ok(())
    }

    /// 按「分钟 → 滚动窗口 → 小时 → 日 → 月」顺序检查首个已达上限的周期（同时覆盖 Token 与次数配额）。
    pub fn first_exceeded(
        &self,
        subject_type: &str,
        subject_id: i64,
        usage: &AiTokenQuotaUsage,
    ) -> Option<AiTokenQuotaExceeded> {
        let checks = [
            (
                AiQuotaKind::Tokens,
                AiTokenQuotaPeriod::Minute,
                None,
                self.minute_tokens,
                usage.minute_tokens,
            ),
            (
                AiQuotaKind::Requests,
                AiTokenQuotaPeriod::Minute,
                None,
                self.minute_requests,
                usage.minute_requests,
            ),
            (
                AiQuotaKind::Tokens,
                AiTokenQuotaPeriod::Window,
                self.window_secs,
                self.window_tokens,
                usage.window_tokens,
            ),
            (
                AiQuotaKind::Requests,
                AiTokenQuotaPeriod::Window,
                self.window_secs,
                self.window_requests,
                usage.window_requests,
            ),
            (
                AiQuotaKind::Tokens,
                AiTokenQuotaPeriod::Hour,
                None,
                self.hour_tokens,
                usage.hour_tokens,
            ),
            (
                AiQuotaKind::Requests,
                AiTokenQuotaPeriod::Hour,
                None,
                self.hour_requests,
                usage.hour_requests,
            ),
            (
                AiQuotaKind::Tokens,
                AiTokenQuotaPeriod::Day,
                None,
                self.day_tokens,
                usage.day_tokens,
            ),
            (
                AiQuotaKind::Requests,
                AiTokenQuotaPeriod::Day,
                None,
                self.day_requests,
                usage.day_requests,
            ),
            (
                AiQuotaKind::Tokens,
                AiTokenQuotaPeriod::Month,
                None,
                self.month_tokens,
                usage.month_tokens,
            ),
            (
                AiQuotaKind::Requests,
                AiTokenQuotaPeriod::Month,
                None,
                self.month_requests,
                usage.month_requests,
            ),
        ];
        for (kind, period, window_secs, limit, used) in checks {
            if let Some(limit) = limit
                && used >= limit
            {
                return Some(AiTokenQuotaExceeded {
                    subject_type: subject_type.to_owned(),
                    subject_id,
                    kind,
                    period,
                    window_secs,
                    used,
                    limit,
                });
            }
        }
        None
    }
}

/// 权益来源：计费插件自动同步。
pub const SOURCE_BILLING: &str = "billing";
/// 权益来源：站长手动授权。
pub const SOURCE_MANUAL: &str = "manual";
/// 权益来源：试用授权。
pub const SOURCE_TRIAL: &str = "trial";

/// 权益状态：生效中。
pub const STATUS_ACTIVE: &str = "active";
/// 权益状态：已撤销。
pub const STATUS_REVOKED: &str = "revoked";

/// 运行时功能权益记录（对应核心表 `nuono_entitlements`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntitlementRecord {
    pub id: i64,
    pub subject_type: String,
    pub subject_id: i64,
    pub feature_key: String,
    pub source: String,
    pub source_ref: Option<String>,
    pub status: String,
    pub starts_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub limits_json: String,
    pub updated_at_ms: i64,
}

/// 写入或刷新功能权益的输入参数（按 `(subject_type, subject_id, feature_key, source)` 幂等覆盖）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntitlementUpsert {
    pub subject_type: String,
    pub subject_id: i64,
    pub feature_key: String,
    pub source: String,
    pub source_ref: Option<String>,
    pub starts_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub limits_json: String,
}

/// 群服务准入查询上下文。
///
/// 使用 `#[non_exhaustive]` 保护未来扩展（例如按插件、按功能维度做细粒度授权），
/// 避免新增维度破坏外部扩展插件的 `SemVer` 兼容性。
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GroupEntitlementQuery {
    group_id: i64,
    plugin_id: Option<String>,
    feature: Option<String>,
}

impl GroupEntitlementQuery {
    /// 针对规范化群主键构造基础准入查询。
    pub fn for_group(group_id: i64) -> Self {
        Self {
            group_id,
            plugin_id: None,
            feature: None,
        }
    }

    /// 附加目标插件标识，供支持按插件粒度授权的策略提供者使用。
    pub fn with_plugin(mut self, plugin_id: impl Into<String>) -> Self {
        self.plugin_id = Some(plugin_id.into());
        self
    }

    /// 附加目标功能标识，供支持按功能模块授权的策略提供者使用。
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.feature = Some(feature.into());
        self
    }

    /// 规范化群主键（框架 `groups.id`，对应具体的 `(platform, namespace, native_group_id)`）。
    #[must_use]
    pub fn group_id(&self) -> i64 {
        self.group_id
    }

    /// 可选目标插件标识。
    #[must_use]
    pub fn plugin_id(&self) -> Option<&str> {
        self.plugin_id.as_deref()
    }

    /// 可选目标功能标识。
    #[must_use]
    pub fn feature(&self) -> Option<&str> {
        self.feature.as_deref()
    }
}

/// 个人账号服务准入查询上下文（用于私聊机器人、个人助手等用户维度准入）。
///
/// 使用 `#[non_exhaustive]` 保护未来扩展（例如按插件、按功能维度做细粒度授权），
/// 避免新增维度破坏外部扩展插件的 `SemVer` 兼容性。
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UserEntitlementQuery {
    user_id: i64,
    plugin_id: Option<String>,
    feature: Option<String>,
}

impl UserEntitlementQuery {
    /// 针对规范化用户主键构造基础准入查询。
    pub fn for_user(user_id: i64) -> Self {
        Self {
            user_id,
            plugin_id: None,
            feature: None,
        }
    }

    /// 附加目标插件标识，供支持按插件粒度授权的策略提供者使用。
    pub fn with_plugin(mut self, plugin_id: impl Into<String>) -> Self {
        self.plugin_id = Some(plugin_id.into());
        self
    }

    /// 附加目标功能标识（如 [`FEATURE_USER_PRIVATE_BOT`]、[`FEATURE_USER_WEB_AI`]）。
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.feature = Some(feature.into());
        self
    }

    /// 规范化用户主键（框架 `nuono_users.id`）。
    #[must_use]
    pub fn user_id(&self) -> i64 {
        self.user_id
    }

    /// 可选目标插件标识。
    #[must_use]
    pub fn plugin_id(&self) -> Option<&str> {
        self.plugin_id.as_deref()
    }

    /// 可选目标功能标识。
    #[must_use]
    pub fn feature(&self) -> Option<&str> {
        self.feature.as_deref()
    }
}

/// 服务准入判定结果。
#[must_use = "访问准入判定结果必须显式处理，不能静默丢弃"]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntitlementDecision {
    /// 允许提供服务。
    Allowed,
    /// 静默拒绝提供服务（不向聊天会话发送回复）；可选附带面向日志或诊断的说明。
    Denied { reason: Option<String> },
    /// 拒绝提供服务，并在用户显式交互（发指令或 `@机器人`）时向会话回复引导提示；
    /// 群内普通闲聊仍由宿主静默忽略。
    ReplyDeny {
        message: String,
        reason: Option<String>,
    },
}

impl EntitlementDecision {
    /// 构造静默拒绝决定。
    pub fn denied() -> Self {
        Self::Denied { reason: None }
    }

    /// 构造带日志诊断说明的静默拒绝决定。
    pub fn denied_with_reason(reason: impl Into<String>) -> Self {
        Self::Denied {
            reason: Some(reason.into()),
        }
    }

    /// 构造带用户引导回复文案的拒绝决定。
    pub fn reply_deny(message: impl Into<String>) -> Self {
        Self::ReplyDeny {
            message: message.into(),
            reason: None,
        }
    }

    /// 构造同时带用户引导回复与日志诊断说明的拒绝决定。
    pub fn reply_deny_with_reason(message: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::ReplyDeny {
            message: message.into(),
            reason: Some(reason.into()),
        }
    }

    /// 判定是否放行。
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// 若为带引导回复的拒绝且文案非空，返回面向用户的提示文本。
    #[must_use]
    pub fn reply_message(&self) -> Option<&str> {
        match self {
            Self::ReplyDeny { message, .. } if !message.trim().is_empty() => Some(message.as_str()),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
pub trait ServiceEntitlement: Send + Sync {
    /// 查询群服务权益状态。错误、超时和提供者异常均拒绝服务；不在此执行履约。
    async fn check_group(
        &self,
        query: &GroupEntitlementQuery,
    ) -> nuono_error::Result<EntitlementDecision>;

    /// 查询个人账号服务准入状态（如 IM 私聊机器人准入）。默认放行，仅需个人维度访问控制的策略提供者按需覆写。
    async fn check_user(
        &self,
        _query: &UserEntitlementQuery,
    ) -> nuono_error::Result<EntitlementDecision> {
        Ok(EntitlementDecision::Allowed)
    }

    fn requires_assistant_grant(&self) -> bool {
        false
    }
}

#[derive(Debug, Default)]
pub struct AllActive;
#[async_trait::async_trait]
impl ServiceEntitlement for AllActive {
    async fn check_group(
        &self,
        _query: &GroupEntitlementQuery,
    ) -> nuono_error::Result<EntitlementDecision> {
        Ok(EntitlementDecision::Allowed)
    }
}
static ENTITLEMENT: OnceLock<Arc<dyn ServiceEntitlement>> = OnceLock::new();
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("群服务策略已注册；更换部署级实现需要重启")]
pub struct ServiceEntitlementAlreadyRegistered;
/// 注册进程级静态服务准入策略提供者（仅可注册一次）。
///
/// # Errors
/// 若当前进程已注册过静态策略提供者，则返回 [`ServiceEntitlementAlreadyRegistered`]。
pub fn set_service_entitlement(
    entitlement: impl ServiceEntitlement + 'static,
) -> Result<(), ServiceEntitlementAlreadyRegistered> {
    register_with(&ENTITLEMENT, Arc::new(entitlement))
}
fn register_with(
    slot: &OnceLock<Arc<dyn ServiceEntitlement>>,
    policy: Arc<dyn ServiceEntitlement>,
) -> Result<(), ServiceEntitlementAlreadyRegistered> {
    slot.set(policy)
        .map_err(|_| ServiceEntitlementAlreadyRegistered)
}

/// 是否已注册任意部署级或插件级群服务权益策略提供者。
///
/// 在纯开源模式（返回 `false`）下，所有群默认放行，列表接口可跳过逐群异步检查。
pub fn has_entitlement_provider() -> bool {
    ENTITLEMENT.get().is_some() || crate::plugin_extensions::has_entitlement_provider()
}

/// 查询群服务完整权益决定。未安装任何策略提供者时默认放行（开源模式）。
pub async fn check_group_entitlement(query: &GroupEntitlementQuery) -> EntitlementDecision {
    let static_decision = check_with(&ENTITLEMENT, query).await;
    if !static_decision.is_allowed() {
        return static_decision;
    }
    crate::plugin_extensions::check_group_allowed(query).await
}

pub async fn is_group_active(group_id: i64) -> bool {
    check_group_entitlement(&GroupEntitlementQuery::for_group(group_id))
        .await
        .is_allowed()
}

/// 查询个人账号完整权益决定。未安装任何策略提供者时默认放行（开源模式）。
pub async fn check_user_entitlement(query: &UserEntitlementQuery) -> EntitlementDecision {
    let static_decision = check_user_with(&ENTITLEMENT, query).await;
    if !static_decision.is_allowed() {
        return static_decision;
    }
    crate::plugin_extensions::check_user_allowed(query).await
}

/// 判定个人账号在指定功能维度下是否具备有效服务权益。
pub async fn is_user_active(user_id: i64, feature: &str) -> bool {
    check_user_entitlement(&UserEntitlementQuery::for_user(user_id).with_feature(feature))
        .await
        .is_allowed()
}

pub fn requires_assistant_grant() -> bool {
    ENTITLEMENT.get().is_some_and(|p| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.requires_assistant_grant()
        }))
        .unwrap_or(true)
    }) || crate::plugin_extensions::assistant_grant_required()
}
async fn check_with(
    slot: &OnceLock<Arc<dyn ServiceEntitlement>>,
    query: &GroupEntitlementQuery,
) -> EntitlementDecision {
    match slot.get() {
        None => EntitlementDecision::Allowed,
        Some(provider) => query_provider(provider.clone(), query.clone()).await,
    }
}
async fn check_user_with(
    slot: &OnceLock<Arc<dyn ServiceEntitlement>>,
    query: &UserEntitlementQuery,
) -> EntitlementDecision {
    match slot.get() {
        None => EntitlementDecision::Allowed,
        Some(provider) => query_user_provider(provider.clone(), query.clone()).await,
    }
}
#[cfg(test)]
async fn active_with(slot: &OnceLock<Arc<dyn ServiceEntitlement>>, group_id: i64) -> bool {
    check_with(slot, &GroupEntitlementQuery::for_group(group_id))
        .await
        .is_allowed()
}
/// 在独立后台任务中调用策略提供者以隔离潜在的 panic，并在超时（2 秒）时中止任务并默认拒绝放行。
pub(crate) async fn query_provider(
    provider: Arc<dyn ServiceEntitlement>,
    query: GroupEntitlementQuery,
) -> EntitlementDecision {
    struct Query(tokio::task::JoinHandle<nuono_error::Result<EntitlementDecision>>);
    impl Drop for Query {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = Query(tokio::spawn(
        async move { provider.check_group(&query).await },
    ));
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut task.0).await {
        Ok(Ok(Ok(decision))) => decision,
        Ok(_) | Err(_) => EntitlementDecision::denied(),
    }
}
/// 在独立后台任务中调用个人权益策略提供者，隔离 panic 并在 2 秒超时后默认拒绝放行。
pub(crate) async fn query_user_provider(
    provider: Arc<dyn ServiceEntitlement>,
    query: UserEntitlementQuery,
) -> EntitlementDecision {
    struct Query(tokio::task::JoinHandle<nuono_error::Result<EntitlementDecision>>);
    impl Drop for Query {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = Query(tokio::spawn(
        async move { provider.check_user(&query).await },
    ));
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut task.0).await {
        Ok(Ok(Ok(decision))) => decision,
        Ok(_) | Err(_) => EntitlementDecision::denied(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn default_open_and_registered_target_policy_is_stable() {
        struct OnlySeven;
        #[async_trait::async_trait]
        impl ServiceEntitlement for OnlySeven {
            async fn check_group(
                &self,
                query: &GroupEntitlementQuery,
            ) -> nuono_error::Result<EntitlementDecision> {
                if query.group_id() == 7 {
                    Ok(EntitlementDecision::Allowed)
                } else {
                    Ok(EntitlementDecision::denied_with_reason("unpaid"))
                }
            }
        }
        let slot = OnceLock::new();
        assert!(active_with(&slot, 8).await);
        register_with(&slot, Arc::new(OnlySeven)).unwrap();
        assert!(active_with(&slot, 7).await);
        assert!(!active_with(&slot, 8).await);
        assert_eq!(
            register_with(&slot, Arc::new(AllActive)),
            Err(ServiceEntitlementAlreadyRegistered)
        );
        assert!(!active_with(&slot, 8).await);
    }
    #[tokio::test]
    async fn stalled_provider_denies_instead_of_free_service() {
        struct Stalled;
        #[async_trait::async_trait]
        impl ServiceEntitlement for Stalled {
            async fn check_group(
                &self,
                _: &GroupEntitlementQuery,
            ) -> nuono_error::Result<EntitlementDecision> {
                std::future::pending().await
            }
        }
        assert!(
            !query_provider(Arc::new(Stalled), GroupEntitlementQuery::for_group(7))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn reply_deny_and_user_entitlement_semantics_work_independently() {
        struct AccessPolicy;
        #[async_trait::async_trait]
        impl ServiceEntitlement for AccessPolicy {
            async fn check_group(
                &self,
                query: &GroupEntitlementQuery,
            ) -> nuono_error::Result<EntitlementDecision> {
                if query.group_id() == 10 {
                    Ok(EntitlementDecision::Allowed)
                } else {
                    Ok(EntitlementDecision::reply_deny_with_reason(
                        "本群尚未激活机器人服务，请发送 /service 申请或查看指引",
                        "group_inactive",
                    ))
                }
            }

            async fn check_user(
                &self,
                query: &UserEntitlementQuery,
            ) -> nuono_error::Result<EntitlementDecision> {
                if query.user_id() == 99 && query.feature() == Some(FEATURE_USER_PRIVATE_BOT) {
                    Ok(EntitlementDecision::Allowed)
                } else {
                    Ok(EntitlementDecision::reply_deny(
                        "当前账号尚未启用私聊机器人服务",
                    ))
                }
            }
        }

        let group_denied =
            query_provider(Arc::new(AccessPolicy), GroupEntitlementQuery::for_group(11)).await;
        assert!(!group_denied.is_allowed());
        assert_eq!(
            group_denied.reply_message(),
            Some("本群尚未激活机器人服务，请发送 /service 申请或查看指引")
        );

        let user_allowed = query_user_provider(
            Arc::new(AccessPolicy),
            UserEntitlementQuery::for_user(99).with_feature(FEATURE_USER_PRIVATE_BOT),
        )
        .await;
        assert!(user_allowed.is_allowed());
        assert_eq!(user_allowed.reply_message(), None);

        let user_denied = query_user_provider(
            Arc::new(AccessPolicy),
            UserEntitlementQuery::for_user(100).with_feature(FEATURE_USER_PRIVATE_BOT),
        )
        .await;
        assert!(!user_denied.is_allowed());
        assert_eq!(
            user_denied.reply_message(),
            Some("当前账号尚未启用私聊机器人服务")
        );
    }
}
