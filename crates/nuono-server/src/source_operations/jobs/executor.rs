//! 源码操作任务的后台执行器：Git 拉取、清单标识校验、构建发布与失败回滚恢复。

use super::{StoreJob, directory, job_is_applied, log_output};
use crate::source_operations::{
    InstallCandidate, OperationContext, find_installed_conflict, find_published_store_plugin,
    find_published_store_plugin_by_repo, find_store_plugin, git, installed_commit,
    is_valid_plugin_id, is_valid_repo_url, same_store_repo, scan_installed_sources, select_repo,
};
use nuono_tooling::recovery::{persist, phase, read_jobs, recover_update, staging};
use nuono_tooling::source_build::{self, SourceKind};
use std::{
    fs,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

pub(super) async fn ensure_clean_source(target: &FsPath) -> Result<(), String> {
    git::independent_repository(target).await?;
    if git::source_dirty(target).await? {
        return Err("插件有未提交的本地修改，已停止操作。请先备份或提交修改，再回来重试。".into());
    }
    Ok(())
}
async fn logged_git(
    root: &FsPath,
    args: Vec<String>,
    output: source_build::BuildOutput,
    network: &source_build::SourceNetwork,
) -> Result<(), String> {
    let root = root.to_path_buf();
    let network = network.clone();
    tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        git::configure_command(&mut command);
        network.apply_git_args(&mut command);
        command
            .current_dir(root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0");
        source_build::run_logged(&mut command, output).map_err(|e| format!("Git 操作失败: {e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) async fn run_job(
    state: &OperationContext,
    root: &FsPath,
    job: &mut StoreJob,
    build_lock: Arc<source_build::ApplicationBuildLock>,
    explicit_id: bool,
) -> Result<(), String> {
    let directory = directory(state);
    let mut target = root.join(job.kind.directory()).join(&job.plugin_id);
    let output = log_output(directory.clone(), job.id.clone());
    let config = state.config.snapshot().await;
    let network = crate::source_operations::source_network(&config.plugin_store);
    if job.operation == "framework_checkout" {
        let commit = job.target_commit.clone().ok_or("缺少目标 Nuono 框架版本")?;
        git::independent_repository(root).await?;
        if git::framework_dirty(root).await? {
            return Err("Nuono 框架源码有未提交的本地修改，已停止切换".into());
        }
        if let Some(expected) = &job.expected_source_commit {
            git::expected_head(root, expected).await?;
        }
        let previous = git::current_commit(root).await?;
        job.previous_commit = Some(previous.clone());
        job.previous_branch = git::current_branch(root).await;
        phase(
            &directory,
            job,
            "downloading",
            "正在切换 Nuono 框架源码版本",
        )?;
        git::verify_commit(root, &commit).await?;
        if job.expected_source_commit.is_none() {
            job.expected_source_commit = Some(previous);
        }
        job.source_switched = Some(true);
        persist(&directory, job)?;
        // 若目标提交与远端跟踪分支（如 origin/main）一致，直接留在分支上，避免把生产仓库打进游离 HEAD。
        let tracking_branch = {
            let candidate = if let Some(branch) = &job.previous_branch {
                Some((branch.clone(), format!("refs/remotes/origin/{branch}")))
            } else {
                git::resolve_default_origin_branch(root).await
            };
            if let Some((branch, reference)) = candidate {
                git::run_git(
                    root,
                    &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                )
                .await
                .ok()
                .filter(|sha| sha.trim().eq_ignore_ascii_case(&commit))
                .map(|_| branch)
            } else {
                None
            }
        };
        let checkout_args = if let Some(branch) = tracking_branch {
            vec!["checkout".into(), "-B".into(), branch, commit.clone()]
        } else {
            vec!["checkout".into(), "--detach".into(), commit.clone()]
        };
        logged_git(root, checkout_args, output.clone(), &network).await?;
        if !git::current_commit(root)
            .await?
            .eq_ignore_ascii_case(&commit)
        {
            return Err("切换后框架 HEAD 与所选版本不一致，已停止构建".into());
        }
    } else if job.operation == "enable" {
        job.expected = Some(source_build::source_identity(&target).map_err(|e| e.to_string())?);
    } else if job.operation == "uninstall" {
        // 此阶段只停用并移走源码，不清理 DB 注册或群设置。新程序启动确认完整
        // 插件名单后再事务清理；构建失败或尚未重启时保留这些记录以供恢复。
        ensure_clean_source(&target).await?;
        let running = source_build::running_manifest()
            .into_iter()
            .find(|p| p.kind == job.kind && p.id == job.plugin_id);
        if let Some(running) = running.filter(|_| job.kind == SourceKind::Plugin) {
            let name = running
                .runtime_name
                .ok_or("无法确认运行中的插件名称，请先从插件管理停用，再在终端卸载")?;
            job.previously_enabled = state
                .db
                .is_plugin_enabled(&name)
                .await
                .map_err(|e| e.to_string())?;
            job.runtime_name = Some(name.clone());
            persist(&directory, job)?;
            state
                .plugin_host
                .toggle(&name, false)
                .await
                .map_err(|e| format!("插件未能停用，已中止卸载: {e}"))?;
        }
        job.staged_name = Some(format!(".nuono-removed-{}", job.id));
        if let Err(error) = staging::seal(&directory, job, &target) {
            tracing::warn!(%error, "暂存源码封存失败，将保留目录");
        }
        phase(
            &directory,
            job,
            "removing",
            "已停用插件，准备移除源码；注册记录和群设置将在新程序启动后清理",
        )?;
        fs::rename(
            &target,
            root.join(job.kind.directory())
                .join(job.staged_name.as_ref().unwrap()),
        )
        .map_err(|e| e.to_string())?;
    } else {
        if job.operation == "install" {
            job.staged_name = Some(format!(".nuono-install-{}", job.id));
            phase(&directory, job, "downloading", "正在下载扩展源码")?;
            let staged = root
                .join(job.kind.directory())
                .join(job.staged_name.as_ref().unwrap());
            fs::create_dir_all(root.join(job.kind.directory())).map_err(|e| e.to_string())?;
            let (repo, pre_clone_commit) = if let Some(requested_repo) = job.repo_url.as_deref() {
                // 链接安装需等克隆并读取 Cargo.toml 确认真实类型后再查商店条目，
                // 避免适配器绕过商店策略，也避免与同名插件发生误拦截。
                (requested_repo.to_string(), None)
            } else {
                let plugin = find_published_store_plugin(
                    job.kind,
                    &job.plugin_id,
                    None,
                    &config.plugin_store,
                )
                .await?;
                let repo = select_repo(None, plugin.as_ref())?;
                (repo, plugin.and_then(|plugin| plugin.pinned_commit))
            };
            if !is_valid_repo_url(&repo) {
                return Err("扩展仓库地址无效".into());
            }
            logged_git(
                root,
                vec![
                    "clone".into(),
                    "--".into(),
                    repo.clone(),
                    staged.to_string_lossy().into(),
                ],
                output.clone(),
                &network,
            )
            .await?;
            let preferred_store_id = if job.repo_url.is_some() && !explicit_id {
                find_published_store_plugin_by_repo(&repo, &config.plugin_store)
                    .await
                    .map(|plugin| (plugin.kind, plugin.id))
            } else {
                None
            };
            // 链接安装的类型与默认目录 ID 由仓库清单和商店规范条目共同决定，
            // 确保与商店安装落入同一目录，避免同一软件以不同目录名重复存在。
            let staged = adopt_manifest_identity(
                root,
                &directory,
                job,
                &staged,
                explicit_id,
                preferred_store_id.as_ref().map(|(k, id)| (*k, id.as_str())),
            )?;
            target = root.join(job.kind.directory()).join(&job.plugin_id);
            if let Err(error) = staging::seal(&directory, job, &staged) {
                tracing::warn!(%error, "暂存源码封存失败，将保留目录");
            }
            let pinned_commit = if job.repo_url.is_some() {
                let plugin = find_published_store_plugin(
                    job.kind,
                    &job.plugin_id,
                    job.repo_url.as_deref(),
                    &config.plugin_store,
                )
                .await?;
                enforce_link_install_store_policy(job, plugin.as_ref())?
            } else {
                pre_clone_commit
            };
            if let Some(commit) = pinned_commit {
                logged_git(
                    &staged,
                    vec!["checkout".into(), "--detach".into(), commit],
                    output.clone(),
                    &network,
                )
                .await?;
            }
            let staged_manifest: toml::Value = toml::from_str(
                &fs::read_to_string(staged.join("Cargo.toml")).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let staged_package = staged_manifest
                .get("package")
                .and_then(|pkg| pkg.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let staged_declared_id = source_build::manifest_declared_id(&staged_manifest);
            let installed = scan_installed_sources(root);
            if let Some(conflict) = find_installed_conflict(
                &installed,
                &InstallCandidate {
                    kind: Some(job.kind),
                    id: Some(&job.plugin_id),
                    repo_url: Some(&repo),
                    package: staged_package,
                    declared_id: staged_declared_id.as_deref(),
                },
            ) {
                return Err(conflict);
            }
            if target.exists() {
                return Err("扩展目录已存在；已安装的扩展请使用更新".into());
            }
            fs::rename(&staged, &target).map_err(|e| e.to_string())?;
        } else {
            let plugin = find_store_plugin(
                &crate::source_operations::source_key(job.kind, &job.plugin_id),
                &config.plugin_store,
            )
            .await?;
            let origin = git::origin(&target).await?;
            let explicit = job.target_commit.is_some();
            ensure_clean_source(&target).await?;
            if let Some(expected) = &job.expected_source_commit {
                git::expected_head(&target, expected).await?;
            }
            let previous_commit = git::current_commit(&target).await?;
            let previous_branch = git::current_branch(&target).await;
            job.previous_commit = Some(previous_commit.clone());
            job.previous_branch = previous_branch.clone();
            phase(
                &directory,
                job,
                "downloading",
                if explicit {
                    "正在准备所选 Git 版本"
                } else if job.follow_upstream {
                    "正在拉取扩展仓库默认分支最新提交"
                } else {
                    "正在获取扩展目标版本"
                },
            )?;
            if !explicit {
                logged_git(
                    &target,
                    vec![
                        "fetch".into(),
                        "--tags".into(),
                        "--no-recurse-submodules".into(),
                        "origin".into(),
                    ],
                    output.clone(),
                    &network,
                )
                .await?;
            }
            ensure_clean_source(&target).await?;
            git::expected_head(&target, &previous_commit).await?;

            let resolve_upstream_head = |target: PathBuf, branch: Option<String>| async move {
                let reference = if let Some(branch) = branch {
                    let candidate = format!("refs/remotes/origin/{branch}");
                    if git::run_git(
                        &target,
                        &["rev-parse", "--verify", &format!("{candidate}^{{commit}}")],
                    )
                    .await
                    .is_ok()
                    {
                        candidate
                    } else {
                        git::resolve_default_origin_branch(&target)
                            .await
                            .map(|(_, r)| r)
                            .ok_or_else(|| {
                                "无法确定远端默认分支，请检查 Git 远端配置".to_string()
                            })?
                    }
                } else {
                    git::resolve_default_origin_branch(&target)
                        .await
                        .map(|(_, r)| r)
                        .ok_or_else(|| "无法确定远端默认分支，请检查 Git 远端配置".to_string())?
                };
                let sha = git::run_git(
                    &target,
                    &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                )
                .await?
                .trim()
                .to_ascii_lowercase();
                if !nuono_tooling::recovery::is_valid_commit(&sha) {
                    return Err("远端分支指向的提交无效".into());
                }
                Ok::<String, String>(sha)
            };

            let commit = if let Some(commit) = &job.target_commit {
                git::target_policy(plugin.as_ref(), &origin, commit)?;
                git::verify_commit(&target, commit).await?;
                commit.clone()
            } else if job.follow_upstream {
                let remote_head =
                    resolve_upstream_head(target.clone(), previous_branch.clone()).await?;
                match git::ahead_behind(&target, &previous_commit, &remote_head).await? {
                    (0, 0) => return Err("当前已是仓库远端最新提交，无需重复更新".into()),
                    (0, _) => remote_head,
                    (ahead, 0) => {
                        return Err(format!(
                            "当前本地提交领先仓库远端 {ahead} 个提交，已阻止自动回退；如需切换请在「Git 版本」页手动操作"
                        ));
                    }
                    (ahead, behind) => {
                        return Err(format!(
                            "本地提交与仓库远端分叉（领先 {ahead} / 落后 {behind} 个提交），请在「Git 版本」页手动切换"
                        ));
                    }
                }
            } else {
                let plugin = plugin.as_ref().ok_or(
                    "该插件没有商店发布记录，请开启「追仓库最新提交」或前往「Git 版本」页手动切换",
                )?;
                if !same_store_repo(&origin, &plugin.repo_url) {
                    return Err("已安装插件的仓库与商店发布记录不同，已停止更新".into());
                }
                let pinned = plugin
                    .pinned_commit
                    .clone()
                    .ok_or("商店尚未发布固定版本，请开启「追仓库最新提交」更新")?;
                git::verify_commit(&target, &pinned).await?;
                if let Ok((ahead, 0)) = git::ahead_behind(&target, &previous_commit, &pinned).await
                    && ahead > 0
                {
                    // 本地已主动领先商店固定版本时，自动转去检查仓库远端是否有更新提交。
                    let remote_head =
                        resolve_upstream_head(target.clone(), previous_branch.clone()).await?;
                    match git::ahead_behind(&target, &previous_commit, &remote_head).await? {
                        (0, behind) if behind > 0 => remote_head,
                        (0, 0) => {
                            return Err(format!(
                                "当前已安装版本领先商店固定版本 {ahead} 个提交，且已与仓库远端同步"
                            ));
                        }
                        _ => {
                            return Err(format!(
                                "当前已安装版本领先商店固定版本 {ahead} 个提交，已阻止自动回退；如需回退请在「Git 版本」页手动切换"
                            ));
                        }
                    }
                } else {
                    pinned
                }
            };
            git::verify_commit(&target, &commit).await?;
            job.target_commit = Some(commit.clone());
            if job.expected_source_commit.is_none() {
                job.expected_source_commit = job.previous_commit.clone();
            }
            job.source_switched = Some(true);
            persist(&directory, job)?;
            if !explicit && previous_branch.is_some() && job.follow_upstream {
                logged_git(
                    &target,
                    vec!["merge".into(), "--ff-only".into(), commit.clone()],
                    output.clone(),
                    &network,
                )
                .await?;
            } else {
                logged_git(
                    &target,
                    vec!["checkout".into(), "--detach".into(), commit.clone()],
                    output.clone(),
                    &network,
                )
                .await?;
            }
            if !git::current_commit(&target)
                .await?
                .eq_ignore_ascii_case(&commit)
            {
                return Err("切换后 HEAD 与所选版本不一致，已停止构建".into());
            }
        }
        let manifest: toml::Value = toml::from_str(
            &fs::read_to_string(target.join("Cargo.toml")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if source_build::manifest_kind(&manifest).map_err(|e| e.to_string())? != job.kind {
            return Err("扩展声明的类型与安装目标不一致".into());
        }
        match job.kind {
            SourceKind::Plugin => nuono_tooling::plugin_dev::validate_manifest(&manifest),
            SourceKind::Adapter => source_build::validate_adapter_manifest(&manifest),
        }
        .map_err(|e| e.to_string())?;
        if let Some(commit) = installed_commit(&target) {
            fs::write(target.join(".nuono-pin"), format!("{commit}\n"))
                .map_err(|e| e.to_string())?;
        }
        job.expected = Some(source_build::source_identity(&target).map_err(|e| e.to_string())?);
    }
    // 若本次是对曾暂禁编译的扩展执行更新，先临时解除暂禁标记参与编译，构建失败时再恢复原标记。
    let previous_disabled_marker = if job.operation == "update" {
        let marker = target.join(source_build::DISABLED_MARKER);
        let saved = fs::read(&marker).ok();
        if saved.is_some() {
            source_build::enable_source(&target).map_err(|e| e.to_string())?;
        }
        saved.map(|bytes| (marker, bytes))
    } else {
        None
    };
    phase(
        &directory,
        job,
        "building",
        "正在统一构建，当前机器人继续使用原有程序",
    )?;
    let root_build = root.to_path_buf();
    let config_path = state.config.config_path().to_path_buf();
    let candidate_lock = build_lock.clone();
    let build_network = network.clone();
    let build_outcome = tokio::task::spawn_blocking(move || {
        match source_build::build_candidate_locked(
            &root_build,
            nuono_build_meta::build_profile(),
            Some(output),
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
    .await
    .map_err(|e| e.to_string())?;
    let artifact = match build_outcome {
        Ok(artifact) => artifact,
        Err((message, failed_extensions)) => {
            if let Some((marker, bytes)) = previous_disabled_marker {
                let _ = fs::write(marker, bytes);
            }
            job.failed_extensions = failed_extensions;
            return Err(message);
        }
    };
    if !job_is_applied(job, &artifact.sources) {
        return Err("构建清单没有包含任务选择的版本，未发布程序".into());
    }
    job.artifact = Some(artifact.clone());
    persist(&directory, job)?;
    let publication = source_build::prepare_job_candidate(root, &artifact, &job.id, &build_lock)
        .map_err(|e| format!("{e:#}"))?;
    let restart_message = if job.operation == "uninstall" {
        match (job.purge_config, job.purge_data) {
            (true, true) => {
                "卸载部署已完成，等待重启后生效；重启进入新程序后将自动清理该插件的配置、密钥与业务数据"
            }
            (true, false) => {
                "卸载部署已完成，等待重启后生效；重启进入新程序后将自动清理该插件的配置与密钥，业务数据保留"
            }
            (false, true) => {
                "卸载部署已完成，等待重启后生效；重启进入新程序后将自动清理该插件的业务数据，配置与密钥保留"
            }
            (false, false) => {
                "卸载部署已完成，等待重启后生效（可继续调整其他插件后统一重启）；配置文件、密钥及业务数据保留"
            }
        }
    } else {
        "部署已完成，等待重启后生效（可继续安装或更新其他插件后统一重启）；配置文件、密钥及业务数据保留"
    };
    phase(&directory, job, "awaiting_restart", restart_message)?;
    source_build::complete_job_candidate(root, &publication, &build_lock)
        .map_err(|e| format!("{e:#}"))?;
    if job.kind == SourceKind::Adapter && job.operation == "uninstall" {
        state
            .bot_instances
            .source
            .suspend_type(&job.plugin_id)
            .await;
    }
    let earlier_jobs = match read_jobs(&directory) {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "新程序已提交，旧任务列表暂时无法读取");
            return Ok(());
        }
    };
    for mut earlier in earlier_jobs {
        if earlier.id != job.id
            && earlier.kind == job.kind
            && earlier.plugin_id == job.plugin_id
            && earlier.phase == "awaiting_restart"
            && let Err(error) = phase(
                &directory,
                &mut earlier,
                "superseded",
                "该插件已有更新的构建任务，以最新任务为准",
            )
        {
            tracing::warn!(%error, "已提交新程序，但旧任务状态尚未更新");
        }
    }
    Ok(())
}

/// 链接安装确认真实类型后，按最终 `(kind, id)` 核对商店策略：
/// 若同类型同 ID 已上架商店，禁止使用非商店仓库覆盖，并返回商店固定的 commit（若有）。
pub(super) fn enforce_link_install_store_policy(
    job: &StoreJob,
    store_plugin: Option<&crate::source_operations::StorePlugin>,
) -> Result<Option<String>, String> {
    select_repo(job.repo_url.as_deref(), store_plugin)?;
    Ok(store_plugin.and_then(|plugin| plugin.pinned_commit.clone()))
}

/// 从仓库 `Cargo.toml` 提取规范扩展 ID，规则与商店目录构建工具保持一致：
/// 优先使用 `[package.metadata.nuono].id`，否则回退到小写的 `package.name`。
fn manifest_canonical_id(manifest: &toml::Value) -> Option<String> {
    if let Some(declared) = source_build::manifest_declared_id(manifest)
        && is_valid_plugin_id(&declared)
    {
        return Some(declared);
    }
    manifest
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|id| is_valid_plugin_id(id))
}

/// 链接安装按仓库清单决定类型与默认目录 ID：
/// - 若清单声明类型与初始任务类型不同，则移动暂存目录到对应类型目录并同步任务记录；
/// - 若用户未显式填写自定义 ID，则按「商店规范 ID > `metadata.nuono.id` > `package.name`」对齐目录 ID。
///
/// 商店安装不参与推断。
pub(super) fn adopt_manifest_identity(
    root: &FsPath,
    directory: &FsPath,
    job: &mut StoreJob,
    staged: &FsPath,
    explicit_id: bool,
    preferred_store_id: Option<(SourceKind, &str)>,
) -> Result<PathBuf, String> {
    if job.repo_url.is_none() {
        return Ok(staged.to_path_buf());
    }
    let manifest: toml::Value = toml::from_str(
        &fs::read_to_string(staged.join("Cargo.toml")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let declared_kind =
        source_build::manifest_kind(&manifest).map_err(|error| error.to_string())?;
    let next_id = if explicit_id {
        job.plugin_id.clone()
    } else if let Some((store_kind, store_id)) = preferred_store_id
        && store_kind == declared_kind
        && is_valid_plugin_id(store_id)
    {
        store_id.to_string()
    } else {
        manifest_canonical_id(&manifest).unwrap_or_else(|| job.plugin_id.clone())
    };
    let kind_changed = declared_kind != job.kind;
    let id_changed = next_id != job.plugin_id;
    if !kind_changed && !id_changed {
        return Ok(staged.to_path_buf());
    }

    let previous_kind = job.kind;
    let previous_id = job.plugin_id.clone();
    let moved = if kind_changed {
        let staged_name = job
            .staged_name
            .as_deref()
            .ok_or("安装任务缺少暂存目录")?
            .to_string();
        let parent = root.join(declared_kind.directory());
        fs::create_dir_all(&parent).map_err(|error| error.to_string())?;
        let destination = parent.join(staged_name);
        fs::rename(staged, &destination).map_err(|error| error.to_string())?;
        destination
    } else {
        staged.to_path_buf()
    };

    job.kind = declared_kind;
    job.plugin_id = next_id;
    if let Err(error) = persist(directory, job) {
        // 任务记录写不进去时把源码与任务身份恢复原状，避免记录与实际目录不一致。
        if kind_changed {
            let _ = fs::rename(&moved, staged);
        }
        job.kind = previous_kind;
        job.plugin_id = previous_id;
        return Err(error);
    }
    if kind_changed {
        log_output(directory.to_path_buf(), job.id.clone())(&format!(
            "仓库清单声明为{}，已切换到 {}/ 目录安装",
            match declared_kind {
                SourceKind::Adapter => "平台适配器",
                SourceKind::Plugin => "业务插件",
            },
            declared_kind.directory()
        ));
    }
    Ok(moved)
}

#[cfg(test)]
pub(super) async fn recover_source(root: &FsPath, job: &StoreJob) -> Result<(), String> {
    let lock_root = root.to_path_buf();
    let build_lock =
        tokio::task::spawn_blocking(move || source_build::application_lock(&lock_root))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
    recover_source_locked(root, job, &build_lock).await
}
pub(super) async fn recover_source_locked(
    root: &FsPath,
    job: &StoreJob,
    build_lock: &source_build::ApplicationBuildLock,
) -> Result<(), String> {
    if let Some(artifact) = &job.artifact {
        source_build::rollback_candidate(&build_lock.target, artifact)
            .map_err(|e| e.to_string())?;
    }
    if job.operation == "framework_checkout" && job.source_switched != Some(false) {
        if let Some(previous) = &job.previous_commit {
            if !nuono_tooling::recovery::is_valid_commit(previous) {
                return Err("框架恢复版本记录无效，已停止操作".into());
            }
            git::independent_repository(root).await?;
            if git::framework_dirty(root).await? {
                return Err("Nuono 框架工作区有未提交的本地修改，已保留当前文件".into());
            }
            let current = git::current_commit(root).await?;
            let target = job.target_commit.as_deref();
            if !current.eq_ignore_ascii_case(previous)
                && target.is_none_or(|target| !current.eq_ignore_ascii_case(target))
            {
                return Err("Nuono 框架 HEAD 已被其他操作修改，已保留该版本".into());
            }
            if !current.eq_ignore_ascii_case(previous) {
                if let Some(branch) = &job.previous_branch {
                    git::run_git(root, &["checkout", branch]).await?;
                    git::run_git(root, &["reset", "--hard", previous]).await?;
                } else {
                    git::run_git(root, &["checkout", "--detach", previous]).await?;
                }
            }
        }
        return Ok(());
    }
    let target = root.join(job.kind.directory()).join(&job.plugin_id);
    if job.operation == "update" && job.source_switched != Some(false) {
        if let Some(previous) = &job.previous_commit {
            let target_recover = target.clone();
            let job_recover = job.clone();
            tokio::task::spawn_blocking(move || recover_update(&target_recover, &job_recover))
                .await
                .map_err(|_| "源码恢复检查失败".to_string())??;
            fs::write(target.join(".nuono-pin"), format!("{previous}\n"))
                .map_err(|e| e.to_string())?;
        }
    } else if let Some(staged_name) = &job.staged_name {
        let staged = root.join(job.kind.directory()).join(staged_name);
        if job.operation == "uninstall" && staged.exists() && !target.exists() {
            fs::rename(staged, target).map_err(|e| e.to_string())?;
        } else if job.operation == "install" && target.exists() && !staged.exists() {
            fs::rename(target, staged).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
