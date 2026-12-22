//! `nuono 全部更新` 服务端编排：统一检查 Nuono 框架与全部已安装扩展（插件与适配器）的远端更新，
//! 在单次互斥事务内拉取并校验源码、执行一次统一的 Cargo 构建与发布，并在托管模式下自动重启生效。
use super::{
    OperationContext, StorePlugin, git, is_valid_plugin_id, is_valid_repo_url, jobs, store_catalog,
};
use crate::operation_error::{OperationError as OpError, Result as OpResult};
use nuono_core::core_commands::{RestartReplyTarget, UpdateAllService, UpdateProgressReporter};
use nuono_tooling::recovery::{is_valid_commit, persist, phase, process_alive, read_jobs};
use nuono_tooling::source_build::{self, SourceKind};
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
) -> OpResult<jobs::StoreJob> {
    let now = chrono::Utc::now().to_rfc3339();
    let job = jobs::StoreJob {
        kind: SourceKind::Plugin,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: "nuono".into(),
        operation: "update_all".into(),
        phase: "queued".into(),
        message: if isolate_extensions.is_empty() {
            "正在检查 Nuono 框架与全部已安装扩展的更新".into()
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
        let job = create_update_all_job(&self.context, &[]).map_err(|error| error.to_string())?;
        let context = self.context.clone();
        tokio::spawn(async move {
            run_update_all_job(
                context,
                root,
                guard,
                job,
                Vec::new(),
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
    crate::backup::transfer::is_pending(data)
        || fs::symlink_metadata(data.join(crate::backup::RESTORE_MARKER)).is_ok()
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
    },
    LocalAhead {
        kind: SourceKind,
        id: String,
        ahead: usize,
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
        let (clean, _) = nuono_core::telemetry::sanitize_file_line(line);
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
    let (clean_fallback, _) = nuono_core::telemetry::sanitize_file_line(fallback);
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

/// 供 WebUI 提交的持久化事务性联合更新任务（同步拉取框架与全部已安装扩展源码，支持附带暂禁不兼容扩展）。
pub(crate) async fn submit_update_all(
    state: OperationContext,
    isolate_extensions: Vec<IsolateExtension>,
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

    let job = create_update_all_job(&state, &isolate_extensions)?;
    let response = job.clone();
    tokio::spawn(async move {
        run_update_all_job(state, root, guard, job, isolate_extensions, None).await;
    });
    Ok(response)
}

async fn run_update_all_job(
    state: OperationContext,
    root: PathBuf,
    operation_guard: OwnedMutexGuard<()>,
    mut job: jobs::StoreJob,
    isolate_extensions: Vec<IsolateExtension>,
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
    let extensions =
        check_installed_extensions(&root, &catalog_plugins, is_valid_repo_url, &network).await;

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
            env!("NUONO_BUILD_PROFILE"),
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

fn supersede_updated_jobs(directory: &Path, updated: &[ExtensionUpdate]) {
    if updated.is_empty() {
        return;
    }
    let Ok(records) = read_jobs(directory) else {
        return;
    };
    for mut record in records {
        if record.phase == "awaiting_restart"
            && updated
                .iter()
                .any(|item| item.kind == record.kind && item.id == record.plugin_id)
            && let Err(error) = phase(
                directory,
                &mut record,
                "superseded",
                "已通过全量更新并入最新构建版本",
            )
        {
            tracing::warn!(%error, job_id = %record.id, "标记旧扩展构建任务为已替代失败");
        }
    }
}

async fn check_framework_repo(
    root: &Path,
    allow_remote: fn(&str) -> bool,
    network: &source_build::SourceNetwork,
) -> FrameworkCheck {
    let version = workspace_version(root);
    let top = match git::run_git(root, &["rev-parse", "--show-toplevel"]).await {
        Ok(top) => top,
        Err(error) => {
            return FrameworkCheck::Skipped {
                commit: None,
                version,
                reason: format!("未检测到有效 Git 仓库（{error}）"),
            };
        }
    };
    let same_root = Path::new(top.trim())
        .canonicalize()
        .ok()
        .zip(root.canonicalize().ok())
        .is_some_and(|(actual, expected)| actual == expected);
    if !same_root {
        return FrameworkCheck::Skipped {
            commit: None,
            version,
            reason: "Nuono 目录不是独立的 Git 仓库根目录".into(),
        };
    }

    let local_head = match git::current_commit(root).await {
        Ok(commit) => commit,
        Err(error) => {
            return FrameworkCheck::Skipped {
                commit: None,
                version,
                reason: error,
            };
        }
    };

    match git::run_git(root, &["status", "--porcelain", "--untracked-files=no"]).await {
        Ok(status) if status.lines().any(|line| !line.trim().is_empty()) => {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason: "工作区存在未提交的本地修改".into(),
            };
        }
        Err(error) => {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason: format!("检查工作区状态失败（{error}）"),
            };
        }
        Ok(_) => {}
    }

    let (branch, remote, upstream_ref, was_detached) = if let Some(branch) =
        git::current_branch(root).await
    {
        let (remote, upstream_ref) =
            match resolve_branch_upstream(root, &branch, allow_remote).await {
                Ok(resolved) => resolved,
                Err(reason) => {
                    return FrameworkCheck::Skipped {
                        commit: Some(local_head),
                        version,
                        reason,
                    };
                }
            };
        (branch, remote, upstream_ref, false)
    } else {
        if let Err(reason) = remote_url(root, "origin", allow_remote).await {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason,
            };
        }
        if let Err(error) = git::run_git_with_network(
            root,
            &["fetch", "--tags", "--no-recurse-submodules", "origin"],
            network,
        )
        .await
        {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason: format!("拉取远端更新失败（{error}）"),
            };
        }
        let Some((branch, upstream_ref)) = git::resolve_default_origin_branch(root).await else {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason: "当前处于游离提交且无法识别远端默认分支".into(),
            };
        };
        (branch, "origin".to_string(), upstream_ref, true)
    };

    if !was_detached
        && let Err(error) = git::run_git_with_network(
            root,
            &["fetch", "--tags", "--no-recurse-submodules", &remote],
            network,
        )
        .await
    {
        return FrameworkCheck::Skipped {
            commit: Some(local_head),
            version,
            reason: format!("拉取远端更新失败（{error}）"),
        };
    }

    let remote_head = match resolve_commit_ref(root, &upstream_ref).await {
        Ok(commit) => commit,
        Err(reason) => {
            return FrameworkCheck::Skipped {
                commit: Some(local_head),
                version,
                reason,
            };
        }
    };

    match ahead_behind(root, &local_head, &remote_head).await {
        Ok((0, 0)) => FrameworkCheck::UpToDate {
            commit: local_head,
            version,
        },
        Ok((0, behind)) => FrameworkCheck::UpdateAvailable(FrameworkUpdate {
            branch,
            from: local_head,
            to: remote_head,
            behind,
            from_version: version,
            was_detached,
        }),
        Ok((ahead, 0)) => FrameworkCheck::LocalAhead {
            commit: local_head,
            version,
            ahead,
        },
        Ok((ahead, behind)) => FrameworkCheck::Skipped {
            commit: Some(local_head),
            version,
            reason: format!(
                "本地分支与远端分叉（领先 {ahead} / 落后 {behind} 个提交），请手动合并"
            ),
        },
        Err(error) => FrameworkCheck::Skipped {
            commit: Some(local_head),
            version,
            reason: format!("比较提交历史失败（{error}）"),
        },
    }
}

async fn check_installed_extensions(
    root: &Path,
    catalog: &[StorePlugin],
    allow_remote: fn(&str) -> bool,
    network: &source_build::SourceNetwork,
) -> Vec<ExtensionCheck> {
    let mut targets = Vec::new();
    for kind in [SourceKind::Plugin, SourceKind::Adapter] {
        let dir = root.join(kind.directory());
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if is_valid_plugin_id(&id) && path.join("Cargo.toml").is_file() {
                targets.push((kind, id, path));
            }
        }
    }
    targets.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));

    let mut checks = Vec::with_capacity(targets.len());
    for (kind, id, target) in targets {
        let store_entry = catalog
            .iter()
            .find(|item| item.kind == kind && item.id == id && !item.repo_url.is_empty());
        checks.push(
            check_extension_repo(kind, &id, &target, store_entry, allow_remote, network).await,
        );
    }
    checks
}

async fn check_extension_repo(
    kind: SourceKind,
    id: &str,
    target: &Path,
    store_entry: Option<&StorePlugin>,
    allow_remote: fn(&str) -> bool,
    network: &source_build::SourceNetwork,
) -> ExtensionCheck {
    let skip = |reason: String| ExtensionCheck::Skipped {
        kind,
        id: id.to_string(),
        reason,
    };

    if let Err(error) = git::independent_repository(target).await {
        return skip(error);
    }
    match git::source_dirty(target).await {
        Ok(true) => return skip("有未提交的本地修改".into()),
        Err(error) => return skip(format!("检查工作区状态失败（{error}）")),
        Ok(false) => {}
    }
    let current = match git::current_commit(target).await {
        Ok(commit) => commit,
        Err(error) => return skip(error),
    };
    let origin = match remote_url(target, "origin", allow_remote).await {
        Ok(url) => url,
        Err(reason) => return skip(reason),
    };
    let from_version = package_version(target);
    let previous_branch = git::run_git(target, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    // 商店已收录并锁定版本的扩展始终遵守商店策略，防止绕过商店固定 commit。
    if let Some(store) = store_entry {
        if origin != store.repo_url && !super::same_store_repo(&origin, &store.repo_url) {
            return skip("仓库地址与商店发布记录不一致".into());
        }
        if let Some(pinned) = store.pinned_commit.as_deref() {
            if !is_valid_commit(pinned) {
                return skip("商店清单中的目标版本无效".into());
            }
            if current.eq_ignore_ascii_case(pinned) {
                return ExtensionCheck::UpToDate {
                    kind,
                    id: id.to_string(),
                };
            }
            if let Err(error) = git::run_git_with_network(
                target,
                &["fetch", "--tags", "--no-recurse-submodules", "origin"],
                network,
            )
            .await
            {
                return skip(format!("拉取远端更新失败（{error}）"));
            }
            if let Err(error) = git::verify_commit(target, pinned).await {
                return skip(error);
            }
            match ahead_behind(target, &current, pinned).await {
                Ok((0, 0)) => {
                    return ExtensionCheck::UpToDate {
                        kind,
                        id: id.to_string(),
                    };
                }
                Ok((0, _)) => {
                    return ExtensionCheck::UpdateAvailable(ExtensionUpdate {
                        kind,
                        id: id.to_string(),
                        target: target.to_path_buf(),
                        from: current,
                        to: pinned.to_ascii_lowercase(),
                        from_version,
                        previous_branch,
                        mode: ExtensionCheckoutMode::Detach,
                    });
                }
                Ok((ahead, 0)) => {
                    return ExtensionCheck::LocalAhead {
                        kind,
                        id: id.to_string(),
                        ahead,
                    };
                }
                Ok((ahead, behind)) => {
                    return skip(format!(
                        "本地提交与商店固定版本分叉（领先 {ahead} / 落后 {behind} 个提交），已跳过以避免自动回退"
                    ));
                }
                Err(error) => {
                    return skip(format!("比较商店固定版本提交历史失败（{error}）"));
                }
            }
        }
    }

    // 未由商店固定版本的 Git 链接扩展：按当前分支上游或 `origin/HEAD` 安全快进检查。
    if let Err(error) = git::run_git_with_network(
        target,
        &["fetch", "--tags", "--no-recurse-submodules", "origin"],
        network,
    )
    .await
    {
        return skip(format!("拉取远端更新失败（{error}）"));
    }

    let (remote_head, mode) = if let Some(branch) = previous_branch.clone() {
        let upstream_ref = match resolve_branch_upstream(target, &branch, allow_remote).await {
            Ok((_, reference)) => reference,
            Err(reason) => return skip(reason),
        };
        let commit = match resolve_commit_ref(target, &upstream_ref).await {
            Ok(commit) => commit,
            Err(reason) => return skip(reason),
        };
        (commit, ExtensionCheckoutMode::FastForwardBranch(branch))
    } else {
        let commit = match resolve_default_origin_commit(target).await {
            Ok(commit) => commit,
            Err(reason) => return skip(reason),
        };
        (commit, ExtensionCheckoutMode::Detach)
    };

    match ahead_behind(target, &current, &remote_head).await {
        Ok((0, 0)) => ExtensionCheck::UpToDate {
            kind,
            id: id.to_string(),
        },
        Ok((0, _)) => ExtensionCheck::UpdateAvailable(ExtensionUpdate {
            kind,
            id: id.to_string(),
            target: target.to_path_buf(),
            from: current,
            to: remote_head,
            from_version,
            previous_branch,
            mode,
        }),
        Ok((ahead, 0)) => ExtensionCheck::LocalAhead {
            kind,
            id: id.to_string(),
            ahead,
        },
        Ok((ahead, behind)) => skip(format!(
            "本地提交与远端分叉（领先 {ahead} / 落后 {behind} 个提交），请手动处理"
        )),
        Err(error) => skip(format!("比较提交历史失败（{error}）")),
    }
}

async fn apply_source_updates(
    root: &Path,
    framework: Option<&FrameworkUpdate>,
    extensions: &[ExtensionUpdate],
    isolate_extensions: &[IsolateExtension],
    rollback: &mut RollbackPlan,
) -> Result<(), String> {
    if let Some(update) = framework {
        let detached_branch_restore = if update.was_detached {
            let previous_tip = resolve_commit_ref(root, &format!("refs/heads/{}", update.branch))
                .await
                .ok();
            Some((update.branch.clone(), previous_tip))
        } else {
            None
        };
        rollback.framework = Some(FrameworkRollback {
            previous_commit: update.from.clone(),
            target_commit: update.to.clone(),
            was_detached: update.was_detached,
            detached_branch_restore,
        });
        if update.was_detached {
            // 更新前若处于游离 HEAD，快进升级时直接切回跟踪分支以自愈仓库状态。
            git::run_git(root, &["checkout", "-B", &update.branch, &update.to]).await?;
        } else {
            git::run_git(root, &["merge", "--ff-only", &update.to]).await?;
        }
        let actual = git::current_commit(root).await?;
        if !actual.eq_ignore_ascii_case(&update.to) {
            return Err("Nuono 框架更新后 HEAD 与目标版本不一致".into());
        }
    }

    for update in extensions {
        let previous_pin = fs::read(update.target.join(".nuono-pin")).ok();
        let previous_disabled = fs::read(update.target.join(source_build::DISABLED_MARKER)).ok();
        rollback.extensions.push(ExtensionRollback {
            target: update.target.clone(),
            previous_commit: update.from.clone(),
            target_commit: update.to.clone(),
            previous_branch: update.previous_branch.clone(),
            previous_pin,
            previous_disabled,
        });
        match &update.mode {
            ExtensionCheckoutMode::Detach => {
                git::run_git(&update.target, &["checkout", "--detach", &update.to]).await?;
            }
            ExtensionCheckoutMode::FastForwardBranch(_) => {
                git::run_git(&update.target, &["merge", "--ff-only", &update.to]).await?;
            }
        }
        let actual = git::current_commit(&update.target).await?;
        if !actual.eq_ignore_ascii_case(&update.to) {
            return Err(format!("扩展 {} 切换后 HEAD 与目标版本不一致", update.id));
        }
        validate_extension_manifest(update.kind, &update.target)
            .map_err(|error| format!("扩展 {} 清单校验失败: {error}", update.id))?;
        fs::write(update.target.join(".nuono-pin"), format!("{}\n", update.to))
            .map_err(|error| format!("写入扩展 {} 的 .nuono-pin 失败: {error}", update.id))?;
        // 扩展已拉取到新版本且不在本次隔离名单内时，自动尝试解除旧暂禁状态。
        let will_isolate = isolate_extensions
            .iter()
            .any(|item| item.kind == update.kind && item.id == update.id);
        if !will_isolate {
            source_build::enable_source(&update.target)
                .map_err(|error| format!("解除扩展 {} 暂禁标记失败: {error}", update.id))?;
        }
    }

    for iso in isolate_extensions {
        let target = root.join(iso.kind.directory()).join(&iso.id);
        let previous_disabled = fs::read(target.join(source_build::DISABLED_MARKER)).ok();
        rollback.isolated.push(DisabledRollback {
            target: target.clone(),
            previous_disabled,
        });
        let reason = if iso.reason.trim().is_empty() {
            "升级时因与当前框架不兼容被暂时跳过编译".to_string()
        } else {
            iso.reason.clone()
        };
        source_build::disable_source(&target, &reason)
            .map_err(|error| format!("写入扩展 {} 暂禁标记失败: {error}", iso.id))?;
    }

    Ok(())
}

fn validate_extension_manifest(kind: SourceKind, target: &Path) -> Result<(), String> {
    let manifest: toml::Value = toml::from_str(
        &fs::read_to_string(target.join("Cargo.toml")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if source_build::manifest_kind(&manifest).map_err(|error| error.to_string())? != kind {
        return Err("扩展声明的类型与安装目录不一致".into());
    }
    match kind {
        SourceKind::Plugin => nuono_tooling::plugin_dev::validate_manifest(&manifest),
        SourceKind::Adapter => source_build::validate_adapter_manifest(&manifest),
    }
    .map_err(|error| error.to_string())
}

async fn resolve_branch_upstream(
    repo: &Path,
    branch: &str,
    allow_remote: fn(&str) -> bool,
) -> Result<(String, String), String> {
    if let Ok(upstream) = git::run_git(
        repo,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .await
    {
        let upstream = upstream.trim();
        if let Some((remote, _)) = upstream.split_once('/')
            && !remote.is_empty()
        {
            remote_url(repo, remote, allow_remote).await?;
            return Ok((remote.to_string(), format!("refs/remotes/{upstream}")));
        }
    }
    remote_url(repo, "origin", allow_remote).await?;
    Ok((
        "origin".to_string(),
        format!("refs/remotes/origin/{branch}"),
    ))
}

async fn remote_url(
    repo: &Path,
    remote: &str,
    allow_remote: fn(&str) -> bool,
) -> Result<String, String> {
    let url = git::run_git(repo, &["remote", "get-url", remote])
        .await
        .map_err(|_| format!("未配置有效的 Git 远端 {remote}"))?
        .trim()
        .to_string();
    if !allow_remote(&url) {
        return Err(format!(
            "Git 远端 {remote} 地址无效，请使用无密码的 HTTPS 或 SSH Git 地址"
        ));
    }
    Ok(url)
}

async fn resolve_commit_ref(repo: &Path, reference: &str) -> Result<String, String> {
    let commit = git::run_git(
        repo,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
    .await
    .map_err(|_| format!("未找到远端追踪引用 {reference}"))?
    .trim()
    .to_ascii_lowercase();
    if !is_valid_commit(&commit) {
        return Err(format!("远端引用 {reference} 指向的提交无效"));
    }
    Ok(commit)
}

async fn resolve_default_origin_commit(repo: &Path) -> Result<String, String> {
    for candidate in [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ] {
        if let Ok(commit) = resolve_commit_ref(repo, candidate).await {
            return Ok(commit);
        }
    }
    Err("无法确定远端默认分支（请先配置 origin/HEAD）".into())
}

async fn ahead_behind(repo: &Path, local: &str, remote: &str) -> Result<(usize, usize), String> {
    let output = git::run_git(
        repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{local}...{remote}"),
        ],
    )
    .await?;
    let mut parts = output.split_whitespace();
    let ahead = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or("无法解析提交差异计数")?;
    let behind = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or("无法解析提交差异计数")?;
    Ok((ahead, behind))
}

fn workspace_version(root: &Path) -> Option<String> {
    let content = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let value: toml::Value = toml::from_str(&content).ok()?;
    value
        .get("workspace")?
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_string)
}

fn package_version(target: &Path) -> Option<String> {
    let content = fs::read_to_string(target.join("Cargo.toml")).ok()?;
    let value: toml::Value = toml::from_str(&content).ok()?;
    value
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_string)
}

fn short_sha(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Plugin => "插件",
        SourceKind::Adapter => "适配器",
    }
}

fn format_version_commit(version: Option<&str>, commit: Option<&str>) -> String {
    match (version, commit) {
        (Some(version), Some(commit)) => format!("v{version} · {}", short_sha(commit)),
        (Some(version), None) => format!("v{version}"),
        (None, Some(commit)) => short_sha(commit).to_string(),
        (None, None) => "未知版本".to_string(),
    }
}

fn format_up_to_date_summary(
    framework: &FrameworkCheck,
    extensions: &[ExtensionCheck],
    catalog_warning: Option<&str>,
) -> String {
    let mut lines = vec!["检查完成，当前没有需要应用的更新：".to_string()];
    match framework {
        FrameworkCheck::UpToDate { commit, version } => lines.push(format!(
            "- Nuono 框架：已是最新（{}）",
            format_version_commit(version.as_deref(), Some(commit))
        )),
        FrameworkCheck::LocalAhead {
            commit,
            version,
            ahead,
        } => lines.push(format!(
            "- Nuono 框架：本地分支领先远端 {ahead} 个提交（{}），无需拉取",
            format_version_commit(version.as_deref(), Some(commit))
        )),
        FrameworkCheck::Skipped {
            commit,
            version,
            reason,
        } => lines.push(format!(
            "- Nuono 框架（{}）：已跳过（{reason}）",
            format_version_commit(version.as_deref(), commit.as_deref())
        )),
        FrameworkCheck::UpdateAvailable(_) => {}
    }

    if extensions.is_empty() {
        lines.push("- 已安装扩展：当前未安装源码插件或适配器".into());
    } else {
        let up_to_date = extensions
            .iter()
            .filter(|item| matches!(item, ExtensionCheck::UpToDate { .. }))
            .count();
        let ahead = extensions
            .iter()
            .filter(|item| matches!(item, ExtensionCheck::LocalAhead { .. }))
            .count();
        let skipped = extensions
            .iter()
            .filter(|item| matches!(item, ExtensionCheck::Skipped { .. }))
            .count();
        lines.push(format!(
            "- 已安装扩展：共 {} 个（{up_to_date} 个最新，{ahead} 个本地领先，{skipped} 个跳过）",
            extensions.len()
        ));
        append_skipped_extensions(&mut lines, extensions);
    }

    if let Some(warning) = catalog_warning {
        lines.push(format!("提示：{warning}"));
    }
    lines.join("\n")
}

fn format_update_started(
    framework: Option<&FrameworkUpdate>,
    extensions: &[ExtensionUpdate],
    all_extensions: &[ExtensionCheck],
    catalog_warning: Option<&str>,
) -> String {
    let mut lines =
        vec!["检测到更新，开始拉取源码并统一编译（期间当前服务继续运行）：".to_string()];
    if let Some(update) = framework {
        lines.push(format!(
            "- Nuono 框架（{}）：{} → {}（{} 个新提交）",
            update.branch,
            short_sha(&update.from),
            short_sha(&update.to),
            update.behind
        ));
    }
    for update in extensions {
        lines.push(format!(
            "- {} {}：{} → {}",
            kind_label(update.kind),
            update.id,
            short_sha(&update.from),
            short_sha(&update.to)
        ));
    }
    append_skipped_extensions(&mut lines, all_extensions);
    if let Some(warning) = catalog_warning {
        lines.push(format!("提示：{warning}"));
    }
    lines.join("\n")
}

fn format_update_completed(
    framework: Option<&FrameworkUpdate>,
    new_framework_version: Option<&str>,
    extensions: &[ExtensionUpdate],
    all_extensions: &[ExtensionCheck],
) -> String {
    let mut lines = vec!["全部更新与编译完成：".to_string()];
    if let Some(update) = framework {
        let before = format_version_commit(update.from_version.as_deref(), Some(&update.from));
        let after = format_version_commit(new_framework_version, Some(&update.to));
        lines.push(format!("- Nuono 框架：{before} → {after}"));
    }
    for update in extensions {
        let after_version = package_version(&update.target);
        let before = format_version_commit(update.from_version.as_deref(), Some(&update.from));
        let after = format_version_commit(after_version.as_deref(), Some(&update.to));
        lines.push(format!(
            "- {} {}：{before} → {after}",
            kind_label(update.kind),
            update.id
        ));
    }
    append_skipped_extensions(&mut lines, all_extensions);
    lines.join("\n")
}

fn append_skipped_extensions(lines: &mut Vec<String>, extensions: &[ExtensionCheck]) {
    for item in extensions {
        if let ExtensionCheck::Skipped { kind, id, reason } = item {
            lines.push(format!("- 跳过 {} {}：{reason}", kind_label(*kind), id));
        }
    }
}

fn format_failure_message(stage: &str, error: &str, rollback: Result<(), String>) -> String {
    let suffix = match rollback {
        Ok(()) => "已自动回滚本次源码变更，原有运行程序和可用源码未受影响。".to_string(),
        Err(rollback_error) => {
            format!("回滚源码时出现异常（{rollback_error}），请在终端核对源码目录。")
        }
    };
    format!("全部更新失败（{stage}）：{error}\n{suffix}")
}

#[cfg(test)]
#[path = "../../tests/unit/source_operations/update_all_tests.rs"]
mod tests;
