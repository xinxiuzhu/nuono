//! 平台原生互动类内置 Agent 工具（如基于平台 `Capability::Poke` 的戳一戳与 `Capability::React` 的表情回应）。

use crate::{
    core::{RuntimeActionRouter, RuntimeBotRoute},
    error::{NuonoError, Result},
};
use dashmap::DashMap;
use nuono_agent::{
    AgentContext, AutonomyLevel,
    tool::{
        AgentTool, AgentToolContext, ToolRegistry, ToolResource, ToolRiskLevel, ToolScheduling,
    },
};
use nuono_app::{action::ActionAuthority, transport::TransportAction};
use nuono_domain::{
    Capability, ConversationRef, DeliveryTarget, IdentityKind, IdentityRef, IdentityScheme,
    NativeId, OutboundAction, Platform,
};
use nuono_plugin::core::runtime_transport::route_identity;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const POKE_TOOL_NAME: &str = "interaction.poke";
const REACT_TOOL_NAME: &str = "interaction.react";
/// 同一目标用户的戳一戳默认冷却时长，防止模型连续刷屏触发平台风控。
const POKE_COOLDOWN: Duration = Duration::from_secs(10);
/// 同一条消息同一表情的去重窗口，避免模型在单轮或紧邻轮次重复贴相同表情。
const REACT_DEDUPE_WINDOW: Duration = Duration::from_secs(60);
/// 冷却记录表的最大缓存条目数，超出时优先清理已过期记录，避免内存无界增长。
const MAX_COOLDOWN_ENTRIES: usize = 1024;

pub(crate) fn register(registry: &ToolRegistry, action_router: Arc<RuntimeActionRouter>) {
    let poke = PokeTool::new(Arc::clone(&action_router));
    if registry.get(poke.name()).is_none()
        && let Err(error) = registry.register(poke)
    {
        tracing::error!(%error, "内置戳一戳工具注册失败");
    }
    let react = ReactTool::new(action_router);
    if registry.get(react.name()).is_none()
        && let Err(error) = registry.register(react)
    {
        tracing::error!(%error, "内置表情回应工具注册失败");
    }
}

fn resolve_interaction_route(
    action_router: &RuntimeActionRouter,
    ctx: &AgentContext,
) -> Option<RuntimeBotRoute> {
    if ctx.account_chat.is_some() || !matches!(ctx.message_type.as_str(), "group" | "private") {
        return None;
    }
    if let Some(native) = &ctx.native {
        return action_router.resolve_route(
            native.bot.platform().as_str(),
            Some(native.bot.instance_id.as_str()),
            native.bot.account_id.value().as_str(),
        );
    }
    if ctx.bot_id <= 0 {
        return None;
    }
    action_router.resolve_route(&ctx.platform, None, &ctx.bot_id.to_string())
}

/// 清理超过容量上限的时间戳映射：先剔除已过期条目，仍超限时仅淘汰最旧一半，避免整表清空导致冷却重置。
fn prune_timestamp_map(map: &DashMap<String, Instant>, now: Instant, window: Duration) {
    map.retain(|_, ts| now.saturating_duration_since(*ts) < window);
    if map.len() >= MAX_COOLDOWN_ENTRIES {
        let mut entries: Vec<(String, Instant)> = map
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        let evict_count = entries.len().saturating_sub(MAX_COOLDOWN_ENTRIES / 2);
        if evict_count > 0 && evict_count < entries.len() {
            entries.select_nth_unstable_by_key(evict_count, |(_, ts)| *ts);
            for (key, _) in entries.into_iter().take(evict_count) {
                map.remove(&key);
            }
        }
    }
}

struct PokeTool {
    action_router: Arc<RuntimeActionRouter>,
    cooldown: Duration,
    cooldowns: DashMap<String, Instant>,
}

impl PokeTool {
    fn new(action_router: Arc<RuntimeActionRouter>) -> Self {
        Self::with_cooldown(action_router, POKE_COOLDOWN)
    }

    fn with_cooldown(action_router: Arc<RuntimeActionRouter>, cooldown: Duration) -> Self {
        Self {
            action_router,
            cooldown,
            cooldowns: DashMap::with_shard_amount(8),
        }
    }

    fn resolve_route(&self, ctx: &AgentContext) -> Option<RuntimeBotRoute> {
        resolve_interaction_route(&self.action_router, ctx)
    }
}

fn parse_optional_user_id(input: &Value) -> Result<Option<String>> {
    match input.get("user_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !trimmed.bytes().all(|byte| byte.is_ascii_digit()) || trimmed.starts_with('0') {
                return Err(NuonoError::Validation(
                    "user_id 必须是正整数或纯数字字符串".into(),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(Value::Number(num)) => {
            let Some(value) = num.as_i64().filter(|id| *id > 0) else {
                return Err(NuonoError::Validation("user_id 必须是大于 0 的整数".into()));
            };
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(NuonoError::Validation(
            "user_id 必须是正整数或纯数字字符串".into(),
        )),
    }
}

#[async_trait::async_trait]
impl AgentTool for PokeTool {
    fn name(&self) -> &str {
        POKE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "向当前聊天中的对方（或同群的指定群成员）发送一次平台原生的“戳一戳”轻互动。仅在互动语境自然、对方要求戳一戳或回戳时偶尔使用，切勿在每条回复中滥用或连续刷屏。省略 user_id 时默认戳当前发言人；在群聊中可传入对话上下文里已知的同群成员用户 ID 戳指定群友。"
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn input_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "user_id": {
                    "type": ["string", "integer", "null"],
                    "pattern": "^[1-9][0-9]*$",
                    "minimum": 1,
                    "maximum": 9007199254740991_i64,
                    "description": "可选的目标用户 ID。省略或传 null 时默认戳当前发言人；群聊中可传入同群其他成员的纯数字用户 ID，私聊中只能戳当前对话对象。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        let Some(route) = self.resolve_route(ctx) else {
            return false;
        };
        self.action_router
            .supports_capability(&route, Capability::Poke)
    }

    fn scheduling(&self, ctx: &AgentContext, input: &Value) -> ToolScheduling {
        let scope = ctx
            .group_id
            .map(|id| format!("group:{id}"))
            .unwrap_or_else(|| format!("private:{}", ctx.user_id));
        let target = parse_optional_user_id(input)
            .ok()
            .flatten()
            .unwrap_or_else(|| ctx.user_identity());
        ToolScheduling::concurrent([ToolResource::write(format!(
            "interaction.poke:{}:{}:{scope}:{target}",
            ctx.platform, ctx.bot_id
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let route = self
            .resolve_route(&ctx.agent)
            .ok_or_else(|| NuonoError::Connection("当前机器人连接不可用，无法发送戳一戳".into()))?;
        if !self
            .action_router
            .supports_capability(&route, Capability::Poke)
        {
            return Err(NuonoError::NotImplemented(
                "当前聊天平台不支持戳一戳能力".into(),
            ));
        }

        let speaker_id = ctx
            .agent
            .native
            .as_ref()
            .map(|native| native.actor.value().as_str().to_owned())
            .or_else(|| (ctx.agent.user_id > 0).then(|| ctx.agent.user_id.to_string()))
            .ok_or_else(|| NuonoError::Validation("当前会话缺少有效的发言人 ID".into()))?;
        let requested_user_id = parse_optional_user_id(&input)?;
        let platform = Platform::parse(&route.platform);

        let (delivery_target, target_user_id, group_id, scope_kind, scope_key) =
            match ctx.agent.message_type.as_str() {
                "group" => {
                    let group_id = ctx
                        .agent
                        .native
                        .as_ref()
                        .and_then(|native| match native.conversation.as_ref() {
                            Some(ConversationRef::Group { group }) => {
                                Some(group.value().as_str().to_owned())
                            }
                            _ => None,
                        })
                        .or_else(|| {
                            ctx.agent
                                .group_id
                                .filter(|id| *id > 0)
                                .map(|id| id.to_string())
                        })
                        .ok_or_else(|| {
                            NuonoError::Validation("当前群聊上下文缺少有效的群号".into())
                        })?;
                    let target_user_id = requested_user_id.unwrap_or(speaker_id);
                    let group_ref = IdentityRef::new(
                        platform.clone(),
                        IdentityKind::Group,
                        IdentityScheme::Native,
                        &group_id,
                        None::<String>,
                    )
                    .map_err(|error| NuonoError::Validation(error.to_string()))?;
                    let conversation = ConversationRef::group(group_ref)
                        .map_err(|error| NuonoError::Validation(error.to_string()))?;
                    let target = DeliveryTarget::conversation(conversation)
                        .map_err(|error| NuonoError::Validation(error.to_string()))?;
                    let scope_key = format!("group:{group_id}");
                    (target, target_user_id, Some(group_id), "group", scope_key)
                }
                "private" => {
                    if let Some(requested) = requested_user_id.as_deref()
                        && requested != speaker_id
                    {
                        return Err(NuonoError::PermissionDenied(
                            "私聊中只能戳当前对话对象，不能跨会话戳其他用户".into(),
                        ));
                    }
                    let actor_ref = IdentityRef::new(
                        platform.clone(),
                        IdentityKind::User,
                        IdentityScheme::Native,
                        &speaker_id,
                        None::<String>,
                    )
                    .map_err(|error| NuonoError::Validation(error.to_string()))?;
                    let target = DeliveryTarget::actor(actor_ref)
                        .map_err(|error| NuonoError::Validation(error.to_string()))?;
                    (target, speaker_id, None, "private", "private".to_owned())
                }
                _ => {
                    return Err(NuonoError::Validation("当前会话类型不支持戳一戳".into()));
                }
            };

        if target_user_id == route.bot_self_id {
            return Err(NuonoError::Validation("不能戳机器人自己".into()));
        }

        let cooldown_key = format!(
            "{}:{}:{scope_key}:{target_user_id}",
            route.platform, route.bot_self_id
        );
        let now = Instant::now();
        if let Some(last) = self.cooldowns.get(&cooldown_key)
            && let Some(remaining) = self
                .cooldown
                .checked_sub(now.saturating_duration_since(*last))
            && !remaining.is_zero()
        {
            let secs = remaining.as_secs().max(1);
            return Err(NuonoError::Validation(format!(
                "刚刚已经戳过对方了，请至少间隔 {secs} 秒后再试，避免刷屏"
            )));
        }

        let actor_ref = IdentityRef::new(
            platform,
            IdentityKind::User,
            IdentityScheme::Native,
            &target_user_id,
            None::<String>,
        )
        .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let bot =
            route_identity(&route).map_err(|error| NuonoError::Validation(error.to_string()))?;
        let request = TransportAction::new(
            bot,
            OutboundAction::Poke {
                target: delivery_target,
                actor: actor_ref,
            },
        )
        .with_authority(ActionAuthority::Agent {
            autonomy: AutonomyLevel::LowRiskTools,
            risk: ToolRiskLevel::LowRisk,
        });

        self.action_router
            .call_typed_routed(&route, request)
            .await?;

        let finished_at = Instant::now();
        if self.cooldowns.len() >= MAX_COOLDOWN_ENTRIES {
            prune_timestamp_map(&self.cooldowns, finished_at, self.cooldown);
        }
        self.cooldowns.insert(cooldown_key, finished_at);

        Ok(json!({
            "ok": true,
            "scope": scope_kind,
            "group_id": group_id,
            "target_user_id": target_user_id,
            "note": format!("已成功向用户 {target_user_id} 发出戳一戳，对方已收到；回复时请与已戳过的事实保持一致。"),
        }))
    }
}

struct ReactTool {
    action_router: Arc<RuntimeActionRouter>,
    dedupe_window: Duration,
    recent: DashMap<String, Instant>,
}

impl ReactTool {
    fn new(action_router: Arc<RuntimeActionRouter>) -> Self {
        Self::with_dedupe_window(action_router, REACT_DEDUPE_WINDOW)
    }

    fn with_dedupe_window(
        action_router: Arc<RuntimeActionRouter>,
        dedupe_window: Duration,
    ) -> Self {
        Self {
            action_router,
            dedupe_window,
            recent: DashMap::with_shard_amount(8),
        }
    }

    fn resolve_route(&self, ctx: &AgentContext) -> Option<RuntimeBotRoute> {
        resolve_interaction_route(&self.action_router, ctx)
    }
}

fn parse_optional_message_id(input: &Value) -> Result<Option<String>> {
    match input.get("message_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > 64
                || trimmed
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(NuonoError::Validation("message_id 格式无效".into()));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(Value::Number(num)) => {
            let Some(value) = num.as_i64().filter(|id| *id > 0) else {
                return Err(NuonoError::Validation(
                    "message_id 必须是大于 0 的整数或有效消息 ID 字符串".into(),
                ));
            };
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(NuonoError::Validation(
            "message_id 必须是整数或字符串".into(),
        )),
    }
}

/// 将 Emoji 字符、常见中文/英文简称或平台数字表情 ID 归一为 OneBot `set_msg_emoji_like` 可识别的 `emoji_id`。
fn normalize_onebot_emoji_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NuonoError::Validation("emoji 不能为空".into()));
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        let parsed = trimmed
            .parse::<u32>()
            .map_err(|_| NuonoError::Validation("数字表情 ID 超出有效范围".into()))?;
        if parsed == 0 {
            return Err(NuonoError::Validation("数字表情 ID 必须大于 0".into()));
        }
        return Ok(parsed.to_string());
    }
    // 去掉 Emoji 变体选择符（U+FE0F），确保 `❤️` 与 `❤` 等价匹配。
    let cleaned: String = trimmed.chars().filter(|&ch| ch != '\u{FE0F}').collect();
    let lower = cleaned.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "👍" | "赞" | "点赞" | "like" | "thumbs_up" | "+1" => Some("76"),
        "❤" | "♥" | "爱心" | "比心" | "心" | "heart" | "love" => Some("66"),
        "😂" | "笑哭" | "哈哈" | "haha" | "laugh" | "joy" => Some("128514"),
        "😮" | "😲" | "惊讶" | "哇" | "wow" | "surprised" => Some("128558"),
        "😢" | "😭" | "流泪" | "哭" | "cry" | "sad" => Some("128557"),
        "🎉" | "庆祝" | "撒花" | "party" | "tada" => Some("127881"),
        "🔥" | "火" | "燃" | "fire" => Some("128293"),
        "👌" | "ok" | "好的" => Some("128076"),
        "🙏" | "感谢" | "拜托" | "thanks" | "pray" => Some("128591"),
        "🤔" | "思考" | "think" => Some("129300"),
        "😊" | "微笑" | "开心" | "smile" => Some("14"),
        "😘" | "亲亲" | "么么哒" | "kiss" => Some("109"),
        "🌹" | "玫瑰" | "花" | "rose" => Some("63"),
        "👏" | "鼓掌" | "clap" => Some("128079"),
        "✨" | "星星" | "闪亮" | "sparkles" => Some("10024"),
        _ => None,
    };
    if let Some(id) = mapped {
        return Ok(id.to_owned());
    }
    let mut chars = cleaned.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && (ch as u32) >= 0x2000
    {
        return Ok((ch as u32).to_string());
    }
    Err(NuonoError::Validation(
        "不支持的表情值，请传入单个 Emoji 字符（如 👍、❤️、😂、🎉、🔥）、常见中文简称（如 赞、爱心、笑哭）或平台数字表情 ID".into(),
    ))
}

#[async_trait::async_trait]
impl AgentTool for ReactTool {
    fn name(&self) -> &str {
        REACT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "给当前聊天中的消息贴一个平台原生的表情回应（如 👍、❤️、😂、😮、🎉、🔥 等）。适合轻量表达赞同、笑场或共鸣；如果贴完表情后不需要再发文字回复，在群聊中可直接输出 [NO_REPLY] 保持静默。省略 message_id 时默认回应当前触发你的这条消息。"
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::LowRisk
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn input_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["emoji"],
            "properties": {
                "emoji": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 32,
                    "description": "要贴的表情，支持 Emoji 字符（如 👍、❤️、😂、🎉、🔥）、中文简称（如 赞、爱心、笑哭、惊讶）或数字表情 ID（如 76、66）。"
                },
                "message_id": {
                    "type": ["string", "integer", "null"],
                    "description": "可选的目标消息 ID。省略或传 null 时默认回应当前触发消息。"
                }
            }
        }))
    }

    fn is_available(&self, ctx: &AgentContext) -> bool {
        let Some(route) = self.resolve_route(ctx) else {
            return false;
        };
        let has_message = ctx
            .message_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        has_message
            && self
                .action_router
                .supports_capability(&route, Capability::React)
    }

    fn scheduling(&self, ctx: &AgentContext, input: &Value) -> ToolScheduling {
        let scope = ctx
            .group_id
            .map(|id| format!("group:{id}"))
            .unwrap_or_else(|| format!("private:{}", ctx.user_id));
        let msg = parse_optional_message_id(input)
            .ok()
            .flatten()
            .or_else(|| ctx.message_id.clone())
            .unwrap_or_else(|| "current".into());
        ToolScheduling::concurrent([ToolResource::write(format!(
            "interaction.react:{}:{}:{scope}:{msg}",
            ctx.platform, ctx.bot_id
        ))])
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> Result<Value> {
        let route = self.resolve_route(&ctx.agent).ok_or_else(|| {
            NuonoError::Connection("当前机器人连接不可用，无法发送表情回应".into())
        })?;
        if !self
            .action_router
            .supports_capability(&route, Capability::React)
        {
            return Err(NuonoError::NotImplemented(
                "当前聊天平台不支持表情回应能力".into(),
            ));
        }

        let raw_emoji = input
            .get("emoji")
            .and_then(Value::as_str)
            .ok_or_else(|| NuonoError::Validation("缺少必填参数 emoji".into()))?;
        let emoji_id = normalize_onebot_emoji_id(raw_emoji)?;

        let message_id_text = parse_optional_message_id(&input)?
            .or_else(|| {
                ctx.agent
                    .message_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| {
                NuonoError::Validation("当前消息缺少有效的 message_id，无法贴表情".into())
            })?;
        let message_id = NativeId::new(&message_id_text)
            .map_err(|error| NuonoError::Validation(error.to_string()))?;

        let platform = Platform::parse(&route.platform);
        let (delivery_target, scope_kind, scope_key) = match ctx.agent.message_type.as_str() {
            "group" => {
                let group_id = ctx
                    .agent
                    .native
                    .as_ref()
                    .and_then(|native| match native.conversation.as_ref() {
                        Some(ConversationRef::Group { group }) => {
                            Some(group.value().as_str().to_owned())
                        }
                        _ => None,
                    })
                    .or_else(|| {
                        ctx.agent
                            .group_id
                            .filter(|id| *id > 0)
                            .map(|id| id.to_string())
                    })
                    .ok_or_else(|| NuonoError::Validation("当前群聊上下文缺少有效的群号".into()))?;
                let group_ref = IdentityRef::new(
                    platform,
                    IdentityKind::Group,
                    IdentityScheme::Native,
                    &group_id,
                    None::<String>,
                )
                .map_err(|error| NuonoError::Validation(error.to_string()))?;
                let conversation = ConversationRef::group(group_ref)
                    .map_err(|error| NuonoError::Validation(error.to_string()))?;
                let target = DeliveryTarget::conversation(conversation)
                    .map_err(|error| NuonoError::Validation(error.to_string()))?;
                (target, "group", format!("group:{group_id}"))
            }
            "private" => {
                let speaker_id = ctx
                    .agent
                    .native
                    .as_ref()
                    .map(|native| native.actor.value().as_str().to_owned())
                    .or_else(|| (ctx.agent.user_id > 0).then(|| ctx.agent.user_id.to_string()))
                    .ok_or_else(|| NuonoError::Validation("当前私聊缺少有效的发言人 ID".into()))?;
                let actor_ref = IdentityRef::new(
                    platform,
                    IdentityKind::User,
                    IdentityScheme::Native,
                    &speaker_id,
                    None::<String>,
                )
                .map_err(|error| NuonoError::Validation(error.to_string()))?;
                let target = DeliveryTarget::actor(actor_ref)
                    .map_err(|error| NuonoError::Validation(error.to_string()))?;
                (target, "private", format!("private:{speaker_id}"))
            }
            _ => {
                return Err(NuonoError::Validation("当前会话类型不支持表情回应".into()));
            }
        };

        let dedupe_key = format!(
            "{}:{}:{scope_key}:{message_id_text}:{emoji_id}",
            route.platform, route.bot_self_id
        );
        let now = Instant::now();
        if let Some(last) = self.recent.get(&dedupe_key)
            && now.saturating_duration_since(*last) < self.dedupe_window
        {
            return Ok(json!({
                "ok": true,
                "already_reacted": true,
                "scope": scope_kind,
                "message_id": message_id_text,
                "emoji": raw_emoji.trim(),
                "emoji_id": emoji_id,
            }));
        }

        let bot =
            route_identity(&route).map_err(|error| NuonoError::Validation(error.to_string()))?;
        let request = TransportAction::new(
            bot,
            OutboundAction::React {
                target: delivery_target,
                message_id,
                reaction: emoji_id.clone(),
            },
        )
        .with_authority(ActionAuthority::Agent {
            autonomy: AutonomyLevel::LowRiskTools,
            risk: ToolRiskLevel::LowRisk,
        });

        self.action_router
            .call_typed_routed(&route, request)
            .await?;

        let finished_at = Instant::now();
        if self.recent.len() >= MAX_COOLDOWN_ENTRIES {
            prune_timestamp_map(&self.recent, finished_at, self.dedupe_window);
        }
        self.recent.insert(dedupe_key, finished_at);

        Ok(json!({
            "ok": true,
            "scope": scope_kind,
            "message_id": message_id_text,
            "emoji": raw_emoji.trim(),
            "emoji_id": emoji_id,
            "note": format!("已成功给消息 {message_id_text} 贴上表情回应（{}）。", raw_emoji.trim()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::RuntimeActionSink;
    use nuono_agent::tool::ToolExecutionStatus;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<Value>>);

    #[async_trait::async_trait]
    impl RuntimeActionSink for RecordingSink {
        async fn send_action(&self, action: Value) -> Result<()> {
            self.0.lock().unwrap().push(action);
            Ok(())
        }

        async fn call_action(&self, action: Value) -> Result<Value> {
            self.0.lock().unwrap().push(action);
            Ok(json!({"status": "ok"}))
        }
    }

    fn onebot_group_ctx(bot_id: i64, group_id: i64, user_id: i64) -> AgentContext {
        AgentContext::from_runtime_event(
            bot_id,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": group_id,
                "user_id": user_id,
                "raw_message": "戳我一下",
                "message": "戳我一下",
            }),
        )
        .unwrap()
    }

    fn onebot_private_ctx(bot_id: i64, user_id: i64) -> AgentContext {
        AgentContext::from_runtime_event(
            bot_id,
            &json!({
                "post_type": "message",
                "message_type": "private",
                "user_id": user_id,
                "raw_message": "戳我一下",
                "message": "戳我一下",
            }),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn poke_tool_lists_uniformly_and_validates_capability_at_execution() {
        let router = Arc::new(RuntimeActionRouter::new());
        let sink = Arc::new(RecordingSink::default());
        router.register(
            RuntimeBotRoute::new("onebot", "10000", "10000"),
            sink.clone(),
        );
        router.register(
            RuntimeBotRoute::new("qq_official", "qq-inst", "app-01"),
            sink.clone(),
        );
        router.register(
            RuntimeBotRoute::new("feishu", "fs-inst", "cli-01"),
            sink.clone(),
        );
        router.register(RuntimeBotRoute::new("telegram", "tg-inst", "9999"), sink);

        let registry = ToolRegistry::new();
        register(&registry, router);

        let onebot_group = onebot_group_ctx(10000, 30001, 20001);
        let onebot_private = onebot_private_ctx(10000, 20001);
        let mut onebot_channel = onebot_group.clone();
        onebot_channel.message_type = "channel".into();

        assert!(
            registry
                .chat_tools_for_context(&onebot_group, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == POKE_TOOL_NAME)
        );
        assert!(
            registry
                .chat_tools_for_context(&onebot_private, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == POKE_TOOL_NAME)
        );
        // ReplyOnly 自主等级下不暴露低风险工具。
        assert!(
            registry
                .chat_tools_for_context(&onebot_group, AutonomyLevel::ReplyOnly, false)
                .is_empty()
        );
        // 工具按统一风险等级发放：频道与 Web 个人助手也能看到戳一戳工具，执行时再校验平台能力。
        assert!(
            registry
                .chat_tools_for_context(&onebot_channel, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == POKE_TOOL_NAME)
        );
        assert!(
            registry
                .chat_tools_for_context(
                    &AgentContext::for_assistant(1, "hi".into()),
                    AutonomyLevel::LowRiskTools,
                    false
                )
                .iter()
                .any(|tool| tool.name == POKE_TOOL_NAME)
        );

        // 非 OneBot 平台（官Q、飞书、Telegram）同样列出工具，直接调用由工具自身按平台能力拒绝。
        for (platform, bot_id) in [("qq_official", 0), ("feishu", 0), ("telegram", 9999)] {
            let mut ctx = onebot_group.clone();
            ctx.platform = platform.into();
            ctx.bot_id = bot_id;
            assert!(
                registry
                    .chat_tools_for_context(&ctx, AutonomyLevel::LowRiskTools, false)
                    .iter()
                    .any(|tool| tool.name == POKE_TOOL_NAME)
            );
            let exec = registry
                .execute(
                    POKE_TOOL_NAME,
                    AutonomyLevel::LowRiskTools,
                    AgentToolContext::new(ctx),
                    json!({}),
                )
                .await;
            assert_eq!(exec.status, ToolExecutionStatus::Failed);
            assert!(
                exec.output["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("戳一戳"))
            );
        }
    }

    #[tokio::test]
    async fn poke_tool_dispatches_group_and_private_and_enforces_guardrails() {
        let router = Arc::new(RuntimeActionRouter::new());
        let sink = Arc::new(RecordingSink::default());
        router.register(
            RuntimeBotRoute::new("onebot", "10000", "10000"),
            sink.clone(),
        );

        let registry = ToolRegistry::new();
        registry
            .register(PokeTool::with_cooldown(router, Duration::from_secs(60)))
            .unwrap();

        let group_ctx = onebot_group_ctx(10000, 30001, 20001);
        // 1. 群聊省略 user_id，默认戳当前发言人。
        let res = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({}),
            )
            .await;
        assert_eq!(res.status, ToolExecutionStatus::Succeeded);
        assert_eq!(res.output["target_user_id"], "20001");

        // 2. 群聊传入同群其他成员的 user_id。
        let res = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({"user_id": "20002"}),
            )
            .await;
        assert_eq!(res.status, ToolExecutionStatus::Succeeded);
        assert_eq!(res.output["target_user_id"], "20002");

        // 3. 冷却期内重复戳同一人被拦截。
        let throttled = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({"user_id": 20001}),
            )
            .await;
        assert_eq!(throttled.status, ToolExecutionStatus::Failed);
        assert!(
            throttled.output["error"]
                .as_str()
                .unwrap_or("")
                .contains("间隔")
        );

        // 4. 禁止戳机器人自己。
        let self_poke = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx),
                json!({"user_id": "10000"}),
            )
            .await;
        assert_eq!(self_poke.status, ToolExecutionStatus::Failed);
        assert!(
            self_poke.output["error"]
                .as_str()
                .unwrap_or("")
                .contains("自己")
        );

        // 5. 私聊只能戳当前对话对象，拒绝跨私聊指定其他用户。
        let private_ctx = onebot_private_ctx(10000, 20005);
        let cross_private = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(private_ctx.clone()),
                json!({"user_id": "20006"}),
            )
            .await;
        assert_eq!(cross_private.status, ToolExecutionStatus::Failed);

        let private_ok = registry
            .execute(
                POKE_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(private_ctx),
                json!({}),
            )
            .await;
        assert_eq!(private_ok.status, ToolExecutionStatus::Succeeded);

        let calls = sink.0.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                json!({"action": "group_poke", "params": {"group_id": 30001, "user_id": 20001}}),
                json!({"action": "group_poke", "params": {"group_id": 30001, "user_id": 20002}}),
                json!({"action": "friend_poke", "params": {"user_id": 20005}}),
            ]
        );
    }

    #[tokio::test]
    async fn react_tool_normalizes_emojis_and_validates_context_at_execution() {
        assert_eq!(normalize_onebot_emoji_id("👍").unwrap(), "76");
        assert_eq!(normalize_onebot_emoji_id("❤️").unwrap(), "66");
        assert_eq!(normalize_onebot_emoji_id("笑哭").unwrap(), "128514");
        assert_eq!(normalize_onebot_emoji_id("76").unwrap(), "76");
        assert_eq!(normalize_onebot_emoji_id("🥳").unwrap(), "129395");
        assert!(normalize_onebot_emoji_id("not_an_emoji").is_err());

        let router = Arc::new(RuntimeActionRouter::new());
        let sink = Arc::new(RecordingSink::default());
        router.register(
            RuntimeBotRoute::new("onebot", "10000", "10000"),
            sink.clone(),
        );
        router.register(
            RuntimeBotRoute::new("qq_official", "qq-inst", "app-01"),
            sink.clone(),
        );

        let registry = ToolRegistry::new();
        register(&registry, router);

        let mut group_ctx = onebot_group_ctx(10000, 30001, 20001);
        // 工具按统一风险等级发放：缺少 message_id 时仍会列出，执行时再由工具校验消息上下文。
        assert!(
            registry
                .chat_tools_for_context(&group_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == REACT_TOOL_NAME)
        );
        let missing_message = registry
            .execute(
                REACT_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({"emoji": "👍"}),
            )
            .await;
        assert_eq!(missing_message.status, ToolExecutionStatus::Failed);
        group_ctx.message_id = Some("88001".into());
        assert!(
            registry
                .chat_tools_for_context(&group_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == REACT_TOOL_NAME)
        );

        // 非 OneBot 平台同样列出工具，执行时由工具按平台能力拒绝。
        let mut qq_ctx = group_ctx.clone();
        qq_ctx.platform = "qq_official".into();
        qq_ctx.bot_id = 0;
        assert!(
            registry
                .chat_tools_for_context(&qq_ctx, AutonomyLevel::LowRiskTools, false)
                .iter()
                .any(|tool| tool.name == REACT_TOOL_NAME)
        );
        let unsupported = registry
            .execute(
                REACT_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(qq_ctx),
                json!({"emoji": "👍"}),
            )
            .await;
        assert_eq!(unsupported.status, ToolExecutionStatus::Failed);

        // 1. 默认回应当前消息。
        let first = registry
            .execute(
                REACT_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({"emoji": "👍"}),
            )
            .await;
        assert_eq!(first.status, ToolExecutionStatus::Succeeded);
        assert_eq!(first.output["emoji_id"], "76");
        assert_eq!(first.output["message_id"], "88001");

        // 2. 相同消息+相同表情在去重窗口内直接幂等返回，不重复调用平台接口。
        let dup = registry
            .execute(
                REACT_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx.clone()),
                json!({"emoji": "赞"}),
            )
            .await;
        assert_eq!(dup.status, ToolExecutionStatus::Succeeded);
        assert_eq!(dup.output["already_reacted"], true);

        // 3. 指定近期其他消息 ID 与不同表情可正常发送。
        let second = registry
            .execute(
                REACT_TOOL_NAME,
                AutonomyLevel::LowRiskTools,
                AgentToolContext::new(group_ctx),
                json!({"emoji": "😂", "message_id": 88002}),
            )
            .await;
        assert_eq!(second.status, ToolExecutionStatus::Succeeded);

        let calls = sink.0.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                json!({"action": "set_msg_emoji_like", "params": {"message_id": 88001, "emoji_id": "76"}}),
                json!({"action": "set_msg_emoji_like", "params": {"message_id": 88002, "emoji_id": "128514"}}),
            ]
        );
    }
}
