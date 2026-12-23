//! Agent 任务会话级占位守卫、取消/追加指令队列与异常 Drop 时的有界中断清理。

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use dashmap::DashMap;
use nuono_app::ai::ChatMessage;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

use crate::input::HistoryMessage;

use super::model::is_active;

pub(crate) type ActiveRuns = Arc<DashMap<String, Arc<RunControl>>>;

pub(crate) struct RunControl {
    pub(super) id: String,
    pub(crate) execution_owner: String,
    pub(super) cancel: watch::Sender<bool>,
    pub(super) completed: watch::Sender<bool>,
    pub(super) steering: Mutex<SteeringQueue>,
}

impl RunControl {
    pub(crate) async fn wait_settled(&self) -> Result<()> {
        let mut completed = self.completed.subscribe();
        if *completed.borrow() {
            return Ok(());
        }
        tokio::time::timeout(Duration::from_secs(7), async {
            while !*completed.borrow() {
                if completed.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .map_err(|_| NuonoError::Internal("子任务取消收尾超过等待预算".into()))
    }
}

#[derive(Default)]
pub(super) struct SteeringQueue {
    pub(super) messages: Vec<SteeringInput>,
    pub(super) closed: bool,
}

// 旧检查点存的是裸字符串。新的类型化输入会保留图片与回复元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SteeringInput {
    Text(String),
    Message(Box<HistoryMessage>),
}

impl SteeringInput {
    pub(super) fn chat_message(&self) -> ChatMessage {
        match self {
            Self::Text(text) => ChatMessage::user(text),
            Self::Message(message) => message.chat_message(),
        }
    }

    pub(super) fn storage(&self) -> Result<(&'static str, String)> {
        match self {
            Self::Text(text) => Ok(("user", text.clone())),
            Self::Message(message) => Ok((
                "user_context",
                serde_json::to_string(message).map_err(|e| NuonoError::Internal(e.to_string()))?,
            )),
        }
    }
}

pub(crate) struct RunGuard {
    pub(super) runs: ActiveRuns,
    pub(super) session: String,
    pub(super) control: Arc<RunControl>,
    pub(super) execution_slot: Option<tokio::sync::OwnedSemaphorePermit>,
    pub(super) lifecycle: Arc<crate::lifecycle::AgentLifecycle>,
    pub(super) db: Arc<dyn crate::store::AgentStore>,
    pub(super) settled: std::sync::atomic::AtomicBool,
    pub(super) parent_control: Option<Arc<RunControl>>,
}

impl RunGuard {
    pub(crate) fn with_parent(mut self, parent: Option<&str>) -> Self {
        self.parent_control = parent.and_then(|id| {
            self.runs
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.value().clone())
        });
        self
    }

    pub(crate) fn execution_owner(&self) -> String {
        self.control.execution_owner.clone()
    }

    pub(crate) fn arm(&self) {
        self.settled
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn settled(&self) {
        self.settled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn with_execution_slot(mut self, permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        self.execution_slot = Some(permit);
        self
    }
}

struct RunCleanupOwner {
    runs: ActiveRuns,
    session: String,
    control: Arc<RunControl>,
    _execution_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for RunCleanupOwner {
    fn drop(&mut self) {
        drop(self._execution_slot.take());
        self.runs.remove_if(&self.session, |_, current| {
            Arc::ptr_eq(current, &self.control)
        });
        self.control.completed.send_replace(true);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let owner = RunCleanupOwner {
            runs: self.runs.clone(),
            session: self.session.clone(),
            control: self.control.clone(),
            _execution_slot: self.execution_slot.take(),
        };
        if self.settled.load(std::sync::atomic::Ordering::Acquire) {
            drop(owner);
            return;
        }
        self.control
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        let db = self.db.clone();
        let lifecycle = self.lifecycle.clone();
        let id = self.control.id.clone();
        let execution_owner = self.control.execution_owner.clone();
        let parent_control = self.parent_control.clone();
        self.lifecycle.spawn(async move {
            let owner = owner;
            // 在保留本会话所有权的同时读取当前 revision。
            // 覆盖「写已提交但取消时丢失确认」的情况。
            let mut expected_revision = None;
            for attempt in 0..3 {
                let result = tokio::time::timeout(Duration::from_secs(2), async {
                    let Some(mut row) = db.get_agent_run(&id).await? else {
                        return Ok(true);
                    };
                    let mut user_cancelled = *owner.control.cancel.borrow()
                        || parent_control
                            .as_ref()
                            .is_some_and(|parent| *parent.cancel.borrow());
                    if !user_cancelled && let Some(parent) = &row.parent_id {
                        user_cancelled = db
                            .get_agent_run(parent)
                            .await?
                            .is_some_and(|parent| parent.status == "cancelled");
                    }
                    if row.status != "running" && !(user_cancelled && row.status == "cancelled") {
                        return Ok(true);
                    }
                    let mut checkpoint: serde_json::Value =
                        serde_json::from_str(&row.state_json)
                            .map_err(|_| NuonoError::Validation("中断检查点无法解码".into()))?;
                    if checkpoint
                        .get("execution_owner")
                        .and_then(serde_json::Value::as_str)
                        != Some(execution_owner.as_str())
                    {
                        return Ok(true);
                    }
                    if user_cancelled {
                        if row.status == "running" {
                            let expected = *expected_revision.get_or_insert(row.revision);
                            if row.revision != expected {
                                return Ok(true);
                            }
                            row.status = "cancelled".into();
                            checkpoint["reply"] = json!("任务已取消");
                            row.state_json = checkpoint.to_string();
                            if !db.update_agent_run(row, expected).await? {
                                return Ok(true);
                            }
                        }
                        cancel_saved_descendants(db.as_ref(), &id).await?;
                        return Ok(true);
                    }
                    let expected = *expected_revision.get_or_insert(row.revision);
                    if row.revision != expected {
                        return Ok(true);
                    }
                    // CAS 失败表示更新的所有者/状态已胜出。绝不要追赶其 revision。
                    db.interrupt_agent_run(
                        &id,
                        expected,
                        "执行所有者已结束；未确认的模型或工具步骤不会自动重放",
                    )
                    .await
                    .map(|_| true)
                })
                .await;
                if matches!(result, Ok(Ok(true))) {
                    lifecycle.clear_failure(&id);
                    return;
                }
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
                }
            }
            lifecycle.record_run_failure(
                id,
                execution_owner,
                "有限重试后仍不能保存执行收尾状态".into(),
            );
        });
    }
}

/// 显式取消还必须关闭没有存活 guard 的排队/暂停后代。
/// 在同一次有界清理尝试内调用；CAS 竞争从已保存状态重试。
async fn cancel_saved_descendants(db: &dyn crate::store::AgentStore, parent: &str) -> Result<()> {
    let mut pending = vec![parent.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(parent) = pending.pop() {
        if !seen.insert(parent.clone()) {
            continue;
        }
        for mut child in db.list_agent_children(&parent).await? {
            pending.push(child.id.clone());
            if !is_active(&child.status) {
                continue;
            }
            let expected = child.revision;
            let mut state: serde_json::Value = serde_json::from_str(&child.state_json)
                .map_err(|_| NuonoError::Validation("取消子任务检查点无法解码".into()))?;
            state["reply"] = json!("父任务已取消");
            child.status = "cancelled".into();
            child.state_json = state.to_string();
            if !db.update_agent_run(child, expected).await? {
                return Err(NuonoError::Conflict("子任务取消状态发生竞争".into()));
            }
        }
    }
    Ok(())
}
