//! 跨层共享的日志插件归属上下文（随异步 Future 轮询与受管阻塞任务进入、退出）。
//! 仅用于观测与日志归属标记，不用于权限判断；共享底层组件可同时服务多个插件。

use std::future::Future;

tokio::task_local! {
    static PLUGIN: Option<String>;
}

/// 当前执行工作的插件名；没有明确来源时返回 `None`。
pub fn current_plugin() -> Option<String> {
    PLUGIN.try_with(Clone::clone).ok().flatten()
}

/// 为一次异步调用设置来源，挂起、完成、取消和 panic 时恢复外层上下文。
pub async fn scope<F: Future>(plugin: Option<String>, future: F) -> F::Output {
    PLUGIN.scope(plugin, future).await
}

/// 为同步工作设置来源，退出或 panic 后不会污染复用的工作线程。
pub fn scope_blocking<T>(plugin: Option<String>, job: impl FnOnce() -> T) -> T {
    PLUGIN.sync_scope(plugin, job)
}
