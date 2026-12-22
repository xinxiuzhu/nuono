//! 随插件生命周期管理的后台任务作用域。

use super::{PluginActivationReason, invocation};
use crate::core::log_context;
use anyhow::Result;
use std::sync::Arc;

/// 随插件生命周期管理的后台任务作用域。
///
/// 插件用 [`crate::PluginContext::spawn`] 启动轮询、订阅等长驻任务，宿主负责在插件禁用、
/// 卸载或实例重建前统一 abort 并等待退出（quiescence），取代插件各自手写
/// "JoinHandle 列表 + drain + abort + await" 的样板。panic 会被捕获并记入宿主日志，
/// 不会带崩进程。普通异步后台任务每个作用域最多 256 个；绘图和浏览器任务使用各自配额。
pub struct PluginTaskScope {
    pub(super) plugin: String,
    business_gate: nuono_app::business_runtime::BusinessGate,
    pub(super) activation_reason: PluginActivationReason,
    closed: std::sync::atomic::AtomicBool,
    executor: Option<crate::runtime::RuntimeExecutor>,
    tasks: std::sync::Mutex<Vec<Box<dyn crate::runtime::RuntimeTask>>>,
    async_slots: Arc<tokio::sync::Semaphore>,
    activity: Arc<TaskActivity>,
    cleanup: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    render_pool: Arc<crate::RenderPool>,
    image_output: crate::PluginImageOutput,
    closed_notify: tokio::sync::Notify,
}

impl std::fmt::Debug for PluginTaskScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginTaskScope")
            .field("plugin", &self.plugin)
            .field("activation_reason", &self.activation_reason)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

const MAX_PLUGIN_ASYNC_TASKS: usize = 256;

#[cfg(feature = "mcp")]
#[path = "mcp_scope.rs"]
mod mcp_scope;

#[derive(Default)]
struct TaskActivity {
    active: std::sync::atomic::AtomicUsize,
    changed: tokio::sync::Notify,
}

impl TaskActivity {
    fn register(self: &Arc<Self>) -> TaskCompletion {
        self.active
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        TaskCompletion(self.clone())
    }

    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return;
            }
            changed.await;
        }
    }
}

struct TaskCompletion(Arc<TaskActivity>);

impl Drop for TaskCompletion {
    fn drop(&mut self) {
        if self
            .0
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            self.0.changed.notify_waiters();
        }
    }
}

// 字段声明顺序不可调换：确保先析构 `future` 捕获的资源，再归还并发许可（`_slot`），
// 最后才触发完成通知（`_completion`），即使该 future 从未被轮询也能在 shutdown 前被正确观测到。
struct ScopedFuture<F> {
    future: std::pin::Pin<Box<F>>,
    _slot: tokio::sync::OwnedSemaphorePermit,
    _completion: TaskCompletion,
}

impl<F: std::future::Future<Output = ()>> std::future::Future for ScopedFuture<F> {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.get_mut().future.as_mut().poll(cx)
    }
}

struct ScopedBlocking<F> {
    job: Option<F>,
    _completion: TaskCompletion,
}

impl<F: FnOnce()> ScopedBlocking<F> {
    fn run(mut self) {
        self.job.take().expect("blocking job is called once")();
    }
}

impl PluginTaskScope {
    pub fn new(plugin: &str) -> Self {
        Self::with_render_pool(plugin, crate::RenderPool::shared())
    }

    pub fn with_render_pool(plugin: &str, pool: Arc<crate::RenderPool>) -> Self {
        Self {
            plugin: plugin.to_string(),
            business_gate: nuono_app::business_runtime::BusinessGate::running(),
            activation_reason: PluginActivationReason::Enable,
            closed: std::sync::atomic::AtomicBool::new(false),
            executor: crate::runtime::RuntimeExecutor::current(),
            tasks: std::sync::Mutex::new(Vec::new()),
            async_slots: Arc::new(tokio::sync::Semaphore::new(MAX_PLUGIN_ASYNC_TASKS)),
            activity: Arc::new(TaskActivity::default()),
            cleanup: std::sync::Mutex::new(Vec::new()),
            render_pool: pool,
            image_output: crate::PluginImageOutput::default(),
            closed_notify: tokio::sync::Notify::new(),
        }
    }

    /// 在将任务作用域共享给插件前，注入宿主动态图片输出配置源。
    pub fn with_image_output(mut self, image_output: crate::PluginImageOutput) -> Self {
        self.image_output = image_output;
        self
    }

    /// 宿主创建激活作用域时指定来源。独立构造的测试作用域默认视为手动启用。
    pub fn with_activation_reason(mut self, reason: PluginActivationReason) -> Self {
        self.activation_reason = reason;
        self
    }

    /// 宿主为当前激活周期注入业务许可；普通后台任务在许可发布前不会被轮询。
    pub fn with_business_gate(mut self, gate: nuono_app::business_runtime::BusinessGate) -> Self {
        self.business_gate = gate;
        self
    }

    /// 宿主完成启用与声明发布后放行业务任务。已关闭的作用域不能重新打开。
    pub fn open_business(&self) -> bool {
        !self.is_closed() && self.business_gate.open()
    }

    /// 取消等待业务启动的任务；已运行任务由 shutdown 统一收尾。
    pub fn close_business(&self) {
        self.business_gate.close();
    }

    /// 当前作用域是否已发布业务许可且未被停用。
    pub fn business_is_running(&self) -> bool {
        !self.is_closed() && self.business_gate.is_running()
    }

    pub async fn image_output_settings(&self) -> Result<crate::ImageOutputSettings> {
        anyhow::ensure!(!self.is_closed(), "插件已停用，不能读取图片输出设置");
        let settings = self.image_output.settings().await?;
        anyhow::ensure!(!self.is_closed(), "插件已停用，不能读取图片输出设置");
        Ok(settings)
    }

    /// 生成图片的闭包在线程里执行。取消等待不会提前释放仍在运行的绘图配额；
    /// 禁用插件时会等待已经开始的工作结束，尚未开始的工作不会执行。
    pub async fn render<T, F>(&self, name: &str, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let invocation_guard = invocation::capture(&self.plugin);
        let configurations = crate::config::capture_runtime_configurations();
        let closed = self.closed_notify.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        anyhow::ensure!(!self.is_closed(), "插件已停用，不能生成图片");
        let admitted = self.render_pool.admit()?;
        let slot = tokio::select! {
            biased;
            _ = &mut closed => return Err(anyhow::anyhow!("插件已停用，绘图任务已取消")),
            permit = self.render_pool.acquire() => permit?,
        };
        let executor = self
            .executor
            .clone()
            .or_else(crate::runtime::RuntimeExecutor::current)
            .ok_or_else(|| anyhow::anyhow!("绘图需要运行中的宿主 runtime"))?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        {
            let mut tasks = self.tasks.lock().expect("锁已中毒");
            anyhow::ensure!(!self.is_closed(), "插件已停用，绘图任务已取消");
            let label = format!("{}:{name}", self.plugin);
            let dispatcher = tracing::dispatcher::get_default(Clone::clone);
            let span = tracing::info_span!("plugin_render", plugin = %self.plugin, task = name);
            let plugin = self.plugin.clone();
            let job = ScopedBlocking {
                job: Some(move || {
                    log_context::scope_blocking(Some(plugin), || {
                        invocation::run_blocking(invocation_guard, || {
                            let (_admitted, _slot) = (admitted, slot);
                            if sender.is_closed() {
                                return;
                            }
                            let result = tracing::dispatcher::with_default(&dispatcher, || {
                                let _entered = span.enter();
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                                    .unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("绘图任务 {label} 发生 panic"))
                                    })
                            });
                            // 必须先释放配额与并发许可，确保下一个渲染任务可以进入后，再通知调用方本次任务完成。
                            drop((_admitted, _slot));
                            let _ = sender.send(result);
                        })
                    });
                }),
                _completion: self.activity.register(),
            };
            let handle = executor.spawn_blocking(Box::new(move || {
                crate::config::inherit_blocking_configurations(configurations, || job.run())
            }));
            tasks.retain(|task| !task.is_finished());
            tasks.push(handle);
        }
        receiver
            .await
            .map_err(|_| anyhow::anyhow!("绘图任务已取消或宿主已退出"))?
    }

    /// 在创建此作用域的本地 runtime 上登记受管业务任务，宿主放行后才开始执行。
    ///
    /// future 必须输出 `()`；插件自己的错误处理应在 future 内部完成（记录后继续或
    /// 退出）。任务句柄由作用域跟踪，调用方无需保存。on_load/on_enable 不得等待其结果。
    pub fn spawn<F>(&self, name: &str, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if !self.try_spawn(name, fut) {
            if self.is_closed() {
                tracing::warn!(plugin = %self.plugin, task = name, "插件已停用，未启动后台任务");
            } else {
                tracing::warn!(plugin = %self.plugin, task = name, "插件后台任务容量已满或 runtime 不可用，未启动后台任务");
            }
        }
    }

    /// 启动可结束的本地初始化辅助任务，不等待业务许可。
    ///
    /// 仅用于 on_load 必须等待的准备工作。外部连接、订阅、推送和周期循环必须使用
    /// spawn；初始化任务同样受禁用、卸载和任务额度约束。
    pub fn spawn_initialization<F>(&self, name: &str, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if !self.try_spawn_initialization(name, fut) {
            tracing::warn!(plugin = %self.plugin, task = name, "初始化任务未被接纳：作用域已关闭、容量已满或 runtime 不可用");
        }
    }

    /// 尝试启动可结束的初始化辅助任务。拒绝时不执行 future。
    pub fn try_spawn_initialization<F>(&self, name: &str, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.spawn_scoped(name, fut)
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(any(feature = "obscura", test))]
    pub(crate) async fn cancelled(&self) {
        let closed = self.closed_notify.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        if !self.is_closed() {
            closed.await;
        }
    }

    /// 持续追踪浏览器抓取任务直至其底层线程真正退出（即使调用方已提前取消等待，因为 V8 执行线程无法被 Tokio 强行中止）。
    #[cfg(any(feature = "obscura", test))]
    pub(crate) fn spawn_browser_job(&self, job: impl FnOnce() + Send + 'static) -> Result<()> {
        let executor = self
            .executor
            .clone()
            .or_else(crate::runtime::RuntimeExecutor::current)
            .ok_or_else(|| anyhow::anyhow!("浏览器需要运行中的宿主 runtime"))?;
        let mut tasks = self.tasks.lock().expect("锁已中毒");
        anyhow::ensure!(!self.is_closed(), "插件已停用，不能抓取页面");
        let invocation_guard = invocation::capture(&self.plugin);
        let configurations = crate::config::capture_runtime_configurations();
        tasks.retain(|task| !task.is_finished());
        let plugin = self.plugin.clone();
        let job = ScopedBlocking {
            job: Some(move || {
                log_context::scope_blocking(Some(plugin), || {
                    invocation::run_blocking(invocation_guard, job)
                })
            }),
            _completion: self.activity.register(),
        };
        tasks.push(executor.spawn_blocking(Box::new(move || {
            crate::config::inherit_blocking_configurations(configurations, || job.run())
        })));
        Ok(())
    }

    /// 已停用、普通后台任务达到 256 个或 runtime 不可用时返回 false。
    /// 拒绝的 future 不会执行；容量在任务 future 的资源释放后归还。
    pub fn try_spawn<F>(&self, name: &str, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let gate = self.business_gate.clone();
        self.spawn_scoped(name, async move {
            if gate.wait_until_running().await {
                fut.await;
            }
        })
    }

    fn spawn_scoped<F>(&self, name: &str, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(executor) = self
            .executor
            .clone()
            .or_else(crate::runtime::RuntimeExecutor::current)
        else {
            return false;
        };
        let Ok(slot) = self.async_slots.clone().try_acquire_owned() else {
            return false;
        };
        let mut tasks = self.tasks.lock().expect("锁已中毒");
        if self.is_closed() {
            // 析构插件 future 时可能重入当前作用域，因此必须先释放 tasks 锁。
            drop(tasks);
            return false;
        }
        let plugin = self.plugin.clone();
        let log_plugin = Some(plugin.clone());
        let label = name.to_string();
        let invocation_guard = invocation::capture(&self.plugin);
        let configurations = crate::config::capture_runtime_configurations();
        // 先将插件 future 装箱（Box::pin），避免外层配置作用域、调用上下文和 catch_unwind 在每次 poll 时反复内联拷贝体积较大的 future。
        let fut = Box::pin(fut);
        let guarded = async move {
            crate::config::inherit_runtime_configurations(configurations,invocation::inherit(invocation_guard, async move {
                if let Err(panic) =
                    futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(fut)).await
                {
                    let msg = panic
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".to_string());
                    tracing::warn!(plugin = %plugin, task = %label, "插件后台任务 panic: {msg}");
                }
            }))
            .await;
        };
        let guarded = ScopedFuture {
            future: Box::pin(
                tracing::instrument::WithSubscriber::with_current_subscriber(log_context::scope(
                    log_plugin, guarded,
                )),
            ),
            _slot: slot,
            _completion: self.activity.register(),
        };
        let handle = executor.spawn(Box::pin(guarded));
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
        true
    }

    #[doc(hidden)]
    pub fn on_shutdown(&self, cleanup: impl FnOnce() + Send + 'static) {
        let _cleanup = self.activity.register();
        let mut callbacks = self.cleanup.lock().expect("锁已中毒");
        if self.is_closed() {
            drop(callbacks);
            self.run_cleanup(Box::new(cleanup));
        } else {
            callbacks.push(Box::new(cleanup));
        }
    }

    fn run_cleanup(&self, callback: Box<dyn FnOnce() + Send>) {
        if log_context::scope_blocking(Some(self.plugin.clone()), || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback))
        })
        .is_err()
        {
            tracing::warn!(plugin = %self.plugin, "插件订阅清理回调 panic，继续清理其余订阅");
        }
    }

    fn cleanup_subscriptions(&self) {
        let cleanup = std::mem::take(&mut *self.cleanup.lock().expect("锁已中毒"));
        for callback in cleanup {
            self.run_cleanup(callback);
        }
    }

    #[doc(hidden)]
    pub fn abort_all(&self) {
        self.business_gate.close();
        // 将同步清理过程也纳入活动计数屏障，防止并发调用 shutdown 时在其他线程尚未清理完订阅前就提前返回。
        let _cleanup = self.activity.register();
        {
            let tasks = self.tasks.lock().expect("锁已中毒");
            self.closed
                .store(true, std::sync::atomic::Ordering::Release);
            self.closed_notify.notify_waiters();
            for task in tasks.iter() {
                task.abort();
            }
        }
        // 清理回调可能重入当前作用域，切勿在持有 tasks 锁时执行回调。
        self.cleanup_subscriptions();
    }

    /// abort 所有受管任务并等待其资源释放，包括无法中断的已启动阻塞任务。
    /// 并发调用和取消等待不会丢失任务记录，后续调用仍等待同一个退出屏障。
    /// 受管任务内部调用会取消该任务自身；外部调用方负责等待完整退出。
    pub async fn shutdown(&self) {
        self.abort_all();
        self.activity.wait().await;
        self.cleanup_subscriptions();
        self.tasks.lock().expect("锁已中毒").clear();
    }
}

impl Drop for PluginTaskScope {
    fn drop(&mut self) {
        self.business_gate.close();
        self.cleanup_subscriptions();
        for task in self.tasks.get_mut().expect("锁已中毒").drain(..) {
            task.abort();
        }
    }
}

#[cfg(test)]
mod task_scope_tests {
    #[tokio::test]
    async fn abort_all_removes_subscriptions_without_locking_out_reentrant_cleanup() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let scope = Arc::new(super::PluginTaskScope::new("abort-cleanup"));
        let completed = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&scope);
        let count = completed.clone();
        scope.on_shutdown(move || {
            assert!(!weak.upgrade().unwrap().try_spawn("closed", async {}));
            count.fetch_add(1, Ordering::SeqCst);
        });
        scope.on_shutdown(|| panic!("cleanup probe"));
        let count = completed.clone();
        scope.on_shutdown(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        scope.abort_all();
        scope.abort_all();
        scope.shutdown().await;
        assert_eq!(completed.load(Ordering::SeqCst), 2);
    }

    use super::PluginTaskScope;
    use std::sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    };

    #[tokio::test]
    async fn shutdown_reaps_cleanup_registered_by_a_cancelled_task() {
        struct RegisterOnDrop(Weak<PluginTaskScope>, Arc<AtomicBool>);
        impl Drop for RegisterOnDrop {
            fn drop(&mut self) {
                if let Some(scope) = self.0.upgrade() {
                    let cleaned = self.1.clone();
                    scope.on_shutdown(move || cleaned.store(true, Ordering::SeqCst));
                }
            }
        }
        let scope = Arc::new(PluginTaskScope::new("shutdown-race"));
        let cleaned = Arc::new(AtomicBool::new(false));
        let guard = RegisterOnDrop(Arc::downgrade(&scope), cleaned.clone());
        let (started, ready) = tokio::sync::oneshot::channel();
        scope.spawn("register-at-cancellation", async move {
            let _guard = guard;
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        scope.shutdown().await;
        assert!(cleaned.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/plugin/task_scope_fault_tests.rs"]
mod task_scope_fault_tests;

#[cfg(test)]
mod business_task_tests {
    use super::PluginTaskScope;
    use nuono_app::business_runtime::BusinessGate;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[tokio::test]
    async fn initialization_can_finish_while_business_waits_for_publication() {
        let gate = BusinessGate::paused();
        let scope = PluginTaskScope::new("startup-order").with_business_gate(gate);
        let (business_tx, mut business_rx) = tokio::sync::oneshot::channel();
        scope.spawn("business", async move {
            let _ = business_tx.send(());
        });
        let (initial_tx, initial_rx) = tokio::sync::oneshot::channel();
        scope.spawn_initialization("local-prepare", async move {
            let _ = initial_tx.send(());
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), initial_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            business_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(scope.open_business());
        tokio::time::timeout(std::time::Duration::from_secs(1), business_rx)
            .await
            .unwrap()
            .unwrap();
        scope.shutdown().await;
    }

    #[tokio::test]
    async fn disabling_before_start_drops_queued_work_without_polling_it() {
        struct Release(Arc<AtomicBool>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let scope =
            PluginTaskScope::new("cancel-before-start").with_business_gate(BusinessGate::paused());
        let ran = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let captured = Release(released.clone());
        let task_ran = ran.clone();
        scope.spawn("must-not-run", async move {
            let _captured = captured;
            task_ran.store(true, Ordering::SeqCst);
        });
        scope.shutdown().await;
        assert!(!ran.load(Ordering::SeqCst));
        assert!(released.load(Ordering::SeqCst));
        assert!(!scope.open_business());
        assert!(!scope.try_spawn_initialization("closed", async {}));
    }
}
