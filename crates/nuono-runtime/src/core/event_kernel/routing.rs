//! 入站事件分类、群聊/私聊交互判定、元数据记录与发起人身份解析。

use super::{EventKernel, RuntimeEventContext};
use crate::core::plugin_host::PluginMessageRoute;
use crate::domain::DomainEvent;
use tracing::warn;

impl EventKernel {
    /// 获取当前事件在作用域配置下的插件前缀路由，同一事件内多次阶段检查复用缓存。
    pub(super) async fn scoped_message_route(
        &self,
        ctx: &mut RuntimeEventContext,
    ) -> PluginMessageRoute {
        if let Some(cached) = ctx.cached_message_route.as_ref() {
            return cached.clone();
        }
        let route = self
            .plugin_host
            .message_route(Self::command_route_text(ctx))
            .await;
        ctx.cached_message_route = Some(route.clone());
        route
    }

    pub(super) async fn record_received_metadata(
        &self,
        legacy_bot_id: i64,
        event: &serde_json::Value,
        domain: Option<&DomainEvent>,
    ) {
        let bot_id = domain
            .map(|event| event.bot.account_id.value().as_str().to_owned())
            .unwrap_or_else(|| legacy_bot_id.to_string());
        let mut metadata = serde_json::json!({"message":"", "raw_message":""});
        if let Some(domain_event) = domain {
            metadata["platform"] = serde_json::json!(domain_event.bot.platform().as_str());
            let instance_id = domain_event.bot.instance_id.as_str();
            if !instance_id.is_empty() {
                metadata["bot_instance_id"] = serde_json::json!(instance_id);
            }
        }
        for key in [
            "platform",
            "message_type",
            "message_id",
            "user_id",
            "group_id",
        ] {
            if metadata.get(key).is_none()
                && let Some(value) = event.get(key)
            {
                metadata[key] = value.clone();
            }
        }
        // 在共享的尽力而为（best-effort）统计写入队列中，按具体丢弃原因记一次入站丢弃计数。
        let _ = self
            .db
            .save_message_history(&bot_id, &metadata, "inbound")
            .await;
    }

    /// 判断消息是否显式命中某个服务型插件（`PluginRole::Service`）的专属前缀，
    /// 以便未激活服务的群或私聊用户仍可使用自助申请与状态查询指令。
    pub(super) async fn targets_service_plugin(&self, ctx: &RuntimeEventContext) -> bool {
        if !ctx.is_message {
            return false;
        }
        match self
            .plugin_host
            .message_route(Self::command_route_text(ctx))
            .await
        {
            PluginMessageRoute::Plugin { name, .. } => {
                self.plugin_host.plugin_role(&name).await.is_service()
            }
            _ => false,
        }
    }

    /// 判断群内消息是否属于显式交互（`@机器人`、核心/通用指令前缀或插件显式前缀）；
    /// 普通闲聊返回 `false`，避免在未授权群里被策略提示语刷屏打扰。
    pub(super) async fn is_explicit_group_interaction(&self, ctx: &RuntimeEventContext) -> bool {
        if !ctx.is_message {
            return false;
        }
        let event = nuono_plugin::Event::with_domain(&ctx.event, ctx.domain_event.as_ref());
        if event.is_at_me() {
            return true;
        }
        let route_text = event.text_without_leading_bot_mention();
        if Self::looks_like_core_or_explicit_command(route_text) {
            return true;
        }
        self.plugin_host
            .message_route(route_text)
            .await
            .is_explicit()
    }

    pub(super) fn is_private_message(event: &serde_json::Value) -> bool {
        event
            .get("message_type")
            .and_then(serde_json::Value::as_str)
            == Some("private")
    }

    /// 提取剥离句首 `@机器人` 标记后的指令路由文本，供核心指令、插件前缀与命令识别统一复用。
    pub(super) fn command_route_text(ctx: &RuntimeEventContext) -> &str {
        nuono_plugin::Event::with_domain(&ctx.event, ctx.domain_event.as_ref())
            .text_without_leading_bot_mention()
    }

    /// 群聊场景仅在显式 `@机器人` 或 `/ai` 前缀触发 AI 交互时才进行占位用户懒创建，避免被动闲聊刷爆用户表。
    pub(super) fn is_group_ai_trigger(ctx: &RuntimeEventContext) -> bool {
        let event = nuono_plugin::Event::with_domain(&ctx.event, ctx.domain_event.as_ref());
        if event.is_at_me() {
            return true;
        }
        let lower = event.text().trim().to_ascii_lowercase();
        lower == "/ai" || lower.starts_with("/ai ")
    }

    pub(super) fn looks_like_core_or_explicit_command(raw_message: &str) -> bool {
        let trimmed = raw_message.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        lower.starts_with("nuono")
            || trimmed.starts_with('/')
            || trimmed.starts_with('!')
            || trimmed.starts_with('！')
            || trimmed.starts_with('#')
            || trimmed.starts_with('.')
            || trimmed.starts_with('。')
    }

    /// 过滤机器人自身回环、匿名发言、系统广播等非真人事件，防止污染占位用户表。
    pub(super) fn is_non_human_event(ctx: &RuntimeEventContext) -> bool {
        let post_type = ctx
            .event
            .get("post_type")
            .and_then(serde_json::Value::as_str);
        if !matches!(post_type, Some("message" | "interaction")) {
            return true;
        }
        if ctx
            .event
            .get("anonymous")
            .is_some_and(|value| !value.is_null())
        {
            return true;
        }
        if let Some(domain_event) = ctx.domain_event.as_ref() {
            let sender = domain_event
                .actor
                .as_ref()
                .or_else(|| domain_event.message().map(|m| &m.sender));
            let Some(sender) = sender else {
                return true;
            };
            if sender.value() == domain_event.bot.account_id.value()
                && sender.platform() == domain_event.bot.account_id.platform()
            {
                return true;
            }
            return nuono_storage::identity_resolver::is_non_human_identity(sender);
        }
        let sender_id = ctx.event.get("user_id").and_then(|value| {
            value
                .as_i64()
                .map(|id| id.to_string())
                .or_else(|| value.as_str().map(str::trim).map(ToOwned::to_owned))
        });
        let Some(sender_id) = sender_id.filter(|id| !id.is_empty() && id != "0") else {
            return true;
        };
        let self_id = ctx
            .event
            .get("self_id")
            .and_then(|value| {
                value
                    .as_i64()
                    .map(|id| id.to_string())
                    .or_else(|| value.as_str().map(str::trim).map(ToOwned::to_owned))
            })
            .unwrap_or_else(|| ctx.bot_id.to_string());
        sender_id == self_id
    }

    pub(super) fn extract_event_sender(
        ctx: &RuntimeEventContext,
    ) -> Option<(nuono_domain::IdentityRef, Option<String>)> {
        let nickname = ctx
            .event
            .get("sender")
            .and_then(|sender| sender.get("nickname"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned);
        if let Some(domain_event) = ctx.domain_event.as_ref() {
            let sender = domain_event
                .actor
                .clone()
                .or_else(|| domain_event.message().map(|m| m.sender.clone()))?;
            return Some((sender, nickname));
        }
        let user_id = ctx.event.get("user_id").and_then(|value| {
            value
                .as_i64()
                .filter(|id| *id > 0)
                .map(|id| id.to_string())
                .or_else(|| {
                    value
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "0")
                        .map(ToOwned::to_owned)
                })
        })?;
        let platform = match ctx
            .event
            .get("platform")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(raw) => nuono_domain::Platform::parse(raw),
            None => nuono_domain::Platform::OneBot,
        };
        let identity = nuono_domain::IdentityRef::new(
            platform,
            nuono_domain::IdentityKind::User,
            nuono_domain::IdentityScheme::Native,
            user_id,
            None::<String>,
        )
        .ok()?;
        Some((identity, nickname))
    }

    /// 交互懒创建中间件：仅在确认触发交互（指令、私聊、按钮或 AI）时解析或创建占位用户，
    /// 并向 `ctx` 注入统一的 `resolved_user_id`；若该占位或正式账号已被封禁则返回 `false` 阻断后续分发。
    pub(super) async fn ensure_interactive_user_resolved(
        &self,
        ctx: &mut RuntimeEventContext,
    ) -> bool {
        if ctx.resolved_user_id.is_some() {
            return true;
        }
        if Self::is_non_human_event(ctx) {
            return true;
        }
        let Some((sender, nickname)) = Self::extract_event_sender(ctx) else {
            return true;
        };
        match self
            .db
            .resolve_or_provision_identity(&sender, nickname.as_deref())
            .await
        {
            Ok(resolved) => {
                ctx.resolved_user_id = Some(resolved.user_id);
                ctx.resolved_identity_id = Some(resolved.identity_id);
                if !resolved.is_active {
                    ctx.blocked = true;
                    return false;
                }
                true
            }
            Err(error) => {
                warn!(bot_id = %ctx.bot_id, error = %error, "交互身份懒创建失败");
                true
            }
        }
    }
}

/// 判断入站事件是否为「机器人自身退群或被移出群」（同时兼容统一 `BotLeft` 通知与 OneBot `group_decrease`）。
pub(super) fn is_bot_left_group_event(
    event: &serde_json::Value,
    domain_event: &nuono_domain::DomainEvent,
) -> bool {
    if matches!(
        domain_event.kind,
        nuono_domain::DomainEventKind::Notice(nuono_domain::NoticeKind::BotLeft)
    ) {
        return true;
    }
    if event.get("post_type").and_then(serde_json::Value::as_str) != Some("notice") {
        return false;
    }
    let notice_type = event
        .get("notice_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if notice_type == "group_del_robot" {
        return true;
    }
    if notice_type != "group_decrease" {
        return false;
    }
    let sub_type = event
        .get("sub_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if sub_type == "kick_me" {
        return true;
    }
    let bot_id = domain_event.bot.account_id.value().as_str();
    event.get("user_id").is_some_and(|value| {
        value.as_str().is_some_and(|text| text == bot_id)
            || value.as_i64().is_some_and(|num| num.to_string() == bot_id)
    })
}
