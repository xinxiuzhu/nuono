use std::collections::HashSet;
use std::sync::{
    Arc, RwLock as StdRwLock,
    atomic::{AtomicBool, Ordering},
};
use tracing::{debug, error, trace};

use crate::core::{
    CommandStatsManager, CooldownTracker, EventBus, PermissionManager,
    event_kernel::RuntimeActionSink,
    plugin_host::PluginHost,
    plugin_service::ServicePolicy,
    trigger::{MatchData, Trigger},
    trigger_registry::TriggerRegistry,
};
use crate::db::Database;
use crate::error::{NuonoError, Result};
use crate::plugin::Event;
use nuono_plugin::api::Bot;
use serde_json::Value;

/// 事件处理管线 — 对应 gsuid_core 的 handler.py
///
/// 管道顺序：
/// 1. 全局暂停/黑名单/权限/冷却
/// 2. 插件声明的业务前缀匹配
/// 3. 触发器匹配（双层过滤：Plugins + SV）
/// 4. 优先级排序 + 顺序执行
pub struct EventHandler {
    pub db: Database,
    pub trigger_registry: Arc<TriggerRegistry>,
    pub cooldown: Arc<CooldownTracker>,
    pub stats: Arc<CommandStatsManager>,
    pub permission_manager: Arc<PermissionManager>,
    pub event_bus: Arc<EventBus>,
    pub wait_manager: Arc<nuono_plugin::api::WaitManager>,
    pub api_client: Arc<crate::core::ApiClient>,
    /// 插件宿主（动态查询插件配置）
    pub plugin_host: Option<Arc<PluginHost>>,
    pub global_blacklist: StdRwLock<HashSet<String>>,
    pub is_handle: AtomicBool,
    status_command_slots: Arc<tokio::sync::Semaphore>,
    background_tasks: crate::core::RuntimeTasks,
}

/// 事件处理结果
#[derive(Debug, Clone, Copy)]
pub struct HandleResult {
    /// 是否有触发器匹配并执行
    pub matched: bool,
    /// 是否阻断后续处理（消息历史保存等）
    pub blocked: bool,
}

/// 供各事件派发器复用的触发器匹配、冷却追踪与指令统计服务集合。
pub struct CommandDispatchServices {
    pub trigger_registry: Arc<TriggerRegistry>,
    pub cooldown: Arc<CooldownTracker>,
    pub stats: Arc<CommandStatsManager>,
}

impl EventHandler {
    pub fn new(
        db: Database,
        commands: CommandDispatchServices,
        permission_manager: Arc<PermissionManager>,
        event_bus: Arc<EventBus>,
        wait_manager: Arc<nuono_plugin::api::WaitManager>,
        api_client: Arc<crate::core::ApiClient>,
    ) -> Self {
        let CommandDispatchServices {
            trigger_registry,
            cooldown,
            stats,
        } = commands;
        Self {
            db,
            trigger_registry,
            cooldown,
            stats,
            permission_manager,
            event_bus,
            wait_manager,
            api_client,
            plugin_host: None,
            global_blacklist: StdRwLock::new(HashSet::new()),
            is_handle: AtomicBool::new(true),
            status_command_slots: Arc::new(tokio::sync::Semaphore::new(64)),
            background_tasks: crate::core::RuntimeTasks::new(),
        }
    }

    /// 绑定运行时实例级后台任务跟踪器，使异步统计写入在停机前统一排空。
    pub fn with_background_tasks(mut self, tasks: crate::core::RuntimeTasks) -> Self {
        self.background_tasks = tasks;
        self
    }

    /// 设置 PluginHost 引用（用于动态查询插件配置）
    pub fn set_plugin_host(&mut self, host: Arc<PluginHost>) {
        self.plugin_host = Some(host);
    }

    /// 该插件在这个群里是否生效。
    ///
    /// 解析口在宿主上（它持有数据库和配置管理器），这里只做转发，避免本文件出现第二套
    /// 判据。没有宿主时放行：那种配置下连全局开关都读不到，此处收紧只会让触发器凭空失效，
    /// 而真正的闸门在有宿主的运行时里。
    async fn group_enablement_allows(&self, plugin_name: &str, group_id: Option<&str>) -> bool {
        match self.plugin_host.as_ref() {
            Some(host) => host.group_enablement_allows(plugin_name, group_id).await,
            None => true,
        }
    }

    /// 核心事件处理入口（直接接收已解析事件 JSON 与统一出站传输）。
    pub async fn handle_event(
        &self,
        bot_id: i64,
        event: &Value,
        action_transport: Option<Arc<dyn crate::core::transport::ActionTransport>>,
    ) -> Result<HandleResult> {
        let locales = self
            .plugin_host
            .as_ref()
            .map(|host| host.locales.clone())
            .unwrap_or_else(|| {
                nuono_app::localization::LocaleService::new(Arc::new(self.db.clone()))
            });
        let locale = crate::localization::resolve_event_or_default(&locales, event, None).await;
        self.handle_event_with_context(bot_id, event, action_transport, None, locale)
            .await
    }

    /// 运行时管线入口，语言上下文、平台原生身份与统一出站传输均已在入站入口处解析完毕。
    pub async fn handle_event_with_context(
        &self,
        bot_id: i64,
        event: &Value,
        action_transport: Option<Arc<dyn crate::core::transport::ActionTransport>>,
        domain: Option<&crate::domain::DomainEvent>,
        locale: nuono_app::localization::LocaleContext,
    ) -> Result<HandleResult> {
        self.handle_event_with_context_and_permission(
            bot_id,
            event,
            action_transport,
            domain,
            locale,
            None,
        )
        .await
    }

    /// 供运行时阶段复用已评估发言者权限的内部入口，避免单条消息重复评估权限。
    pub(crate) async fn handle_event_with_context_and_permission(
        &self,
        bot_id: i64,
        event: &Value,
        action_transport: Option<Arc<dyn crate::core::transport::ActionTransport>>,
        domain: Option<&crate::domain::DomainEvent>,
        locale: nuono_app::localization::LocaleContext,
        cached_permission: Option<crate::core::permission::ActorPermission>,
    ) -> Result<HandleResult> {
        crate::core::plugin_host::trigger_control::with_message_admission(
            self.handle_event_admitted(
                bot_id,
                event,
                action_transport,
                domain,
                locale,
                cached_permission,
            ),
        )
        .await
    }

    async fn handle_event_admitted(
        &self,
        bot_id: i64,
        event_value: &Value,
        action_transport: Option<Arc<dyn crate::core::transport::ActionTransport>>,
        domain: Option<&crate::domain::DomainEvent>,
        locale: nuono_app::localization::LocaleContext,
        cached_permission: Option<crate::core::permission::ActorPermission>,
    ) -> Result<HandleResult> {
        if !self.is_handle.load(Ordering::Acquire) {
            return Ok(HandleResult {
                matched: false,
                blocked: false,
            });
        }

        if !event_value.is_object() {
            return Ok(HandleResult {
                matched: false,
                blocked: false,
            });
        }

        let user_id = get_identity(event_value, "user_id")?;
        let group_id = get_identity_opt(event_value, "group_id")?;
        let self_id = get_identity(event_value, "self_id")?;
        let raw_text = get_text(event_value, "raw_message");

        self.stats.record_receive(&bot_id.to_string(), &self_id);

        // 2. 全局黑名单 + Banned 用户检查（同步哈希集合 O(1) 查找，零异步锁等待）
        {
            let bl = self
                .global_blacklist
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            if !bl.is_empty() {
                if bl.contains(&user_id) {
                    return Ok(HandleResult {
                        matched: false,
                        blocked: true,
                    });
                }
                if let Some(ref gid) = group_id
                    && bl.contains(gid)
                {
                    return Ok(HandleResult {
                        matched: false,
                        blocked: true,
                    });
                }
            }
        }

        // 3. 权限 —— 统一 5 档正序权限体系（优先复用同条消息前序阶段已评估结果）
        let actor_permission = match cached_permission {
            Some(permission) => permission,
            None => self.permission_manager.evaluate(event_value).await,
        };

        if actor_permission.is_banned() {
            debug!(user = %user_id, "用户已被封禁，跳过处理");
            return Ok(HandleResult {
                matched: false,
                blocked: true,
            });
        }

        let runtime_event = Event::with_domain(event_value, domain);
        let route_text = runtime_event.text_without_leading_bot_mention();
        // 插件 prefix 直接从剥离前导 @机器人 后的消息匹配；框架不再定义全局命令起始符。
        let processed_text = route_text.trim();
        let message_route = match &self.plugin_host {
            Some(host) => Some(host.message_route(route_text).await),
            None => None,
        };

        debug!("🔍 处理消息: raw_text='{}'", raw_text);

        // 6. 触发器匹配 + 双层过滤（直接遍历预解析只读快照，零 Vec 克隆与零 DashMap 查找）
        let all_triggers = self.trigger_registry.dispatch_snapshot();
        trace!("📋 触发器数量: {}", all_triggers.len());
        let mut matches: Vec<TriggerResult> = Vec::new();
        let plugin_configs = self
            .plugin_host
            .as_ref()
            .map(|host| host.plugin_configs_snapshot());
        let is_private = runtime_event.is_private();

        // 群级开关与插件有效策略按插件名记一次，避免同一插件的多个触发器重复解析配置。
        let mut group_enablement: std::collections::HashMap<&str, bool> =
            std::collections::HashMap::new();
        let mut resolved_plugin_cfgs: std::collections::HashMap<&str, Option<Arc<ServicePolicy>>> =
            std::collections::HashMap::new();

        for entry in all_triggers.iter() {
            let trigger = &entry.trigger;
            let plugin_name = trigger.plugin_name.as_deref();
            if !super::interaction::allows_plugin(plugin_name) {
                continue;
            }
            // 显式插件入口只归属对应插件；空前缀规则或无归属规则不能抢走消息。
            if let Some(route) = &message_route
                && route.is_explicit()
                && !plugin_name.is_some_and(|name| route.allows_plugin(name))
            {
                continue;
            }
            let command_state = entry.command.as_deref();
            if let Some(cmd) = command_state {
                if !cmd.enabled {
                    debug!(trigger = %trigger.pattern, "命令已禁用，跳过触发器");
                    continue;
                }
                if !cmd.chat_scope.allows_event(is_private) {
                    debug!(
                        trigger = %trigger.pattern,
                        scope = cmd.chat_scope.as_str(),
                        is_private,
                        "当前聊天场景不在指令允许范围内，跳过触发器"
                    );
                    continue;
                }
            }

            let mut plugin_cfg = None;

            if let Some(plugin_name) = plugin_name {
                let resolved = resolved_plugin_cfgs
                    .entry(plugin_name)
                    .or_insert_with(|| {
                        plugin_configs.as_deref().and_then(|configs| {
                            PluginHost::resolve_plugin_config_from_snapshot(configs, plugin_name)
                        })
                    })
                    .clone();
                if let Some(plugin) = resolved {
                    if !plugin.enabled {
                        debug!(plugin = %plugin_name, "插件已禁用，跳过触发器");
                        continue;
                    }
                    // 优先用前缀裁剪：若该消息根本不匹配该插件的前缀，连群级开关和权限检查都无需做。
                    if plugin.message_text(route_text).is_none() {
                        continue;
                    }
                    // 站点准入范围与群/个人自助开关统一在运行时配置快照里判定。
                    let group_allows = match group_enablement.get(plugin_name) {
                        Some(cached) => *cached,
                        None => {
                            let allowed = self
                                .group_enablement_allows(plugin_name, group_id.as_deref())
                                .await;
                            group_enablement.insert(plugin_name, allowed);
                            allowed
                        }
                    };
                    if !group_allows {
                        debug!(plugin = %plugin_name, "插件未对当前会话开放或已停用，跳过触发器");
                        continue;
                    }
                    if !plugin.check_permission(actor_permission) {
                        debug!(
                            plugin = %plugin_name,
                            actor = ?actor_permission,
                            required = ?plugin.min_permission,
                            "权限不足，跳过触发器"
                        );
                        continue;
                    }

                    plugin_cfg = Some(plugin);
                } else if self.plugin_host.is_some() {
                    debug!(plugin = %plugin_name, "插件运行时配置不存在，拒绝分发触发器");
                    continue;
                }
            }

            let effective_required = command_state
                .map(|cmd| cmd.permission)
                .or(trigger.required_permission);
            if let Some(required) = effective_required
                && !actor_permission.has_permission(required)
            {
                debug!(
                    trigger = %trigger.pattern,
                    actor = ?actor_permission,
                    required = ?required,
                    "命令权限不足，跳过触发器"
                );
                continue;
            }
            let candidate_text = match plugin_cfg.as_deref() {
                Some(plugin) => plugin.message_text(route_text),
                None => Some(processed_text),
            };
            if let Some(candidate_text) = candidate_text
                && let Some(md) = trigger.matches_event(&runtime_event, candidate_text)
            {
                matches.push(TriggerResult {
                    trigger: trigger.clone(),
                    match_data: md,
                    command_text: candidate_text.to_string(),
                });
            }
        }

        if matches.is_empty() {
            debug!(
                "没有触发器匹配: raw_text='{}', processed_text='{}', triggers_count={}",
                raw_text,
                processed_text,
                all_triggers.len()
            );
            return Ok(HandleResult {
                matched: false,
                blocked: false,
            });
        }

        // 7. 前缀规则 → 规则优先级；相同排序值保持本轮匹配顺序。
        matches.sort_by_key(TriggerResult::priority_key);

        // 8. 顺序执行
        let mut blocked = false;
        for result in matches {
            // 已认领的指令按钮点击不得执行插件重载或停用前旧生命周期快照中的触发规则。
            let _interaction_lifecycle = if super::interaction::is_command() {
                let Some(host) = self.plugin_host.as_ref() else {
                    continue;
                };
                let Some(plugin) = result.trigger.plugin_name.as_deref() else {
                    continue;
                };
                let Some(guard) = host.lock_interaction_command(plugin).await else {
                    blocked = true;
                    break;
                };
                Some(guard)
            } else {
                None
            };
            let effective_sink: Option<Arc<dyn RuntimeActionSink>> =
                action_transport.as_ref().and_then(|transport| {
                    let bot = crate::core::runtime_outbound::fallback_bot_identity(
                        domain,
                        event_value,
                        bot_id,
                    )?;
                    Some(Arc::new(
                        crate::core::runtime_outbound::TransportRuntimeActionSink::new(
                            transport.clone(),
                            bot,
                            domain.cloned(),
                            result.trigger.plugin_name.as_deref(),
                        ),
                    ) as Arc<dyn RuntimeActionSink>)
                });
            let mut bot = Bot::new(
                bot_id,
                self.event_bus.clone(),
                self.wait_manager.clone(),
                self.api_client.clone(),
                None,
                effective_sink,
            );
            if let Some(plugin_host) = &self.plugin_host {
                bot = bot.with_action_router(plugin_host.action_router());
            }
            if let Some(plugin) = result.trigger.plugin_name.as_deref() {
                bot = bot.with_wait_owner(plugin, result.trigger.required_permission);
            }
            // current message 从原始 runtime JSON 提取，仅用于被动回复定位，不影响原生事件字段读取。
            if let Some(ctx) = nuono_plugin::api::MessageContext::from_onebot_json(event_value) {
                bot.set_current_message(ctx);
            }

            // 同一插件在同一条消息下命中的多条规则共享同一个触发准入租约；
            // 若被限流拒绝，仍按该规则自身的 block 属性决定是否阻断后续规则，但不计为一次已执行的调用。
            let lease = match (
                self.plugin_host.as_ref(),
                result.trigger.plugin_name.as_deref(),
            ) {
                (Some(host), Some(plugin)) => {
                    use crate::core::plugin_host::trigger_control::Admission;
                    match host
                        .admit_plugin_message(plugin, &Event::with_domain(event_value, domain))
                    {
                        Admission::Granted(lease) => Some((plugin, lease)),
                        Admission::Denied { reason, notice } => {
                            if notice.claim() {
                                let _ = bot.send(reason.message()).await;
                            }
                            if result.trigger.block {
                                blocked = true;
                                break;
                            }
                            continue;
                        }
                    }
                }
                _ => None,
            };
            self.stats.record_command(
                &bot_id.to_string(),
                &self_id,
                &result.trigger.pattern,
                &user_id,
                group_id.as_deref(),
            );

            // 统一跨平台事件派发：处理器直接接收借自原始 runtime `Value` 的 `Event`，
            // 保留平台原生字符串 ID、`route()`、`raw()` 与消息段。
            let handle = async {
                // 仅统计通过参数解析与准入检查、真正进入执行的回调；
                // 统计仅记录声明的触发模式元数据，不包含运行期消息正文、正则捕获、参数或执行结果。
                if let (Some(event), Some(plugin)) = (domain, result.trigger.plugin_name.as_deref())
                {
                    let kind = if result.trigger.origin_command.is_some()
                        || matches!(
                            result.trigger.trigger_type,
                            nuono_plugin::core::TriggerType::Command
                                | nuono_plugin::core::TriggerType::EventCommand
                        ) {
                        nuono_storage::activity::ActivityKind::Command
                    } else {
                        nuono_storage::activity::ActivityKind::Rule
                    };
                    self.db.record_activity(event, plugin, kind);
                }
                record_status_command_entry(
                    &self.db,
                    &self.status_command_slots,
                    &self.background_tasks,
                    domain,
                    bot_id,
                    &user_id,
                    &result.trigger,
                );
                result
                    .trigger
                    .handler
                    .handle(
                        &bot,
                        &Event::with_domain(event_value, domain)
                            .with_locale_context(locale)
                            .with_command_context(
                                message_route
                                    .as_ref()
                                    .map(|route| route.prefix())
                                    .unwrap_or(""),
                                &result.command_text,
                            ),
                        result.match_data,
                    )
                    .await
            };
            let handle_outcome = match lease {
                Some((plugin, guard)) => {
                    nuono_plugin::plugin::with_invocation_guard(plugin, guard, handle).await
                }
                None => handle.await,
            };

            match handle_outcome {
                Ok(()) => {
                    let propagation = if result.trigger.block {
                        "停止后续处理"
                    } else {
                        "继续后续处理"
                    };
                    debug!(
                        target: "message_flow",
                        bot_id = %bot_id,
                        plugin = result.trigger.plugin_name.as_deref().unwrap_or(""),
                        trigger_type = ?result.trigger.trigger_type,
                        trigger = %result.trigger.pattern,
                        propagation_stopped = result.trigger.block,
                        "触发器处理完成：{:?} {}，{}",
                        result.trigger.trigger_type,
                        result.trigger.pattern,
                        propagation
                    );
                }
                Err(e) => {
                    let message_preview =
                        super::message_log::diagnostic_event_preview(event_value, 200);
                    error!(
                        bot_id = %bot_id,
                        plugin = result.trigger.plugin_name.as_deref().unwrap_or(""),
                        trigger_type = ?result.trigger.trigger_type,
                        trigger = %result.trigger.pattern,
                        propagation_stopped = result.trigger.block,
                        message_preview = message_preview.as_deref(),
                        error = %e,
                        "触发器处理失败；仍按 block 配置决定后续传播"
                    );
                }
            }

            if result.trigger.block {
                blocked = true;
                break;
            }
        }

        Ok(HandleResult {
            matched: true,
            blocked,
        })
    }
}

fn record_status_command_entry(
    db: &Database,
    pending: &Arc<tokio::sync::Semaphore>,
    background_tasks: &crate::core::RuntimeTasks,
    domain: Option<&crate::domain::DomainEvent>,
    bot_id: i64,
    user_id: &str,
    trigger: &Trigger,
) {
    // 并发队列满时直接放弃本次可选的统计写入，绝不阻塞或影响业务回调，同时避免后台任务无限制堆积。
    let Ok(permit) = pending.clone().try_acquire_owned() else {
        tracing::warn!("指令统计队列已满，跳过本次元数据写入");
        return;
    };
    let db = db.clone();
    let bot_id = domain
        .map(|domain| domain.bot.account_id.value().as_str().to_owned())
        .unwrap_or_else(|| bot_id.to_string());
    let user_id = user_id.to_owned();
    let command: String = trigger
        .plugin_name
        .as_deref()
        .unwrap_or("framework")
        .chars()
        .chain(std::iter::once(':'))
        .chain(trigger.pattern.chars())
        .take(nuono_storage::status_commands::MAX_STATUS_COMMAND_CHARS)
        .collect();
    background_tasks.spawn("trigger-status-record", async move {
        let _permit = permit;
        if let Err(error) =
            nuono_storage::status_commands::record_status_command(&db, &bot_id, &user_id, &command)
                .await
        {
            tracing::warn!(error = %error, "指令统计元数据写入失败");
        }
    });
}

struct TriggerResult {
    trigger: Arc<Trigger>,
    match_data: MatchData,
    command_text: String,
}

impl TriggerResult {
    fn priority_key(&self) -> (bool, i32) {
        (self.trigger.prefix.is_empty(), self.trigger.priority)
    }
}

fn get_text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn get_identity(v: &Value, key: &str) -> Result<String> {
    get_identity_opt(v, key)?
        .ok_or_else(|| NuonoError::EventProcessing(format!("OneBot 事件缺少必需身份字段 {key}")))
}

fn get_identity_opt(v: &Value, key: &str) -> Result<Option<String>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.clone())),
        Some(Value::Number(value)) => Ok(Some(value.to_string())),
        Some(Value::String(_)) => Err(NuonoError::EventProcessing(format!(
            "OneBot 身份字段 {key} 不能为空"
        ))),
        Some(_) => Err(NuonoError::EventProcessing(format!(
            "OneBot 身份字段 {key} 必须是 number 或 string"
        ))),
    }
}

#[cfg(test)]
mod tests;
