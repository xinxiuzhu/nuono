//! 源码操作任务的提交入口（框架切换、插件/适配器安装与更新、链接安装与恢复启用）。

use super::{
    StoreJob, directory,
    executor::{ensure_clean_source, recover_source_locked, run_job},
    log_output, reconcile_locked, source_root, tool_exists,
};
use crate::source_operations::{
    InstallCandidate, OperationContext, find_installed_conflict, find_published_store_plugin,
    find_published_store_plugin_by_repo, find_store_plugin, git, is_valid_plugin_id,
    is_valid_repo_url, same_store_repo, scan_installed_sources,
};
use nuono_backup::operation_error::{OperationError as OpError, Result as OpResult};
use nuono_tooling::recovery::{persist, phase, process_alive, read_jobs};
use nuono_tooling::source_build::{self, SourceKind};
use std::{fs, path::PathBuf, sync::Arc};

pub(crate) async fn submit_checkout(
    state: OperationContext,
    id: String,
    commit: String,
    expected: String,
) -> OpResult<StoreJob> {
    submit(state, id, "update", None, Some(commit), Some(expected)).await
}

/// 提交 Nuono 框架源码 Git 版本切换与统一构建任务（复用持久化任务账本与失败自动回滚）。
pub(crate) async fn submit_framework_checkout(
    state: OperationContext,
    commit: String,
    expected: String,
) -> OpResult<StoreJob> {
    submit_framework_checkout_with_isolations(state, commit, expected, Vec::new()).await
}

pub(crate) async fn submit_framework_checkout_with_isolations(
    state: OperationContext,
    commit: String,
    expected: String,
    isolate_extensions: Vec<crate::source_operations::update_all::IsolateExtension>,
) -> OpResult<StoreJob> {
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能切换框架源码",
        ));
    }
    let root = source_root()?;
    if !tool_exists("cargo") || !tool_exists("git") {
        return Err(OpError::conflict("缺少 Cargo 或 Git，无法切换框架版本"));
    }
    let Ok(guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "已有构建或缓存维护正在运行，请在任务列表查看进度",
        ));
    };
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能切换框架源码",
        ));
    }
    reconcile_locked(&state).await?;
    if read_jobs(&directory(&state))?
        .iter()
        .any(|job| job.active() && process_alive(job.owner_pid))
    {
        return Err(OpError::conflict("已有源码任务仍在运行，请等待该任务结束"));
    }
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
    let validation = async {
        git::independent_repository(&root).await?;
        if git::framework_dirty(&root).await? {
            return Err("Nuono 框架源码有未提交的本地修改，请先提交或清理后再切换版本".to_string());
        }
        git::expected_head(&root, &expected).await?;
        git::verify_commit(&root, &commit).await?;
        Ok::<(), String>(())
    }
    .await;
    validation.map_err(OpError::conflict)?;

    let now = chrono::Utc::now().to_rfc3339();
    let job = StoreJob {
        kind: SourceKind::Plugin,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: "nuono".into(),
        operation: "framework_checkout".into(),
        phase: "queued".into(),
        message: "已创建 Nuono 框架版本切换任务，准备校验工作区".into(),
        error: None,
        created_at: now.clone(),
        updated_at: now,
        repo_url: None,
        previous_commit: None,
        previous_branch: None,
        target_commit: Some(commit.to_ascii_lowercase()),
        expected_source_commit: Some(expected.to_ascii_lowercase()),
        source_switched: Some(false),
        staged_name: None,
        runtime_name: None,
        previously_enabled: false,
        purge_config: false,
        purge_data: false,
        follow_upstream: false,
        expected: None,
        artifact: None,
        failed_extensions: Vec::new(),
        owner_pid: std::process::id(),
        log: String::new(),
        last_log_line: None,
    };
    persist(&directory(&state), &job)?;
    let response = job.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let mut job = job;
        let lock_root = root.clone();
        let build_lock =
            match tokio::task::spawn_blocking(move || source_build::application_lock(&lock_root))
                .await
            {
                Ok(Ok(lock)) => Arc::new(lock),
                Ok(Err(error)) => {
                    job.error = Some(format!("无法获取构建锁: {error:#}"));
                    let _ = phase(
                        &directory(&state),
                        &mut job,
                        "failed",
                        "无法开始框架版本切换，请稍后重试",
                    );
                    return;
                }
                Err(error) => {
                    job.error = Some(format!("无法获取构建锁: {error}"));
                    let _ = phase(
                        &directory(&state),
                        &mut job,
                        "failed",
                        "无法开始框架版本切换，请稍后重试",
                    );
                    return;
                }
            };
        let mut saved_disabled: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        for iso in &isolate_extensions {
            let target = root.join(iso.kind.directory()).join(&iso.id);
            let marker = target.join(source_build::DISABLED_MARKER);
            saved_disabled.push((
                marker,
                fs::read(target.join(source_build::DISABLED_MARKER)).ok(),
            ));
            if let Err(error) = source_build::disable_source(&target, &iso.reason) {
                for (path, prev) in saved_disabled.into_iter().rev() {
                    match prev {
                        Some(bytes) => {
                            let _ = fs::write(path, bytes);
                        }
                        None if path.exists() => {
                            let _ = fs::remove_file(path);
                        }
                        None => {}
                    }
                }
                job.error = Some(format!("写入扩展暂禁标记失败：{error}"));
                let _ = phase(&directory(&state), &mut job, "failed", "无法暂禁不兼容扩展");
                return;
            }
        }
        let result = run_job(&state, &root, &mut job, build_lock.clone(), true).await;
        if let Err(error) = result {
            for (path, prev) in saved_disabled.into_iter().rev() {
                match prev {
                    Some(bytes) => {
                        let _ = fs::write(path, bytes);
                    }
                    None if path.exists() => {
                        let _ = fs::remove_file(path);
                    }
                    None => {}
                }
            }
            let recovery = recover_source_locked(&root, &job, &build_lock).await;
            let error = match recovery {
                Ok(()) => format!("{error}；原有运行程序和框架源码已保留"),
                Err(recovery) => {
                    format!("{error}；恢复框架源码失败: {recovery}，请在终端检查仓库状态")
                }
            };
            let (error, _) = nuono_telemetry::sanitize_file_line(&error);
            job.error = Some(error.clone());
            log_output(directory(&state), job.id.clone())(&error);
            let msg = if job.failed_extensions.is_empty() {
                "框架版本切换失败，请查看日志；修复后可重试"
            } else {
                "检测到不兼容扩展导致切换失败，已恢复原版本；可一键暂禁不兼容扩展后继续切换"
            };
            let _ = phase(&directory(&state), &mut job, "failed", msg);
        }
    });
    Ok(response)
}

/// 解除不兼容扩展的暂禁编译标记，并触发统一构建以恢复运行。
pub(crate) async fn submit_enable(state: OperationContext, id: String) -> OpResult<StoreJob> {
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能变更插件状态",
        ));
    }
    let (kind, id) = crate::source_operations::parse_source_key(&id).map_err(OpError::invalid)?;
    if !is_valid_plugin_id(&id) {
        return Err(OpError::invalid("插件编号无效"));
    }
    let root = source_root()?;
    if !tool_exists("cargo") || !tool_exists("git") {
        return Err(OpError::conflict("缺少 Cargo 或 Git，无法恢复扩展编译"));
    }
    let Ok(guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "已有构建或缓存维护正在运行，请在任务列表查看进度",
        ));
    };
    reconcile_locked(&state).await?;
    if read_jobs(&directory(&state))?
        .iter()
        .any(|job| job.active() && process_alive(job.owner_pid))
    {
        return Err(OpError::conflict("已有源码任务仍在运行，请等待该任务结束"));
    }
    let target = root.join(kind.directory()).join(&id);
    if !target.join("Cargo.toml").is_file() {
        return Err(OpError::missing("找不到该扩展的源码目录"));
    }
    if !source_build::is_source_disabled(&target) {
        return Err(OpError::conflict("该扩展当前未处于暂禁编译状态"));
    }
    let now = chrono::Utc::now().to_rfc3339();
    let job = StoreJob {
        kind,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: id,
        operation: "enable".into(),
        phase: "queued".into(),
        message: "正在恢复扩展参与编译并重新构建".into(),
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
        follow_upstream: false,
        expected: None,
        artifact: None,
        failed_extensions: Vec::new(),
        owner_pid: std::process::id(),
        log: String::new(),
        last_log_line: None,
    };
    persist(&directory(&state), &job)?;
    let response = job.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let mut job = job;
        let lock_root = root.clone();
        let build_lock =
            match tokio::task::spawn_blocking(move || source_build::application_lock(&lock_root))
                .await
            {
                Ok(Ok(lock)) => Arc::new(lock),
                Ok(Err(error)) => {
                    job.error = Some(format!("无法获取构建锁: {error:#}"));
                    let _ = phase(&directory(&state), &mut job, "failed", "无法恢复扩展编译");
                    return;
                }
                Err(error) => {
                    job.error = Some(format!("无法获取构建锁: {error}"));
                    let _ = phase(&directory(&state), &mut job, "failed", "无法恢复扩展编译");
                    return;
                }
            };
        let target = root.join(job.kind.directory()).join(&job.plugin_id);
        let marker = target.join(source_build::DISABLED_MARKER);
        let previous_marker = fs::read(&marker).ok();
        if let Err(error) = source_build::enable_source(&target) {
            job.error = Some(format!("移除暂禁标记失败：{error}"));
            let _ = phase(
                &directory(&state),
                &mut job,
                "failed",
                "无法移除扩展暂禁标记",
            );
            return;
        }
        let result = run_job(&state, &root, &mut job, build_lock.clone(), true).await;
        if let Err(error) = result {
            if let Some(bytes) = previous_marker {
                let _ = fs::write(&marker, bytes);
            }
            let _ = recover_source_locked(&root, &job, &build_lock).await;
            let (error, _) = nuono_telemetry::sanitize_file_line(&error);
            job.error = Some(format!("{error}；已保持该扩展的暂禁编译状态"));
            log_output(directory(&state), job.id.clone())(&error);
            let _ = phase(
                &directory(&state),
                &mut job,
                "failed",
                "扩展仍与当前框架不兼容，已保持暂禁状态",
            );
        }
    });
    Ok(response)
}

/// 解析 Git 链接安装使用的扩展 ID：用户显式填写时校验并沿用该 ID，留空则由仓库地址自动推导。
pub(super) fn resolve_link_install_id(
    repo_url: &str,
    requested_id: Option<&str>,
) -> Result<String, String> {
    if let Some(custom) = requested_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !is_valid_plugin_id(custom) {
            return Err("扩展 ID 只能包含字母、数字、连字符和下划线，且不能使用保留名称".into());
        }
        return Ok(custom.to_string());
    }
    crate::source_operations::link_install_id(repo_url)
}

pub(crate) async fn submit_link_install(
    state: OperationContext,
    repo_url: String,
    requested_id: Option<String>,
) -> OpResult<StoreJob> {
    let repo_url = repo_url.trim().to_string();
    if !is_valid_repo_url(&repo_url) {
        return Err(OpError::invalid(
            "仓库地址无效，请使用无密码的 HTTPS 或 SSH Git 地址",
        ));
    }
    let custom_id = requested_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (id, explicit_id) = if let Some(custom) = custom_id {
        if !is_valid_plugin_id(custom) {
            return Err(OpError::invalid(
                "扩展 ID 只能包含字母、数字、连字符和下划线，且不能使用保留名称",
            ));
        }
        (custom.to_string(), true)
    } else {
        let config = state.config.snapshot().await;
        if let Some(store_plugin) =
            find_published_store_plugin_by_repo(&repo_url, &config.plugin_store).await
        {
            if !same_store_repo(&repo_url, &store_plugin.repo_url) {
                return Err(OpError::conflict("商店安装不允许覆盖清单中的仓库地址"));
            }
            (
                crate::source_operations::source_key(store_plugin.kind, &store_plugin.id),
                false,
            )
        } else {
            let derived = resolve_link_install_id(&repo_url, None).map_err(OpError::invalid)?;
            (derived, false)
        }
    };
    submit_with_id_mode(
        state,
        id,
        "install",
        Some(repo_url),
        None,
        None,
        explicit_id,
        false,
        false,
        false,
    )
    .await
}

/// 提交源码扩展卸载任务，并记录重启生效后是否同步清理配置或业务数据。
pub(crate) async fn submit_uninstall(
    state: OperationContext,
    id: String,
    purge_config: bool,
    purge_data: bool,
) -> OpResult<StoreJob> {
    submit_with_id_mode(
        state,
        id,
        "uninstall",
        None,
        None,
        None,
        true,
        purge_config,
        purge_data,
        false,
    )
    .await
}

/// 提交单个扩展的在线更新任务，支持显式跳过商店固定版本直接追踪仓库最新提交。
pub(crate) async fn submit_update(
    state: OperationContext,
    id: String,
    follow_upstream: bool,
) -> OpResult<StoreJob> {
    submit_with_id_mode(
        state,
        id,
        "update",
        None,
        None,
        None,
        true,
        false,
        false,
        follow_upstream,
    )
    .await
}

pub(crate) async fn submit(
    state: OperationContext,
    id: String,
    operation: &str,
    repo_url: Option<String>,
    target_commit: Option<String>,
    expected_source_commit: Option<String>,
) -> OpResult<StoreJob> {
    submit_with_id_mode(
        state,
        id,
        operation,
        repo_url,
        target_commit,
        expected_source_commit,
        true,
        false,
        false,
        false,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "内部统一提交入口透传任务类型、目标提交与卸载清理选项"
)]
async fn submit_with_id_mode(
    state: OperationContext,
    id: String,
    operation: &str,
    repo_url: Option<String>,
    target_commit: Option<String>,
    expected_source_commit: Option<String>,
    explicit_id: bool,
    purge_config: bool,
    purge_data: bool,
    follow_upstream: bool,
) -> OpResult<StoreJob> {
    let (kind, id) = crate::source_operations::parse_source_key(&id).map_err(OpError::invalid)?;
    if !is_valid_plugin_id(&id) {
        return Err(OpError::invalid(
            "扩展 ID 只能包含字母、数字、连字符和下划线，且不能使用保留名称",
        ));
    }
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能变更插件源码",
        ));
    }
    let root = match source_root() {
        Ok(root) => root,
        Err(e) => return Err(e),
    };
    if !tool_exists("cargo") || !tool_exists("git") {
        return Err(OpError::conflict("缺少 Cargo 或 Git，无法执行源码插件操作"));
    }
    if repo_url.as_ref().is_some_and(|url| !is_valid_repo_url(url)) {
        return Err(OpError::invalid(
            "仓库地址无效，请使用无密码的 HTTPS 或 SSH Git 地址",
        ));
    }
    let Ok(guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "已有插件构建或缓存维护正在运行，请在任务列表查看进度",
        ));
    };
    // 与恢复安排持有同一把操作锁后重新核对，避免等待锁期间出现新恢复标记。
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict(
            "已有数据恢复安排，完成恢复前不能变更插件源码",
        ));
    }
    reconcile_locked(&state).await?;
    if read_jobs(&directory(&state))?
        .iter()
        .any(|job| job.active() && process_alive(job.owner_pid))
    {
        return Err(OpError::conflict("已有插件任务仍在运行，请等待该任务结束"));
    }
    let target = root.join(kind.directory()).join(&id);
    if operation == "install" {
        let scan_root = root.clone();
        let installed = tokio::task::spawn_blocking(move || scan_installed_sources(&scan_root))
            .await
            .map_err(|error| OpError::from(error.to_string()))?;
        if repo_url.is_none() {
            let config = state.config.snapshot().await;
            let store_repo = find_published_store_plugin(kind, &id, None, &config.plugin_store)
                .await
                .ok()
                .flatten()
                .map(|plugin| plugin.repo_url);
            if let Some(conflict) = find_installed_conflict(
                &installed,
                &InstallCandidate {
                    kind: Some(kind),
                    id: Some(&id),
                    repo_url: store_repo.as_deref(),
                    package: None,
                    declared_id: None,
                },
            ) {
                return Err(OpError::conflict(conflict));
            }
            if target.exists() {
                return Err(OpError::conflict("扩展目录已存在；已安装的扩展请使用更新"));
            }
        } else if let Some(conflict) = find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: None,
                id: None,
                repo_url: repo_url.as_deref(),
                package: None,
                declared_id: None,
            },
        ) {
            return Err(OpError::conflict(conflict));
        }
    }
    if operation != "install" && !target.join("Cargo.toml").is_file() {
        return Err(OpError::missing(
            "插件源码未安装；如果是导出程序内置的插件，请在构建机器调整后重新导出",
        ));
    }
    if operation != "install"
        && let Err(e) = ensure_clean_source(&target).await
    {
        return Err(OpError::conflict(e));
    }
    if let Some(commit) = &target_commit {
        let validation = async {
            let expected = expected_source_commit
                .as_deref()
                .ok_or("缺少当前源码版本，请刷新后重试")?;
            git::expected_head(&target, expected).await?;
            git::verify_commit(&target, commit).await?;
            let repo = git::origin(&target).await?;
            let config = state.config.snapshot().await;
            let plugin = find_store_plugin(
                &crate::source_operations::source_key(kind, &id),
                &config.plugin_store,
            )
            .await?;
            git::target_policy(plugin.as_ref(), &repo, commit)?;
            Ok::<(), String>(())
        }
        .await;
        validation.map_err(OpError::conflict)?;
    }
    let now = chrono::Utc::now().to_rfc3339();
    let allow_purge = operation == "uninstall" && kind == SourceKind::Plugin;
    let job = StoreJob {
        kind,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: id,
        operation: operation.into(),
        phase: "queued".into(),
        message: "已创建任务，准备检查插件来源".into(),
        error: None,
        created_at: now.clone(),
        updated_at: now,
        repo_url,
        previous_commit: None,
        previous_branch: None,
        target_commit: target_commit.map(|s| s.to_ascii_lowercase()),
        expected_source_commit: expected_source_commit.map(|s| s.to_ascii_lowercase()),
        source_switched: Some(false),
        staged_name: None,
        runtime_name: None,
        previously_enabled: false,
        purge_config: allow_purge && purge_config,
        purge_data: allow_purge && purge_data,
        follow_upstream: operation == "update" && follow_upstream,
        expected: None,
        artifact: None,
        failed_extensions: Vec::new(),
        owner_pid: std::process::id(),
        log: String::new(),
        last_log_line: None,
    };
    persist(&directory(&state), &job)?;
    let response = job.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let mut job = job;
        let lock_root = root.clone();
        let build_lock =
            match tokio::task::spawn_blocking(move || source_build::application_lock(&lock_root))
                .await
            {
                Ok(Ok(lock)) => Arc::new(lock),
                Ok(Err(error)) => {
                    job.error = Some(format!("无法获取构建锁: {error:#}"));
                    let _ = phase(
                        &directory(&state),
                        &mut job,
                        "failed",
                        "无法开始源码操作，请稍后重试",
                    );
                    return;
                }
                Err(error) => {
                    job.error = Some(format!("无法获取构建锁: {error}"));
                    let _ = phase(
                        &directory(&state),
                        &mut job,
                        "failed",
                        "无法开始源码操作，请稍后重试",
                    );
                    return;
                }
            };
        let result = run_job(&state, &root, &mut job, build_lock.clone(), explicit_id).await;
        if let Err(error) = result {
            let recovery = recover_source_locked(&root, &job, &build_lock).await;
            if job.operation == "uninstall"
                && recovery.is_ok()
                && job.previously_enabled
                && let Some(name) = &job.runtime_name
            {
                let _ = state.plugin_host.toggle(name, true).await;
            }
            let error = match recovery {
                Ok(()) => format!("{error}；原有运行程序和可用源码已保留"),
                Err(recovery) => {
                    format!("{error}；恢复源码失败: {recovery}，请保留源码目录并检查任务日志")
                }
            };
            let (error, _) = nuono_telemetry::sanitize_file_line(&error);
            job.error = Some(error.clone());
            log_output(directory(&state), job.id.clone())(&error);
            let _ = phase(
                &directory(&state),
                &mut job,
                "failed",
                "操作失败，请查看日志；修复后可重试",
            );
        }
    });
    Ok(response)
}
