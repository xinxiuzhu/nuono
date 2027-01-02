//! 全量更新的 Git 仓库检查、源码更新应用与人类可读摘要格式化。

use super::{
    DisabledRollback, ExtensionCheck, ExtensionCheckoutMode, ExtensionRollback, ExtensionUpdate,
    FrameworkCheck, FrameworkRollback, FrameworkUpdate, IsolateExtension, RollbackPlan,
};
use crate::source_operations::{StorePlugin, git, is_valid_plugin_id, same_store_repo};
use nuono_tooling::recovery::{is_valid_commit, phase, read_jobs};
use nuono_tooling::source_build::{self, SourceKind};
use std::{fs, path::Path};

pub(super) fn supersede_updated_jobs(directory: &Path, updated: &[ExtensionUpdate]) {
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

pub(super) async fn check_framework_repo(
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

pub(super) async fn check_installed_extensions(
    root: &Path,
    catalog: &[StorePlugin],
    allow_remote: fn(&str) -> bool,
    network: &source_build::SourceNetwork,
    follow_upstream: bool,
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
            check_extension_repo(
                kind,
                &id,
                &target,
                store_entry,
                allow_remote,
                network,
                follow_upstream,
            )
            .await,
        );
    }
    checks
}

pub(super) async fn check_extension_repo(
    kind: SourceKind,
    id: &str,
    target: &Path,
    store_entry: Option<&StorePlugin>,
    allow_remote: fn(&str) -> bool,
    network: &source_build::SourceNetwork,
    follow_upstream: bool,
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

    let mut fetched = false;
    let mut ahead_of_store: Option<usize> = None;

    // 默认按商店固定 commit 升级以保障安全；若调用方显式要求追仓库最新提交，
    // 或本地已经主动领先于商店固定版本，则继续检查该扩展自身仓库的远端分支。
    if !follow_upstream && let Some(store) = store_entry {
        if origin != store.repo_url && !same_store_repo(&origin, &store.repo_url) {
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
                    version: from_version,
                    commit: current,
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
            fetched = true;
            if let Err(error) = git::verify_commit(target, pinned).await {
                return skip(error);
            }
            match ahead_behind(target, &current, pinned).await {
                Ok((0, 0)) => {
                    return ExtensionCheck::UpToDate {
                        kind,
                        id: id.to_string(),
                        version: from_version,
                        commit: current,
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
                    // 本地已主动切到比商店更新的版本，不再卡死在 LocalAhead，而是继续检查远端主分支新提交。
                    ahead_of_store = Some(ahead);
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

    // 未由商店固定版本、显式追仓库最新提交，或已领先商店固定版本的扩展：按当前分支上游或 `origin/HEAD` 安全快进检查。
    if !fetched
        && let Err(error) = git::run_git_with_network(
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
        Ok((0, 0)) => {
            if let Some(ahead) = ahead_of_store {
                ExtensionCheck::LocalAhead {
                    kind,
                    id: id.to_string(),
                    version: from_version,
                    commit: current,
                    ahead,
                    ahead_of_store: true,
                }
            } else {
                ExtensionCheck::UpToDate {
                    kind,
                    id: id.to_string(),
                    version: from_version,
                    commit: current,
                }
            }
        }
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
            version: from_version,
            commit: current,
            ahead,
            ahead_of_store: false,
        },
        Ok((ahead, behind)) => skip(format!(
            "本地提交与远端分叉（领先 {ahead} / 落后 {behind} 个提交），请手动处理"
        )),
        Err(error) => skip(format!("比较提交历史失败（{error}）")),
    }
}

pub(super) async fn apply_source_updates(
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

pub(super) fn validate_extension_manifest(kind: SourceKind, target: &Path) -> Result<(), String> {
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

pub(super) fn workspace_version(root: &Path) -> Option<String> {
    let content = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let value: toml::Value = toml::from_str(&content).ok()?;
    value
        .get("workspace")?
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_string)
}

pub(super) fn package_version(target: &Path) -> Option<String> {
    let content = fs::read_to_string(target.join("Cargo.toml")).ok()?;
    let value: toml::Value = toml::from_str(&content).ok()?;
    value
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_string)
}

pub(super) fn short_sha(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

pub(super) fn kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Plugin => "插件",
        SourceKind::Adapter => "适配器",
    }
}

pub(super) fn format_version_commit(version: Option<&str>, commit: Option<&str>) -> String {
    match (version, commit) {
        (Some(version), Some(commit)) => format!("v{version} · {}", short_sha(commit)),
        (Some(version), None) => format!("v{version}"),
        (None, Some(commit)) => short_sha(commit).to_string(),
        (None, None) => "未知版本".to_string(),
    }
}

pub(super) fn format_up_to_date_summary(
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
        append_extension_details(&mut lines, extensions);
    }

    if let Some(warning) = catalog_warning {
        lines.push(format!("提示：{warning}"));
    }
    lines.join("\n")
}

pub(super) fn format_update_started(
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

pub(super) fn format_update_completed(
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

fn append_extension_details(lines: &mut Vec<String>, extensions: &[ExtensionCheck]) {
    for item in extensions {
        match item {
            ExtensionCheck::UpToDate {
                kind,
                id,
                version,
                commit,
            } => lines.push(format!(
                "  · {} {}（{}）：已是最新",
                kind_label(*kind),
                id,
                format_version_commit(version.as_deref(), Some(commit))
            )),
            ExtensionCheck::LocalAhead {
                kind,
                id,
                version,
                commit,
                ahead,
                ahead_of_store,
            } => {
                let status = if *ahead_of_store {
                    format!("已是远端最新（领先商店固定版本 {ahead} 个提交）")
                } else {
                    format!("本地分支领先远端 {ahead} 个提交")
                };
                lines.push(format!(
                    "  · {} {}（{}）：{status}",
                    kind_label(*kind),
                    id,
                    format_version_commit(version.as_deref(), Some(commit))
                ));
            }
            ExtensionCheck::Skipped { kind, id, reason } => {
                lines.push(format!(
                    "  · {} {}：已跳过（{reason}）",
                    kind_label(*kind),
                    id
                ));
            }
            ExtensionCheck::UpdateAvailable(_) => {}
        }
    }
}

fn append_skipped_extensions(lines: &mut Vec<String>, extensions: &[ExtensionCheck]) {
    for item in extensions {
        if let ExtensionCheck::Skipped { kind, id, reason } = item {
            lines.push(format!("- 跳过 {} {}：{reason}", kind_label(*kind), id));
        }
    }
}

pub(super) fn format_failure_message(
    stage: &str,
    error: &str,
    rollback: Result<(), String>,
) -> String {
    let suffix = match rollback {
        Ok(()) => "已自动回滚本次源码变更，原有运行程序和可用源码未受影响。".to_string(),
        Err(rollback_error) => {
            format!("回滚源码时出现异常（{rollback_error}），请在终端核对源码目录。")
        }
    };
    format!("全部更新失败（{stage}）：{error}\n{suffix}")
}
