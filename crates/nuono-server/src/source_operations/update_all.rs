//! `nuono 全部更新` 服务端编排：统一检查 Nuono 框架与全部已安装扩展（插件与适配器）的远端更新，
//! 在单次互斥事务内拉取并校验源码、执行一次统一的 Cargo 构建与发布，并在托管模式下自动重启生效。
mod repo;

#[cfg(test)]
use super::StorePlugin;
use super::{OperationContext, git, is_valid_plugin_id, is_valid_repo_url, jobs, store_catalog};
use nuono_backup::operation_error::{OperationError as OpError, Result as OpResult};
use nuono_runtime::core_commands::{RestartReplyTarget, UpdateAllService, UpdateProgressReporter};
use nuono_tooling::recovery::{persist, phase, process_alive, read_jobs};
use nuono_tooling::source_build::{self, SourceKind};
use repo::{
    apply_source_updates, check_framework_repo, check_installed_extensions, format_failure_message,
    format_up_to_date_summary, format_update_completed, format_update_started, kind_label,
    supersede_updated_jobs, workspace_version,
};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::OwnedMutexGuard;

/// 需要本次构建中暂时隔离（写入 `.nuono-disabled` 排除编译，保留源码与数据）的扩展目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IsolateExtension {
    pub kind: SourceKind,
    pub id: String,
    pub reason: String,
}

const MAX_CAPTURED_BUILD_LINES: usize = 8;

/// 聊天指令触发联合更新时的附加回报与自动重启回执上下文。
struct ChatUpdateHooks {
    reporter: UpdateProgressReporter,
    restart_reply: Option<RestartReplyTarget>,
}

/// 聊天指令 `nuono 全部更新` 的服务端实现，与 WebUI 联合更新共用同一套持久化任务与编译日志管线。
pub(crate) struct ServerUpdateAllService {
    context: OperationContext,
}

impl ServerUpdateAllService {
    pub(crate) fn new(context: OperationContext) -> Self {
        Self { context }
    }
}

async fn acquire_update_all_lock(
    state: &OperationContext,
) -> OpResult<(PathBuf, OwnedMutexGuard<()>)> {
    if has_pending_restore(&state.data) {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能执行更新",
        ));
    }
    if state.framework_control.last_signal().is_some() {
        return Err(OpError::conflict("服务已经在停止或重启，请等待操作完成"));
    }
    let root = jobs::source_root()?;
    if !jobs::tool_exists("cargo") || !jobs::tool_exists("git") {
        return Err(OpError::conflict("缺少 Cargo 或 Git，无法执行在线联合更新"));
    }
    let Ok(guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "已有源码操作、构建或缓存维护正在运行，请稍后再试",
        ));
    };
    if has_pending_restore(&state.data) {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能执行更新",
        ));
    }
    if state.framework_control.last_signal().is_some() {
        return Err(OpError::conflict("服务已经在停止或重启，请等待操作完成"));
    }
    jobs::reconcile_locked(state).await?;
    if read_jobs(&jobs::directory(state))?
        .iter()
        .any(|job| job.active() && process_alive(job.owner_pid))
    {
        return Err(OpError::conflict("已有源码任务仍在运行，请等待该任务结束"));
    }
    Ok((root, guard))
}

fn create_update_all_job(
    state: &OperationContext,
    isolate_extensions: &[IsolateExtension],
    follow_upstream: bool,
) -> OpResult<jobs::StoreJob> {
    let now = chrono::Utc::now().to_rfc3339();
    let job = jobs::StoreJob {
        kind: SourceKind::Plugin,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: "nuono".into(),
        operation: "update_all".into(),
        phase: "queued".into(),
        message: if isolate_extensions.is_empty() {
            if follow_upstream {
                "正在按仓库最新提交检查 Nuono 框架与全部已安装扩展的更新".into()
            } else {
                "正在检查 Nuono 框架与全部已安装扩展的更新".into()
            }
        } else {
            "正在隔离不兼容扩展并检查框架与扩展更新".into()
        },
        error: None,
        created_at: now.clone(),
        updated_at: now,
        repo_url: None,
        previous_commit: None,
        previous_branch: None,
        target_commit: None,
        expected_source_commit: None,
        source_switched: Some(false),
        staged_name: None,
        runtime_name: None,
        previously_enabled: false,
        purge_config: false,
        purge_data: false,
        follow_upstream,
        expected: None,
        artifact: None,
        failed_extensions: Vec::new(),
        owner_pid: std::process::id(),
        log: String::new(),
        last_log_line: None,
    };
    persist(&jobs::directory(state), &job)?;
    Ok(job)
}

#[async_trait::async_trait]
impl UpdateAllService for ServerUpdateAllService {
    async fn start_update_all(
        &self,
        reporter: UpdateProgressReporter,
        restart_reply: Option<RestartReplyTarget>,
    ) -> Result<String, String> {
        let (root, guard) = acquire_update_all_lock(&self.context)
            .await
            .map_err(|error| error.to_string())?;
        let job =
            create_update_all_job(&self.context, &[], false).map_err(|error| error.to_string())?;
        let context = self.context.clone();
        tokio::spawn(async move {
            run_update_all_job(
                context,
                root,
                guard,
                job,
                Vec::new(),
                false,
                Some(ChatUpdateHooks {
                    reporter,
                    restart_reply,
                }),
            )
            .await;
        });
        Ok("正在检查 Nuono 框架与已安装扩展的更新，请稍候…".into())
    }
}

fn has_pending_restore(data: &Path) -> bool {
    nuono_backup::transfer::is_pending(data)
        || fs::symlink_metadata(data.join(nuono_backup::RESTORE_MARKER)).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameworkUpdate {
    branch: String,
    from: String,
    to: String,
    behind: usize,
    from_version: Option<String>,
    /// 更新前框架处于游离 HEAD（detached HEAD），应用更新时将直接快进切回 `branch` 自愈。
    was_detached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameworkCheck {
    UpToDate {
        commit: String,
        version: Option<String>,
    },
    LocalAhead {
        commit: String,
        version: Option<String>,
        ahead: usize,
    },
    UpdateAvailable(FrameworkUpdate),
    Skipped {
        commit: Option<String>,
        version: Option<String>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExtensionCheckoutMode {
    Detach,
    FastForwardBranch(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtensionUpdate {
    kind: SourceKind,
    id: String,
    target: PathBuf,
    from: String,
    to: String,
    from_version: Option<String>,
    previous_branch: Option<String>,
    mode: ExtensionCheckoutMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExtensionCheck {
    UpToDate {
        kind: SourceKind,
        id: String,
        version: Option<String>,
        commit: String,
    },
    LocalAhead {
        kind: SourceKind,
        id: String,
        version: Option<String>,
        commit: String,
        ahead: usize,
        /// 为 `true` 表示已与仓库远端同步、仅领先商店固定提交；为 `false` 表示本地提交领先远端。
        ahead_of_store: bool,
    },
    UpdateAvailable(ExtensionUpdate),
    Skipped {
        kind: SourceKind,
        id: String,
        reason: String,
    },
}

#[derive(Debug)]
struct FrameworkRollback {
    previous_commit: String,
    target_commit: String,
    was_detached: bool,
    /// 若更新前处于游离 HEAD，`checkout -B <branch>` 会改动或新建本地分支引用；记录原状态供完整回滚。
    detached_branch_restore: Option<(String, Option<String>)>,
}

#[derive(Debug)]
struct DisabledRollback {
    target: PathBuf,
    previous_disabled: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
struct RollbackPlan {
    framework: Option<FrameworkRollback>,
    extensions: Vec<ExtensionRollback>,
    isolated: Vec<DisabledRollback>,
}

#[derive(Debug)]
struct ExtensionRollback {
    target: PathBuf,
    previous_commit: String,
    target_commit: String,
    previous_branch: Option<String>,
    previous_pin: Option<Vec<u8>>,
    previous_disabled: Option<Vec<u8>>,
}

fn restore_marker_file(path: &Path, previous: Option<&[u8]>) -> Result<(), String> {
    match previous {
        Some(bytes) => fs::write(path, bytes).map_err(|error| error.to_string()),
        None if path.exists() => fs::remove_file(path).map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

impl RollbackPlan {
    async fn restore(self, root: &Path) -> Result<(), String> {
        let mut errors = Vec::new();
        for item in self.isolated.into_iter().rev() {
            let marker = item.target.join(source_build::DISABLED_MARKER);
            if let Err(error) = restore_marker_file(&marker, item.previous_disabled.as_deref()) {
                errors.push(format!("{}: {error}", item.target.display()));
            }
        }
        for item in self.extensions.into_iter().rev() {
            if let Err(error) = restore_extension(&item).await {
                errors.push(format!("{}: {error}", item.target.display()));
            }
        }
        if let Some(framework) = self.framework
            && let Err(error) = restore_framework(root, &framework).await
        {
            errors.push(format!("Nuono 框架: {error}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }
}

async fn restore_extension(item: &ExtensionRollback) -> Result<(), String> {
    let current = git::current_commit(&item.target).await?;
    if !current.eq_ignore_ascii_case(&item.previous_commit)
        && !current.eq_ignore_ascii_case(&item.target_commit)
    {
        return Err("扩展 HEAD 已被其他操作改动，已保留现状".into());
    }
    if let Some(branch) = &item.previous_branch {
        git::run_git(&item.target, &["checkout", branch]).await?;
        git::run_git(&item.target, &["reset", "--hard", &item.previous_commit]).await?;
    } else if !current.eq_ignore_ascii_case(&item.previous_commit) {
        git::run_git(
            &item.target,
            &["checkout", "--detach", &item.previous_commit],
        )
        .await?;
    }
    restore_marker_file(
        &item.target.join(".nuono-pin"),
        item.previous_pin.as_deref(),
    )?;
    restore_marker_file(
        &item.target.join(source_build::DISABLED_MARKER),
        item.previous_disabled.as_deref(),
    )?;
    Ok(())
}

async fn restore_framework(root: &Path, item: &FrameworkRollback) -> Result<(), String> {
    let current = git::current_commit(root).await?;
    if !current.eq_ignore_ascii_case(&item.previous_commit)
        && !current.eq_ignore_ascii_case(&item.target_commit)
    {
        return Err("框架 HEAD 已被其他操作改动，已保留现状".into());
    }
    if item.was_detached {
        git::run_git(root, &["checkout", "--detach", &item.previous_commit]).await?;
        if let Some((branch, previous_tip)) = &item.detached_branch_restore {
            match previous_tip {
                Some(tip) => {
                    git::run_git(root, &["branch", "-f", branch, tip]).await?;
                }
                None => {
                    git::run_git(root, &["branch", "-D", branch]).await?;
                }
            }
        }
    } else if !current.eq_ignore_ascii_case(&item.previous_commit) {
        git::run_git(root, &["reset", "--hard", &item.previous_commit]).await?;
    }
    Ok(())
}

/// 将构建输出同时写入持久化任务日志文件，并保留最近若干行供聊天指令失败时拼接错误摘要。
fn tee_build_output(
    job_log: source_build::BuildOutput,
    captured: Option<Arc<Mutex<VecDeque<String>>>>,
) -> source_build::BuildOutput {
    Arc::new(move |line| {
        job_log(line);
        let Some(buffer_lock) = captured.as_ref() else {
            return;
        };
        let (clean, _) = nuono_telemetry::sanitize_file_line(line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut buffer) = buffer_lock.lock() {
            if buffer.len() >= MAX_CAPTURED_BUILD_LINES {
                buffer.pop_front();
            }
            buffer.push_back(trimmed.to_owned());
        }
    })
}

fn captured_error_detail(lines: &Arc<Mutex<VecDeque<String>>>, fallback: &str) -> String {
    let (clean_fallback, _) = nuono_telemetry::sanitize_file_line(fallback);
    let tail = lines
        .lock()
        .ok()
        .map(|buffer| {
            buffer
                .iter()
                .filter(|line| {
                    line.contains("error") || line.contains("failed") || line.contains("失败")
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if tail.is_empty() {
        clean_fallback
    } else {
        format!("{clean_fallback}\n{}", tail.join("\n"))
    }
}

/// 供 WebUI 提交的持久化事务性联合更新任务（同步拉取框架与全部已安装扩展源码，支持附带暂禁不兼容扩展与追仓库最新提交）。
pub(crate) async fn submit_update_all(
    state: OperationContext,
    isolate_extensions: Vec<IsolateExtension>,
    follow_upstream: bool,
) -> OpResult<jobs::StoreJob> {
    let (root, guard) = acquire_update_all_lock(&state).await?;
    for iso in &isolate_extensions {
        if !is_valid_plugin_id(&iso.id) {
            return Err(OpError::invalid(format!(
                "待隔离的扩展编号无效：{}",
                iso.id
            )));
        }
        let target = root.join(iso.kind.directory()).join(&iso.id);
        if !target.join("Cargo.toml").is_file() {
            return Err(OpError::missing(format!(
                "找不到待隔离的扩展目录：{}",
                iso.id
            )));
        }
    }

    let job = create_update_all_job(&state, &isolate_extensions, follow_upstream)?;
    let response = job.clone();
    tokio::spawn(async move {
        run_update_all_job(
            state,
            root,
            guard,
            job,
            isolate_extensions,
            follow_upstream,
            None,
        )
        .await;
    });
    Ok(response)
}

async fn run_update_all_job(
    state: OperationContext,
    root: PathBuf,
    operation_guard: OwnedMutexGuard<()>,
    mut job: jobs::StoreJob,
    isolate_extensions: Vec<IsolateExtension>,
    follow_upstream: bool,
    chat: Option<ChatUpdateHooks>,
) {
    let directory = jobs::directory(&state);
    let log = jobs::log_output(directory.clone(), job.id.clone());
    let lock_root = root.clone();
    let build_lock = match tokio::task::spawn_blocking(move || {
        source_build::application_lock(&lock_root).map_err(|error| format!("{error:#}"))
    })
    .await
    {
        Ok(Ok(lock)) => Arc::new(lock),
        Ok(Err(error)) => {
            let reason = format!("无法获取构建锁：{error}");
            log(&reason);
            job.error = Some(reason);
            let _ = phase(
                &directory,
                &mut job,
                "failed",
                "无法开始联合更新，请稍后重试",
            );
            if let Some(chat) = chat.as_ref() {
                chat.reporter
                    .send(format!("全部更新失败：无法获取构建锁（{error}）"))
                    .await;
            }
            return;
        }
        Err(error) => {
            let reason = format!("获取构建锁异常：{error}");
            log(&reason);
            job.error = Some(reason);
            let _ = phase(
                &directory,
                &mut job,
                "failed",
                "无法开始联合更新，请稍后重试",
            );
            if let Some(chat) = chat.as_ref() {
                chat.reporter
                    .send(format!("全部更新失败：获取构建锁异常（{error}）"))
                    .await;
            }
            return;
        }
    };

    let config = state.config.snapshot().await;
    let network = super::source_network(&config.plugin_store);
    let framework = check_framework_repo(&root, is_valid_repo_url, &network).await;
    let (catalog_plugins, catalog_warning) = match store_catalog(&config.plugin_store, true).await {
        Ok(catalog) => (catalog.plugins, catalog.warning),
        Err(error) => (
            Vec::new(),
            Some(format!(
                "刷新商店目录失败（{error}），将按扩展自身 Git 远端检查"
            )),
        ),
    };
    let extensions = check_installed_extensions(
        &root,
        &catalog_plugins,
        is_valid_repo_url,
        &network,
        follow_upstream,
    )
    .await;

    let framework_update = match &framework {
        FrameworkCheck::UpdateAvailable(update) => Some(update.clone()),
        _ => None,
    };
    let extension_updates: Vec<ExtensionUpdate> = extensions
        .iter()
        .filter_map(|item| match item {
            ExtensionCheck::UpdateAvailable(update) => Some(update.clone()),
            _ => None,
        })
        .collect();

    if framework_update.is_none() && extension_updates.is_empty() && isolate_extensions.is_empty() {
        let summary =
            format_up_to_date_summary(&framework, &extensions, catalog_warning.as_deref());
        for line in summary.lines() {
            log(line);
        }
        let _ = phase(
            &directory,
            &mut job,
            "applied",
            "检查完成，Nuono 框架与全部已安装扩展均已是最新版本",
        );
        if let Some(chat) = chat.as_ref() {
            chat.reporter.send(summary).await;
        }
        return;
    }

    let started = format_update_started(
        framework_update.as_ref(),
        &extension_updates,
        &extensions,
        catalog_warning.as_deref(),
    );
    for line in started.lines() {
        log(line);
    }
    for iso in &isolate_extensions {
        log(&format!(
            "- 暂时隔离 {} {}（跳过编译，保留源码与数据）：{}",
            kind_label(iso.kind),
            iso.id,
            iso.reason
        ));
    }
    if let Some(chat) = chat.as_ref() {
        chat.reporter
            .send(format!(
                "{started}\n可在管理后台「框架变更事件」实时查看编译进度与日志。"
            ))
            .await;
    }

    if let Some(update) = &framework_update {
        job.previous_commit = Some(update.from.clone());
        job.target_commit = Some(update.to.clone());
        job.previous_branch = (!update.was_detached).then(|| update.branch.clone());
    }
    job.source_switched = Some(true);
    let _ = phase(
        &directory,
        &mut job,
        "downloading",
        "正在同步 Nuono 框架与已安装扩展源码",
    );

    let mut rollback = RollbackPlan::default();
    if let Err(error) = apply_source_updates(
        &root,
        framework_update.as_ref(),
        &extension_updates,
        &isolate_extensions,
        &mut rollback,
    )
    .await
    {
        let recovery = rollback.restore(&root).await;
        let detail = format_failure_message("拉取或校验源码失败", &error, recovery);
        log(&detail);
        job.error = Some(detail.clone());
        let _ = phase(
            &directory,
            &mut job,
            "failed",
            "联合更新失败，已恢复原有源码；请查看日志",
        );
        if let Some(chat) = chat.as_ref() {
            chat.reporter.send(detail).await;
        }
        return;
    }

    let _ = phase(
        &directory,
        &mut job,
        "building",
        "正在统一编译框架与扩展，当前机器人继续使用原有程序",
    );

    let captured_lines = chat.as_ref().map(|_| {
        Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
            MAX_CAPTURED_BUILD_LINES,
        )))
    });
    let root_build = root.clone();
    let config_path = state.config.config_path().to_path_buf();
    let candidate_lock = build_lock.clone();
    let build_network = network.clone();
    let build_log = tee_build_output(log.clone(), captured_lines.clone());
    let build_result = tokio::task::spawn_blocking(move || {
        match source_build::build_candidate_locked(
            &root_build,
            nuono_build_meta::build_profile(),
            Some(build_log),
            &candidate_lock,
            &config_path,
            &build_network,
        ) {
            Ok(artifact) => Ok(artifact),
            Err(error) => {
                let failed = error
                    .downcast_ref::<source_build::BuildFailure>()
                    .map(|failure| failure.failed_extensions.clone())
                    .unwrap_or_default();
                Err((format!("构建失败: {error:#}"), failed))
            }
        }
    })
    .await;

    let artifact = match build_result {
        Ok(Ok(artifact)) => artifact,
        Ok(Err((error, failed_extensions))) => {
            let recovery = rollback.restore(&root).await;
            let detail = format_failure_message("统一编译失败", &error, recovery.clone());
            log(&detail);
            let has_incompatible = !failed_extensions.is_empty();
            job.failed_extensions = failed_extensions;
            job.error = Some(detail.clone());
            let msg = if !has_incompatible {
                "联合更新编译失败，已自动回滚源码；请查看错误日志"
            } else {
                "检测到不兼容扩展导致编译失败，已自动回滚源码；可一键暂禁不兼容扩展后继续更新"
            };
            let _ = phase(&directory, &mut job, "failed", msg);
            if let Some(chat) = chat.as_ref() {
                let mut chat_error = captured_lines
                    .as_ref()
                    .map(|lines| captured_error_detail(lines, &error))
                    .unwrap_or_else(|| error.clone());
                if has_incompatible {
                    chat_error
                        .push_str("\n可在管理后台「框架变更事件」中一键暂禁不兼容扩展后继续升级");
                } else {
                    chat_error.push_str("\n完整编译日志可在管理后台「框架变更事件」查看。");
                }
                chat.reporter
                    .send(format_failure_message(
                        "统一编译失败",
                        &chat_error,
                        recovery,
                    ))
                    .await;
            }
            return;
        }
        Err(error) => {
            let recovery = rollback.restore(&root).await;
            let detail = format_failure_message("构建任务异常退出", &error.to_string(), recovery);
            log(&detail);
            job.error = Some(detail.clone());
            let _ = phase(
                &directory,
                &mut job,
                "failed",
                "联合更新异常中断，已自动回滚",
            );
            if let Some(chat) = chat.as_ref() {
                chat.reporter.send(detail).await;
            }
            return;
        }
    };

    job.artifact = Some(artifact.clone());
    if let Err(error) = persist(&directory, &job) {
        let _ = source_build::rollback_candidate(&build_lock.target, &artifact);
        let recovery = rollback.restore(&root).await;
        let detail = format_failure_message("保存构建记录失败", &error, recovery);
        log(&detail);
        job.error = Some(detail.clone());
        let _ = phase(
            &directory,
            &mut job,
            "failed",
            "联合更新记录保存失败，已自动回滚",
        );
        if let Some(chat) = chat.as_ref() {
            chat.reporter.send(detail).await;
        }
        return;
    }

    let publication =
        match source_build::prepare_job_candidate(&root, &artifact, &job.id, &build_lock) {
            Ok(pub_info) => pub_info,
            Err(error) => {
                let _ = source_build::rollback_candidate(&build_lock.target, &artifact);
                let recovery = rollback.restore(&root).await;
                let detail =
                    format_failure_message("冻结发布产物失败", &format!("{error:#}"), recovery);
                log(&detail);
                job.error = Some(detail.clone());
                let _ = phase(
                    &directory,
                    &mut job,
                    "failed",
                    "联合更新发布准备失败，已自动回滚",
                );
                if let Some(chat) = chat.as_ref() {
                    chat.reporter.send(detail).await;
                }
                return;
            }
        };

    let new_framework_version = workspace_version(&root);
    let completed = format_update_completed(
        framework_update.as_ref(),
        new_framework_version.as_deref(),
        &extension_updates,
        &extensions,
    );
    for line in completed.lines() {
        log(line);
    }

    let restart_message = if isolate_extensions.is_empty() {
        "联合更新部署已完成，等待重启后生效；配置文件、密钥及业务数据保留".to_string()
    } else {
        let names: Vec<&str> = isolate_extensions.iter().map(|i| i.id.as_str()).collect();
        format!(
            "联合更新部署已完成（已暂禁不兼容扩展：{}，源码与数据均已保留），等待重启后生效",
            names.join("、")
        )
    };
    if let Err(error) = phase(&directory, &mut job, "awaiting_restart", &restart_message) {
        let detail = format!("更新任务状态失败：{error}");
        log(&detail);
        if let Some(chat) = chat.as_ref() {
            chat.reporter.send(detail).await;
        }
        return;
    }
    if let Err(error) = source_build::complete_job_candidate(&root, &publication, &build_lock) {
        let detail = format!("提交候选产物失败：{error:#}");
        log(&detail);
        job.error = Some(detail.clone());
        let _ = phase(&directory, &mut job, "failed", "联合更新发布提交失败");
        if let Some(chat) = chat.as_ref() {
            chat.reporter.send(format!("全部更新失败：{detail}")).await;
        }
        return;
    }

    supersede_updated_jobs(&directory, &extension_updates);
    if let Ok(earlier_jobs) = read_jobs(&directory) {
        for mut earlier in earlier_jobs {
            if earlier.id != job.id
                && earlier.phase == "awaiting_restart"
                && matches!(
                    earlier.operation.as_str(),
                    "update_all" | "framework_checkout"
                )
            {
                let _ = phase(
                    &directory,
                    &mut earlier,
                    "superseded",
                    "已由更新的联合更新任务替代",
                );
            }
        }
    }

    let Some(chat) = chat else {
        let _operation_guard = operation_guard;
        return;
    };

    if jobs::supervised() {
        let mut message = format!("{completed}\n正在重启 Nuono 使更新生效…");
        if let Some(target) = chat.restart_reply
            && let Err(error) = crate::restart_receipt::record(&state.db, target).await
        {
            tracing::warn!(%error, "保存全部更新后的重启完成通知失败");
            message.push_str("\n（提示：重启完成回执写入失败，重启后可能不会自动补发完成通知。）");
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), chat.reporter.send(message)).await;
        state
            .framework_control
            .request_restart("core command: update_all");
        // 与普通重启一致，在进程真正退出前持续持有维护锁，防止停机窗口插入新构建任务。
        let _operation_guard = operation_guard;
        let _build_lock = build_lock;
        std::future::pending::<()>().await;
    } else {
        let _operation_guard = operation_guard;
        chat.reporter
            .send(format!(
                "{completed}\n当前未启用进程托管，请在终端手动重启 Nuono 后生效。"
            ))
            .await;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/source_operations/update_all_tests.rs"]
mod tests;
