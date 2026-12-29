//! 入站消息过滤策略（黑名单、关键词与正则过滤）及存储层抽象接口。

use nuono_error::{NuonoError, Result};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{error, info, warn};

/// 过滤正则的最大编译状态机体积（1 MiB），与数据库表管理校验上限保持一致。
const MAX_FILTER_REGEX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterResponse {
    Continue,
    Stop,
}

/// 单条已启用的消息内容过滤规则原始描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterRuleSpec {
    pub pattern: String,
    pub match_mode: String,
}

#[derive(Debug)]
enum LogicMatcher {
    All(Vec<String>),
    Any(Vec<String>),
    Contains(String),
}

impl LogicMatcher {
    fn compile(pattern: &str) -> Self {
        if pattern.contains('+') {
            Self::All(
                pattern
                    .split('+')
                    .map(|part| part.trim().to_owned())
                    .collect(),
            )
        } else if pattern.contains('|') {
            Self::Any(
                pattern
                    .split('|')
                    .map(|part| part.trim().to_owned())
                    .collect(),
            )
        } else {
            Self::Contains(pattern.to_owned())
        }
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::All(parts) => parts.iter().all(|part| text.contains(part.as_str())),
            Self::Any(parts) => parts.iter().any(|part| text.contains(part.as_str())),
            Self::Contains(needle) => text.contains(needle.as_str()),
        }
    }
}

#[derive(Debug)]
enum CompiledReceiveRule {
    Simple {
        pattern: String,
    },
    Logic {
        pattern: String,
        matcher: LogicMatcher,
    },
    Regex {
        pattern: String,
        compiled: std::result::Result<Regex, String>,
    },
}

impl CompiledReceiveRule {
    fn compile(spec: FilterRuleSpec) -> Self {
        match spec.match_mode.as_str() {
            "regex" => {
                let compiled = RegexBuilder::new(&spec.pattern)
                    .size_limit(MAX_FILTER_REGEX_BYTES)
                    .build()
                    .map_err(|err| err.to_string());
                Self::Regex {
                    pattern: spec.pattern,
                    compiled,
                }
            }
            "logic" => {
                let matcher = LogicMatcher::compile(&spec.pattern);
                Self::Logic {
                    pattern: spec.pattern,
                    matcher,
                }
            }
            _ => Self::Simple {
                pattern: spec.pattern,
            },
        }
    }

    fn pattern(&self) -> &str {
        match self {
            Self::Simple { pattern }
            | Self::Logic { pattern, .. }
            | Self::Regex { pattern, .. } => pattern,
        }
    }

    fn is_match(&self, text: &str) -> Result<bool> {
        match self {
            Self::Simple { pattern } => Ok(text.contains(pattern.as_str())),
            Self::Logic { matcher, .. } => Ok(matcher.is_match(text)),
            Self::Regex { compiled, .. } => match compiled {
                Ok(regex) => Ok(regex.is_match(text)),
                Err(message) => Err(NuonoError::EventProcessing(format!(
                    "过滤正则表达式无效：{message}"
                ))),
            },
        }
    }
}

/// 已编译的入站过滤规则与黑名单不可变快照，供消息热路径零分配复用。
#[derive(Debug, Default)]
pub struct CompiledFilterSnapshot {
    user_blacklist: HashSet<String>,
    group_blacklist: HashSet<String>,
    other_blacklists: HashSet<(String, String)>,
    receive_rules: Vec<CompiledReceiveRule>,
    raw_rules_by_type: std::collections::HashMap<String, Vec<FilterRuleSpec>>,
}

impl CompiledFilterSnapshot {
    /// 从原始数据库启用行一次性构造不可变快照，并预编译所有 `receive` 过滤规则。
    #[must_use]
    pub fn build(
        user_blacklist: HashSet<String>,
        group_blacklist: HashSet<String>,
        other_blacklists: HashSet<(String, String)>,
        raw_rules_by_type: std::collections::HashMap<String, Vec<FilterRuleSpec>>,
    ) -> Self {
        let receive_rules = raw_rules_by_type
            .get("receive")
            .into_iter()
            .flatten()
            .cloned()
            .map(CompiledReceiveRule::compile)
            .collect();
        Self {
            user_blacklist,
            group_blacklist,
            other_blacklists,
            receive_rules,
            raw_rules_by_type,
        }
    }

    /// 检查指定类型与目标 ID 是否命中黑名单。
    #[must_use]
    pub fn is_blacklisted(&self, kind: &str, id: &str) -> bool {
        match kind {
            "user" => self.user_blacklist.contains(id),
            "group" => self.group_blacklist.contains(id),
            other => self
                .other_blacklists
                .iter()
                .any(|(stored_kind, stored_id)| stored_kind == other && stored_id == id),
        }
    }

    /// 按类型读取已启用的原始过滤规则列表。
    #[must_use]
    pub fn rules_for_type(&self, filter_type: &str) -> &[FilterRuleSpec] {
        self.raw_rules_by_type
            .get(filter_type)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// 依次评估预编译入站过滤规则，命中时返回对应规则文本。
    pub fn match_receive(&self, text: &str) -> Result<Option<&str>> {
        for rule in &self.receive_rules {
            if rule.is_match(text)? {
                return Ok(Some(rule.pattern()));
            }
        }
        Ok(None)
    }
}

/// 校验消息过滤规则的合法性，避免非法正则或未知模式入库后导致全站入站消息被 fail-closed 拦截。
pub fn validate_filter_rule(filter_type: &str, pattern: &str, match_mode: &str) -> Result<()> {
    if filter_type != "receive" {
        return Err(NuonoError::InvalidInput(
            "过滤类型目前仅支持入站消息（receive）".into(),
        ));
    }
    if pattern.trim().is_empty() {
        return Err(NuonoError::InvalidInput("匹配规则不能为空".into()));
    }
    match match_mode {
        "simple" | "logic" => Ok(()),
        "regex" => {
            RegexBuilder::new(pattern)
                .size_limit(MAX_FILTER_REGEX_BYTES)
                .build()
                .map_err(|err| NuonoError::InvalidInput(format!("正则表达式语法无效：{err}")))?;
            Ok(())
        }
        _ => Err(NuonoError::InvalidInput(
            "匹配模式仅支持 simple、logic 或 regex".into(),
        )),
    }
}

pub struct FilterHandler {
    db: Arc<dyn FilterStore>,
}

impl FilterHandler {
    pub fn new(db: impl FilterStore + 'static) -> Self {
        Self { db: Arc::new(db) }
    }

    fn apply_prefix_protection<'a>(&self, text: &'a str) -> Cow<'a, str> {
        const PROTECTED_PREFIXES: [&str; 2] = ["rt", "/"];
        for prefix in PROTECTED_PREFIXES {
            if text.starts_with(prefix) {
                return Cow::Owned(format!("[禁止诱导触发] {text}"));
            }
        }
        Cow::Borrowed(text)
    }

    /// 供事件运行时调用的过滤入口：当过滤评估出现内部错误时，统一按拦截（`Stop`）处理以确保安全
    /// （避免外层运行时将 `Err` 当成非致命错误继续放行）。
    pub async fn handle_event(&self, event: &Value) -> Result<FilterResponse> {
        self.handle_event_with_service_bypass(event, false).await
    }

    /// 供已豁免服务准入门禁的服务型插件自助指令调用：仍严格执行黑名单、手动关群与内容过滤，仅不因部署级策略未授权而拦死。
    pub async fn handle_event_for_service_only(&self, event: &Value) -> Result<FilterResponse> {
        self.handle_event_with_service_bypass(event, true).await
    }

    async fn handle_event_with_service_bypass(
        &self,
        event: &Value,
        bypass_entitlement: bool,
    ) -> Result<FilterResponse> {
        match self.evaluate_event_inner(event, bypass_entitlement).await {
            Ok(response) => Ok(response),
            Err(err) => {
                error!(error = %err, "Security filter evaluation failed; blocking event");
                Ok(FilterResponse::Stop)
            }
        }
    }

    /// 执行消息过滤规则评估，将明确的规则拦截（`Ok(FilterResponse::Stop)`）与底层数据库/正则配置错误（`Err`）区分开。
    pub async fn evaluate_event(&self, event: &Value) -> Result<FilterResponse> {
        self.evaluate_event_inner(event, false).await
    }

    async fn evaluate_event_inner(
        &self,
        event: &Value,
        bypass_entitlement: bool,
    ) -> Result<FilterResponse> {
        let post_type = event.get("post_type").and_then(|t| t.as_str());
        if !matches!(post_type, Some("message" | "notice")) {
            return Ok(FilterResponse::Continue);
        }
        let is_notice = post_type == Some("notice");

        let bot_id = if is_notice {
            optional_identity_string(event, "self_id")?.unwrap_or_else(|| "0".to_string())
        } else {
            identity_string(event, "self_id")?
        };
        let user_id = if is_notice {
            optional_identity_string(event, "user_id")?
                .or(optional_identity_string(event, "operator_id")?)
        } else {
            Some(identity_string(event, "user_id")?)
        };
        let group_id = optional_identity_string(event, "group_id")?;

        let snapshot = self.db.filter_snapshot().await?;

        if let Some(uid) = &user_id
            && snapshot.is_blacklisted("user", uid)
        {
            warn!("Blocked blacklisted user: {}", uid);
            let _ = self
                .db
                .add_log("WARN", &bot_id, &format!("🚫 拦截黑名单用户: {}", uid))
                .await;
            return Ok(FilterResponse::Stop);
        }

        if let Some(gid) = &group_id {
            if snapshot.is_blacklisted("group", gid) {
                warn!("Blocked blacklisted group: {}", gid);
                let _ = self
                    .db
                    .add_log("WARN", &bot_id, &format!("🚫 拦截黑名单群: {}", gid))
                    .await;
                return Ok(FilterResponse::Stop);
            }

            // 其他平台已由运行时使用完整 ConversationRef 校验，不能用裸群号查询 OneBot 对象。
            if event
                .get("platform")
                .and_then(Value::as_str)
                .is_none_or(|platform| platform == "onebot")
            {
                let allowed = if bypass_entitlement {
                    self.db.is_group_manually_enabled(gid).await?
                } else {
                    self.db.is_group_enabled(gid).await?
                };
                if !allowed {
                    warn!("Blocked disabled or expired group: {}", gid);
                    let _ = self
                        .db
                        .add_log("WARN", &bot_id, &format!("🚫 拦截已禁用/过期群: {}", gid))
                        .await;
                    return Ok(FilterResponse::Stop);
                }
            }
        }

        // 通知事件没有正文内容，完成黑名单与群启用检查后直接放行。
        if is_notice {
            return Ok(FilterResponse::Continue);
        }

        let raw_text = event
            .get("raw_message")
            .and_then(|m| m.as_str())
            .unwrap_or("");
        let message_text = self.apply_prefix_protection(raw_text);

        if let Some(pattern) = snapshot.match_receive(&message_text)? {
            info!("Message filtered by rule: {}", pattern);
            let _ = self
                .db
                .add_log(
                    "INFO",
                    &bot_id,
                    &format!("🔇 消息被过滤规则拦截: {}", pattern),
                )
                .await;
            return Ok(FilterResponse::Stop);
        }

        Ok(FilterResponse::Continue)
    }
}

fn identity_string(event: &Value, key: &str) -> Result<String> {
    optional_identity_string(event, key)?.ok_or_else(|| {
        NuonoError::EventProcessing(format!("message event is missing identity field {key}"))
    })
}

fn optional_identity_string(event: &Value, key: &str) -> Result<Option<String>> {
    match event.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.clone())),
        Some(Value::Number(value)) => Ok(Some(value.to_string())),
        Some(Value::String(_)) => Err(NuonoError::EventProcessing(format!(
            "identity field {key} cannot be empty"
        ))),
        Some(_) => Err(NuonoError::EventProcessing(format!(
            "identity field {key} must be a number or string"
        ))),
    }
}

#[async_trait::async_trait]
pub trait FilterStore: Send + Sync {
    async fn filter_snapshot(&self) -> Result<Arc<CompiledFilterSnapshot>>;
    async fn is_group_enabled(&self, group: &str) -> Result<bool>;
    /// 仅检查群组是否未被管理员手动禁用（不校验部署级服务准入策略）。
    async fn is_group_manually_enabled(&self, group: &str) -> Result<bool> {
        self.is_group_enabled(group).await
    }
    async fn add_log(&self, level: &str, bot: &str, message: &str) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filter_identity_accepts_native_string_ids() {
        let event = serde_json::json!({
            "self_id": "cli_app",
            "user_id": "ou_user",
            "group_id": "oc_chat"
        });

        assert_eq!(identity_string(&event, "self_id").unwrap(), "cli_app");
        assert_eq!(identity_string(&event, "user_id").unwrap(), "ou_user");
        assert_eq!(
            optional_identity_string(&event, "group_id")
                .unwrap()
                .as_deref(),
            Some("oc_chat")
        );
    }

    #[test]
    fn filter_rule_validation_rejects_bad_regex_and_unknown_modes() {
        assert!(validate_filter_rule("receive", "广告", "simple").is_ok());
        assert!(validate_filter_rule("receive", "加群+返利", "logic").is_ok());
        assert!(validate_filter_rule("receive", r"^\[广告\]", "regex").is_ok());
        assert!(validate_filter_rule("receive", "   ", "simple").is_err());
        assert!(validate_filter_rule("send", "广告", "simple").is_err());
        assert!(validate_filter_rule("receive", "广告", "glob").is_err());
        assert!(validate_filter_rule("receive", "[unclosed", "regex").is_err());
    }

    #[test]
    fn compiled_filter_snapshot_matches_blacklists_and_precompiled_rules() {
        let mut rules = std::collections::HashMap::new();
        rules.insert(
            "receive".to_owned(),
            vec![
                FilterRuleSpec {
                    pattern: "违禁词".to_owned(),
                    match_mode: "simple".to_owned(),
                },
                FilterRuleSpec {
                    pattern: "加群 + 返利".to_owned(),
                    match_mode: "logic".to_owned(),
                },
                FilterRuleSpec {
                    pattern: "代充|刷钻".to_owned(),
                    match_mode: "logic".to_owned(),
                },
                FilterRuleSpec {
                    pattern: r"(?i)^promo-\d{3}$".to_owned(),
                    match_mode: "regex".to_owned(),
                },
            ],
        );
        let snapshot = CompiledFilterSnapshot::build(
            HashSet::from(["u1".to_owned()]),
            HashSet::from(["g1".to_owned()]),
            HashSet::from([("channel".to_owned(), "c1".to_owned())]),
            rules,
        );
        assert!(snapshot.is_blacklisted("user", "u1"));
        assert!(!snapshot.is_blacklisted("user", "u2"));
        assert!(snapshot.is_blacklisted("group", "g1"));
        assert!(snapshot.is_blacklisted("channel", "c1"));
        assert_eq!(
            snapshot.match_receive("包含违禁词").unwrap(),
            Some("违禁词")
        );
        assert_eq!(
            snapshot.match_receive("现在加群就有返利").unwrap(),
            Some("加群 + 返利")
        );
        assert_eq!(
            snapshot.match_receive("低价刷钻").unwrap(),
            Some("代充|刷钻")
        );
        assert_eq!(
            snapshot.match_receive("PROMO-123").unwrap(),
            Some(r"(?i)^promo-\d{3}$")
        );
        assert_eq!(snapshot.match_receive("普通聊天内容").unwrap(), None);

        let mut bad_rules = std::collections::HashMap::new();
        bad_rules.insert(
            "receive".to_owned(),
            vec![FilterRuleSpec {
                pattern: "[invalid".to_owned(),
                match_mode: "regex".to_owned(),
            }],
        );
        let broken = CompiledFilterSnapshot::build(
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            bad_rules,
        );
        assert!(broken.match_receive("hello").is_err());
    }
}
