//! 聊天平台入站事件的并发控制与分发（交互回调 ACK 确认与挂起会话等待唤醒直接放行，不占用常规业务并发槽位）。
use async_trait::async_trait;
use nuono_app::platform::UnifiedEvent;
use nuono_runtime::{
    core::{EventKernel, RuntimeActionSink, RuntimeBotRoute},
    error::{NuonoError, Result},
};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// 单个平台适配器允许同时在途执行的事件总数上限。
const MAX_IN_FLIGHT: usize = 32;
/// 专留给交互回调、私聊、@机器人或显式指令等高优事件的并发槽位，避免被群聊刷屏与普通通知饿死。
const RESERVED_INTERACTIVE_SLOTS: usize = 8;
/// 普通群聊与非交互通知等背景事件可占用的最大并发槽位。
const MAX_BACKGROUND_IN_FLIGHT: usize = MAX_IN_FLIGHT - RESERVED_INTERACTIVE_SLOTS;
const ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 入站事件并发分级：高优交互独享预留槽位，背景事件受限于较低上限，防止刷屏拖垮交互体验。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngressPriority {
    Interactive,
    Background,
}

impl IngressPriority {
    fn as_label(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Background => "background",
        }
    }
}

fn classify_priority(event: &UnifiedEvent, bot_self_id: Option<&str>) -> IngressPriority {
    match event {
        UnifiedEvent::Notice(notice) => {
            if notice.notice_type == "interaction" {
                IngressPriority::Interactive
            } else {
                IngressPriority::Background
            }
        }
        UnifiedEvent::Request(_) => IngressPriority::Interactive,
        UnifiedEvent::Meta(_) => IngressPriority::Background,
        UnifiedEvent::Message(message) => {
            if message.is_private()
                || mentions_bot(message, bot_self_id)
                || starts_with_command_prefix(&message.content)
            {
                IngressPriority::Interactive
            } else {
                IngressPriority::Background
            }
        }
    }
}

fn mentions_bot(message: &nuono_app::platform::UnifiedMessage, bot_self_id: Option<&str>) -> bool {
    use nuono_app::platform::UnifiedSegment;

    message.segments.iter().any(|segment| match segment {
        UnifiedSegment::At { user_id } => message.self_id != 0 && *user_id == message.self_id,
        UnifiedSegment::AtUser { user_id } => {
            bot_self_id.is_some_and(|self_id| !self_id.is_empty() && user_id == self_id)
                || (message.self_id != 0 && user_id == &message.self_id.to_string())
        }
        _ => false,
    })
}

fn starts_with_command_prefix(content: &str) -> bool {
    matches!(
        content.trim_start().chars().next(),
        Some('/' | '!' | '！' | '.' | '。' | '#')
    )
}

#[derive(Clone)]
pub(crate) struct RuntimeIngress {
    inner: Arc<IngressTasks>,
}

#[cfg(test)]
pub(crate) struct IngressGuard(RuntimeIngress);

#[cfg(test)]
impl Drop for IngressGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct IngressTasks {
    slots: Arc<Semaphore>,
    background_slots: Arc<Semaphore>,
    tracker: TaskTracker,
    cancelled: CancellationToken,
    registration: Mutex<()>,
}

impl Drop for IngressTasks {
    fn drop(&mut self) {
        // 入站消费者停止或销毁时立即触发取消令牌，防止后台已 spawn 的插件事件处理任务继续孤立运行。
        self.cancelled.cancel();
        self.slots.close();
        self.background_slots.close();
        self.tracker.close();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngressOutcome {
    Accepted,
    WaitingDelivered,
}

#[async_trait]
trait Dispatch: Send + Sync {
    async fn deliver_waiting(&self, event: &UnifiedEvent) -> Result<bool>;
    async fn process(&self, event: UnifiedEvent) -> Result<()>;
}

struct KernelDispatch {
    platform: String,
    kernel: Arc<EventKernel>,
    sink: Option<Arc<dyn RuntimeActionSink>>,
    route: Option<RuntimeBotRoute>,
}

#[async_trait]
impl Dispatch for KernelDispatch {
    async fn deliver_waiting(&self, event: &UnifiedEvent) -> Result<bool> {
        self.kernel
            .try_deliver_waiting_unified_event(
                &self.platform,
                event,
                self.sink.clone(),
                self.route.as_ref(),
            )
            .await
    }

    async fn process(&self, event: UnifiedEvent) -> Result<()> {
        self.kernel
            .process_unified_event_with_route(
                &self.platform,
                event,
                self.sink.clone(),
                self.route.as_ref(),
            )
            .await
            .map(|_| ())
    }
}

impl RuntimeIngress {
    /// 在监听到停止信号或取消令牌时立即中止消费者 Future，以便外层调用方等待底层平台事件生产端退出。
    #[cfg(test)]
    pub(crate) async fn run_until_stopped(
        &self,
        mut stop: tokio::sync::watch::Receiver<bool>,
        work: impl std::future::Future<Output = ()>,
    ) {
        tokio::select! {
            biased;
            _ = self.inner.cancelled.cancelled() => {},
            _ = async {
                while !*stop.borrow_and_update() {
                    if stop.changed().await.is_err() {
                        break;
                    }
                }
            } => {},
            _ = work => {},
        }
    }

    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(IngressTasks {
                slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
                background_slots: Arc::new(Semaphore::new(MAX_BACKGROUND_IN_FLIGHT)),
                tracker: TaskTracker::new(),
                cancelled: CancellationToken::new(),
                registration: Mutex::new(()),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn worker_guard(&self) -> IngressGuard {
        IngressGuard(self.clone())
    }

    pub(crate) async fn submit(
        &self,
        platform: &str,
        kernel: Arc<EventKernel>,
        event: UnifiedEvent,
        sink: Option<Arc<dyn RuntimeActionSink>>,
        route: Option<RuntimeBotRoute>,
    ) -> Result<IngressOutcome> {
        let bot_self_id = route.as_ref().map(|route| route.bot_self_id.clone());
        let dispatch = Arc::new(KernelDispatch {
            platform: platform.into(),
            kernel,
            sink: sink.clone(),
            route,
        });
        self.submit_with(platform, dispatch, event, sink, bot_self_id.as_deref())
            .await
    }

    async fn submit_with(
        &self,
        platform: &str,
        dispatch: Arc<dyn Dispatch>,
        event: UnifiedEvent,
        sink: Option<Arc<dyn RuntimeActionSink>>,
        bot_self_id: Option<&str>,
    ) -> Result<IngressOutcome> {
        if self.inner.cancelled.is_cancelled() {
            return Err(NuonoError::Conflict("平台入站处理已关闭".into()));
        }
        // `interaction_context` 来自已认证的本地平台适配器；日志中严禁打印该字段，以免泄露其中可能包含的平台回调凭据。
        if let UnifiedEvent::Notice(notice) = &event
            && notice.notice_type == "interaction"
            && let Some(sink) = sink
        {
            let acknowledgement = serde_json::json!({"action":"ack_interaction","params":{
                "interaction_id":notice.raw["interaction_id"],
                "interaction_context":notice.raw.get("interaction_context").cloned().unwrap_or_default()
            }});
            let result = tokio::select! {
                biased;
                _ = self.inner.cancelled.cancelled() => return Err(NuonoError::Conflict("平台入站处理已关闭".into())),
                result = tokio::time::timeout(ACK_TIMEOUT, sink.call_action(acknowledgement)) => result,
            };
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::warn!(platform, kind = error.kind(), "交互确认失败"),
                Err(_) => tracing::warn!(platform, "交互确认超时"),
            }
        }
        let delivered = tokio::select! {
            biased;
            _ = self.inner.cancelled.cancelled() => return Err(NuonoError::Conflict("平台入站处理已关闭".into())),
            result = dispatch.deliver_waiting(&event) => result?,
        };
        if delivered {
            return Ok(IngressOutcome::WaitingDelivered);
        }
        let priority = classify_priority(&event, bot_self_id);
        let background_permit = if priority == IngressPriority::Background {
            match self.inner.background_slots.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    metrics::counter!(
                        "nuono_ingress_shed_total",
                        "platform" => platform.to_owned(),
                        "priority" => priority.as_label(),
                    )
                    .increment(1);
                    return Err(NuonoError::Conflict(
                        "平台普通入站并发已达上限，已保留高优交互容量".into(),
                    ));
                }
            }
        } else {
            None
        };
        let total_permit = match self.inner.slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                metrics::counter!(
                    "nuono_ingress_shed_total",
                    "platform" => platform.to_owned(),
                    "priority" => priority.as_label(),
                )
                .increment(1);
                return Err(NuonoError::Conflict(
                    "平台入站并发已达上限，请稍后重试".into(),
                ));
            }
        };
        // 用同一把互斥锁串行化任务 spawn 与停机关闭，确保停机等待不会漏掉刚派发的任务。
        let _registration = self.inner.registration.lock().unwrap();
        if self.inner.cancelled.is_cancelled() {
            return Err(NuonoError::Conflict("平台入站处理已关闭".into()));
        }
        let cancelled = self.inner.cancelled.clone();
        let platform = platform.to_owned();
        self.inner.tracker.spawn(async move {
            let _permits = (background_permit, total_permit);
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => {},
                result = dispatch.process(event) => {
                    if let Err(error) = result {
                        tracing::warn!(platform, error = %error, "平台事件处理失败");
                    }
                }
            }
        });
        Ok(IngressOutcome::Accepted)
    }

    pub(crate) fn cancel(&self) {
        let _registration = self.inner.registration.lock().unwrap();
        self.inner.cancelled.cancel();
        self.inner.slots.close();
        self.inner.background_slots.close();
        self.inner.tracker.close();
    }

    pub(crate) async fn shutdown(&self) {
        self.cancel();
        self.inner.tracker.wait().await;
    }
}

#[cfg(test)]
#[path = "../tests/unit/interaction_ingress/tests.rs"]
mod tests;
