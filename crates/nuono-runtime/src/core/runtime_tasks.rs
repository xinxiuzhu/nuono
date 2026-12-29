//! 运行时实例级后台任务跟踪器。
//!
//! 用于统一托管绑定到单个 [`crate::core::ConnectionManager`] 实例的常驻循环与异步收尾任务，
//! 在优雅停机时先广播取消令牌并关闭登记入口，再等待全部在途任务完成退出，防止任务泄漏或与数据库关闭竞态。

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

struct RuntimeTasksInner {
    token: CancellationToken,
    tracker: TaskTracker,
    registration: Mutex<()>,
}

impl Drop for RuntimeTasksInner {
    fn drop(&mut self) {
        self.token.cancel();
        self.tracker.close();
    }
}

/// 绑定到运行时实例的后台任务生命周期控制器。
#[derive(Clone)]
pub struct RuntimeTasks {
    inner: Arc<RuntimeTasksInner>,
}

impl std::fmt::Debug for RuntimeTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTasks")
            .field("closed", &self.is_closed())
            .field("in_flight", &self.len())
            .finish()
    }
}

impl Default for RuntimeTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeTasks {
    /// 创建新的实例级后台任务跟踪器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RuntimeTasksInner {
                token: CancellationToken::new(),
                tracker: TaskTracker::new(),
                registration: Mutex::new(()),
            }),
        }
    }

    /// 获取供常驻后台循环监听的取消令牌。
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.inner.token.clone()
    }

    /// 登记并启动一个受跟踪的后台任务；若跟踪器已关闭则拒绝启动并返回 `false`。
    pub fn spawn(
        &self,
        name: &'static str,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        // 与 `close()` 共用互斥锁，确保停机关闭与新任务登记严格串行化，不漏掉刚派发的任务。
        let _registration = self
            .inner
            .registration
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.inner.token.is_cancelled() {
            return false;
        }
        let token = self.inner.token.clone();
        self.inner.tracker.spawn(async move {
            if let Err(payload) = AssertUnwindSafe(future).catch_unwind().await {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("非字符串 panic");
                tracing::error!(task = name, panic = message, "运行时后台任务 panic");
            }
            tracing::debug!(
                task = name,
                cancelled = token.is_cancelled(),
                "运行时后台任务已退出"
            );
        });
        true
    }

    /// 广播取消信号并关闭新任务登记（幂等）。
    pub fn close(&self) {
        let _registration = self
            .inner
            .registration
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.inner.token.cancel();
        self.inner.tracker.close();
    }

    /// 关闭新任务登记并等待所有已在途的后台任务退出。
    pub async fn shutdown(&self) {
        self.close();
        self.inner.tracker.wait().await;
    }

    /// 返回当前跟踪器是否已进入关闭状态。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.token.is_cancelled()
    }

    /// 返回当前尚未退出的后台任务数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.tracker.len()
    }

    /// 返回当前是否已无在途后台任务。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.tracker.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn runtime_tasks_shutdown_cancels_loops_waits_for_in_flight_and_rejects_new_spawns() {
        let tasks = RuntimeTasks::new();
        let loop_exited = Arc::new(AtomicBool::new(false));
        let loop_exited_flag = loop_exited.clone();
        let stop = tasks.token();
        assert!(tasks.spawn("loop", async move {
            stop.cancelled().await;
            loop_exited_flag.store(true, Ordering::SeqCst);
        }));

        let finished_write = Arc::new(AtomicBool::new(false));
        let finished_write_flag = finished_write.clone();
        assert!(tasks.spawn("in-flight-write", async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            finished_write_flag.store(true, Ordering::SeqCst);
        }));

        tokio::time::timeout(Duration::from_secs(2), tasks.shutdown())
            .await
            .expect("后台任务应在停机时完成退出");
        assert!(loop_exited.load(Ordering::SeqCst));
        assert!(finished_write.load(Ordering::SeqCst));
        assert!(tasks.is_closed());
        assert!(tasks.is_empty());
        assert!(!tasks.spawn("after-close", async {}));
    }

    #[tokio::test]
    async fn runtime_tasks_catches_panicking_task_without_blocking_shutdown() {
        let tasks = RuntimeTasks::new();
        assert!(tasks.spawn("panicky", async {
            panic!("模拟后台任务异常");
        }));
        tokio::time::timeout(Duration::from_secs(2), tasks.shutdown())
            .await
            .expect("panic 任务不应阻塞停机等待");
        assert!(tasks.is_empty());
    }
}
