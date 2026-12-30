//! 已挂载插件的端到端路由分发与错误隔离测试工具。
use std::sync::Arc;

use nuono_plugin::api::bot::MessageContext;
use nuono_plugin::core::trigger::{MatchData, Trigger};
use nuono_plugin::{
    ActorPermission, Event, MountedPlugin, NuonoResult, PluginContext, PluginDescriptor,
    PluginDiagnostic, ServicePolicy, TriggerRegistry,
};
use serde_json::Value;

use crate::{TestBot, TestEvent, group_event, private_event};

/// 单次消息路由分发的结果快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    /// 是否有至少一个指令或触发器命中并执行。
    pub matched: bool,
    /// 是否有命中规则设置了 `block = true` 并终止后续传播（或发言者处于封禁状态）。
    pub blocked: bool,
    /// 处理器走内部错误通道返回的错误消息列表（绝不会原样发送到聊天群）。
    pub errors: Vec<String>,
}

impl DispatchOutcome {
    fn unmatched() -> Self {
        Self {
            matched: false,
            blocked: false,
            errors: Vec::new(),
        }
    }

    /// 是否未产生任何内部错误。
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// 由 [`crate::TestHost::mount`] 产出的已挂载测试插件句柄。
///
/// 持有静态描述符、运行期 [`MountedPlugin`]、[`PluginContext`]、服务路由策略 [`ServicePolicy`]
/// 以及构建好的 [`TriggerRegistry`]，可通过 [`Self::dispatch`] 完整走通真实宿主的前缀剥离、
/// 区域/黑白名单/权限拦截、指令与正则匹配、分组守卫和错误隔离路径。
#[derive(Debug)]
pub struct MountedTestPlugin {
    descriptor: PluginDescriptor,
    mounted: MountedPlugin,
    context: PluginContext,
    policy: ServicePolicy,
    registry: TriggerRegistry,
    diagnostics: Vec<PluginDiagnostic>,
}

impl MountedTestPlugin {
    pub(crate) fn new(
        descriptor: PluginDescriptor,
        mounted: MountedPlugin,
        context: PluginContext,
        policy: ServicePolicy,
        registry: TriggerRegistry,
        diagnostics: Vec<PluginDiagnostic>,
    ) -> Self {
        Self {
            descriptor,
            mounted,
            context,
            policy,
            registry,
            diagnostics,
        }
    }

    /// 返回挂载期收集到的全部静态诊断（含告警）；硬错误在 `TestHost::mount` 阶段已直接拦截。
    #[must_use]
    pub fn diagnostics(&self) -> &[PluginDiagnostic] {
        &self.diagnostics
    }

    /// 断言当前插件挂载契约 0 错误、0 告警（推荐加入每个插件的契约测试中）。
    ///
    /// # Panics
    /// 若存在任何诊断告警或错误，会逐条输出诊断详情与修复建议并 panic。
    pub fn assert_healthy(&self) {
        if !self.diagnostics.is_empty() {
            let details = self
                .diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            panic!(
                "插件「{}」存在 {} 条契约诊断：\n{details}",
                self.descriptor.id,
                self.diagnostics.len()
            );
        }
    }

    /// 返回插件的静态描述符。
    #[must_use]
    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    /// 返回底层的运行期挂载对象（可检查注册的指令、触发器、工具、Web 路由等）。
    #[must_use]
    pub fn mounted(&self) -> &MountedPlugin {
        &self.mounted
    }

    /// 返回挂载时注入的 [`PluginContext`]。
    #[must_use]
    pub fn context(&self) -> &PluginContext {
        &self.context
    }

    /// 返回当前生效的服务路由策略。
    #[must_use]
    pub fn policy(&self) -> &ServicePolicy {
        &self.policy
    }

    /// 替换当前测试插件的服务路由策略（如调整前缀、作用区域、最低权限或黑白名单）。
    pub fn set_policy(&mut self, policy: ServicePolicy) {
        self.policy = policy;
    }

    /// 禁用指定名称的指令（支持裸名称或 `分组名::指令名`），用于验证禁用开关行为。
    pub fn disable_command(&self, name: &str) {
        self.registry
            .apply_disabled_commands(&self.descriptor.id, &[name.to_owned()]);
    }

    /// 按真实宿主路由管线分发一条事件 JSON。
    ///
    /// 依次检查插件总开关、封禁状态、会话区域、最低权限、黑白名单、插件前缀剥离、
    /// 指令禁用状态、单条规则权限、`to_me` 条件与优先级排序；命中后依次执行处理器与分组守卫。
    ///
    /// 错误隔离契约：
    /// - 处理器返回的 `CommandRejection::reply(...)` 会作为正常回复发送到 `bot`，且不计入 `outcome.errors`；
    /// - 处理器通过 `?` 传播的内部错误（如 `NuonoError` / `anyhow::Error`）仅记入日志与 `outcome.errors`，
    ///   绝不会将底层错误细节发送到 `bot`。
    ///
    /// # Errors
    /// 保留 `NuonoResult` 返回类型以便在测试中统一使用 `?`；触发器内部执行失败记录在 [`DispatchOutcome::errors`] 中。
    pub async fn dispatch(
        &self,
        bot: &TestBot,
        event: &Value,
        actor_perm: impl Into<ActorPermission>,
    ) -> NuonoResult<DispatchOutcome> {
        let runtime_event = Event::new(event);
        self.dispatch_event(bot, &runtime_event, actor_perm).await
    }

    /// 分发由 [`crate::TestEventBuilder`] 构建的富测试事件（保留 `DomainEvent` 与语言快照）。
    pub async fn dispatch_test_event(
        &self,
        bot: &TestBot,
        event: &TestEvent,
        actor_perm: impl Into<ActorPermission>,
    ) -> NuonoResult<DispatchOutcome> {
        self.dispatch_event(bot, &event.as_event(), actor_perm)
            .await
    }

    /// 快捷分发一条群消息事件。
    pub async fn dispatch_group(
        &self,
        bot: &TestBot,
        group_id: i64,
        user_id: i64,
        text: &str,
        actor_perm: impl Into<ActorPermission>,
    ) -> NuonoResult<DispatchOutcome> {
        self.dispatch(bot, &group_event(group_id, user_id, text), actor_perm)
            .await
    }

    /// 快捷分发一条私聊消息事件。
    pub async fn dispatch_private(
        &self,
        bot: &TestBot,
        user_id: i64,
        text: &str,
        actor_perm: impl Into<ActorPermission>,
    ) -> NuonoResult<DispatchOutcome> {
        self.dispatch(bot, &private_event(user_id, text), actor_perm)
            .await
    }

    /// 按真实宿主路由管线分发已包装的 [`Event`]（支持携带 `DomainEvent` 与语言上下文）。
    ///
    /// 路由语义与错误隔离规则同 [`Self::dispatch`]。
    ///
    /// # Errors
    /// 保留 `NuonoResult` 返回类型以便在测试中统一使用 `?`；触发器内部执行失败记录在 [`DispatchOutcome::errors`] 中。
    pub async fn dispatch_event(
        &self,
        bot: &TestBot,
        event: &Event<'_>,
        actor_perm: impl Into<ActorPermission>,
    ) -> NuonoResult<DispatchOutcome> {
        let actor_perm = actor_perm.into();
        if !self.policy.enabled {
            return Ok(DispatchOutcome::unmatched());
        }
        if actor_perm.is_banned() {
            return Ok(DispatchOutcome {
                matched: false,
                blocked: true,
                errors: Vec::new(),
            });
        }
        if event.post_type() != "message" {
            return Ok(DispatchOutcome::unmatched());
        }

        let msg_type = event.message_type();
        let scope_allowed = match self.policy.area {
            nuono_plugin::PluginArea::Group => msg_type == "group",
            nuono_plugin::PluginArea::Direct => msg_type == "private",
            _ => true,
        };

        if !scope_allowed || !self.policy.check_permission(actor_perm) {
            return Ok(DispatchOutcome::unmatched());
        }

        let route_text = event.text_without_leading_bot_mention();
        let Some(candidate_text) = self.policy.message_text(route_text) else {
            return Ok(DispatchOutcome::unmatched());
        };
        let matched_prefix = longest_matched_prefix(&self.policy, route_text);

        let is_private = event.is_private();
        let all_triggers = self.registry.dispatch_snapshot();
        let mut matches = Vec::new();
        for entry in all_triggers.iter() {
            if let Some(cmd) = entry.command.as_deref()
                && (!cmd.enabled || !cmd.chat_scope.allows_event(is_private))
            {
                continue;
            }
            let trigger = &entry.trigger;
            if let Some(required) = trigger.required_permission
                && !actor_perm.has_permission(required)
            {
                continue;
            }
            if let Some(match_data) = trigger.matches_event(event, candidate_text) {
                matches.push(MatchedTrigger {
                    trigger: trigger.clone(),
                    match_data,
                });
            }
        }

        if matches.is_empty() {
            return Ok(DispatchOutcome::unmatched());
        }

        // 与真实宿主保持一致：带自身前缀的规则优先，其次按 priority 升序执行。
        matches.sort_by_key(MatchedTrigger::priority_key);

        let mut dispatch_bot = bot.bot().clone();
        if dispatch_bot.current_message.is_none()
            && let Some(msg_ctx) = MessageContext::from_onebot_json(event.raw())
        {
            dispatch_bot.set_current_message(msg_ctx);
        }

        let routed_event = Event::with_domain(event.raw(), event.domain_event())
            .with_locale_context(event.locale_context())
            .with_command_context(&matched_prefix, candidate_text);

        let mut outcome = DispatchOutcome {
            matched: true,
            blocked: false,
            errors: Vec::new(),
        };

        for matched in matches {
            if let Err(err) = matched
                .trigger
                .handler
                .handle(&dispatch_bot, &routed_event, matched.match_data)
                .await
            {
                // 内部错误只写入日志与测试观测通道，绝不向聊天群发送底层异常详情。
                tracing::error!(
                    plugin = %self.descriptor.id,
                    trigger_type = ?matched.trigger.trigger_type,
                    trigger = %matched.trigger.pattern,
                    error = %err,
                    "测试分发触发器执行失败"
                );
                outcome.errors.push(err.to_string());
            }
            if matched.trigger.block {
                outcome.blocked = true;
                break;
            }
        }

        Ok(outcome)
    }

    /// 停用并卸载插件：先关闭全部受管后台任务，再依次调用 `on_disable` 与 `on_unload`。
    ///
    /// # Errors
    /// 生命周期停用或卸载回调返回错误时失败。
    pub async fn shutdown(mut self) -> NuonoResult<()> {
        self.context.tasks().shutdown().await;
        if let Some(lifecycle) = self.mounted.lifecycle.as_mut() {
            lifecycle.on_disable().await?;
            lifecycle.on_unload().await?;
        }
        Ok(())
    }
}

struct MatchedTrigger {
    trigger: Arc<Trigger>,
    match_data: MatchData,
}

impl MatchedTrigger {
    fn priority_key(&self) -> (bool, i32) {
        (self.trigger.prefix.is_empty(), self.trigger.priority)
    }
}

fn longest_matched_prefix(policy: &ServicePolicy, raw_text: &str) -> String {
    let trimmed = raw_text.trim();
    policy
        .effective_prefixes()
        .into_iter()
        .filter(|prefix| {
            !prefix.is_empty()
                && trimmed
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
        .max_by_key(String::len)
        .unwrap_or_default()
}
