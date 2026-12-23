//! 已安装源码插件的本地 Git 历史查询与版本校验（实际切换版本与重新编译仍走持久化构建任务）。
use super::{
    OperationContext, StorePlugin, find_store_plugin, is_valid_commit, is_valid_repo_url, jobs,
    plugin_target, read_store_plugin, store_root,
};
use crate::operation_error::{OperationError as OpError, Result as OpResult};
use nuono_tooling::source_build::{self, SourcePlugin};
use serde::{Deserialize, Serialize};
use std::{path::Path as FsPath, time::Duration};

#[cfg(test)]
#[path = "../../tests/unit/source_operations/git_tests.rs"]
mod tests;

const PAGE_SIZE: usize = 20;
const MAX_OFFSET: usize = 2000;

#[derive(Default, Deserialize)]
pub(crate) struct HistoryQuery {
    pub reference: Option<String>,
    #[serde(default)]
    pub offset: usize,
}
#[derive(Serialize, utoipa::ToSchema)]
struct GitRef {
    name: String,
    kind: String,
    commit: String,
    default: bool,
}
#[derive(Serialize, utoipa::ToSchema)]
struct GitCommit {
    commit: String,
    subject: String,
    author: String,
    date: String,
}
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct GitHistory {
    plugin_id: String,
    available: bool,
    reason: Option<String>,
    repo_url: Option<String>,
    branch: Option<String>,
    source_commit: Option<String>,
    running_commit: Option<String>,
    source_version: Option<String>,
    running_version: Option<String>,
    pending_restart: bool,
    dirty: bool,
    can_switch: bool,
    switch_limitation: Option<String>,
    /// 相对远端默认分支（或当前跟踪分支）落后的提交数；0 表示已是最新，None 表示暂无远端参照。
    behind_count: Option<u64>,
    /// 远端默认分支（或当前跟踪分支）的最新提交哈希。
    latest_commit: Option<String>,
    /// 远端最新提交的标题。
    latest_subject: Option<String>,
    /// 远端最新提交的日期（ISO 8601）。
    latest_date: Option<String>,
    refs: Vec<GitRef>,
    commits: Vec<GitCommit>,
    offset: usize,
    next_offset: Option<usize>,
    reference: Option<String>,
}
/// 直接调用 `git` 子进程并限制输出大小与执行超时（含 `git fetch`），绝不通过 shell 执行。
#[cfg(test)]
pub(crate) fn git_sync(
    target: &FsPath,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    git_sync_with_network(
        target,
        args,
        timeout,
        &source_build::SourceNetwork::default(),
    )
}

pub(crate) fn git_sync_with_network(
    target: &FsPath,
    args: &[String],
    timeout: Duration,
    network: &source_build::SourceNetwork,
) -> Result<String, String> {
    nuono_tooling::git::run_with_network(target, args, timeout, network).map_err(|error| {
        let detail = nuono_runtime::telemetry::sanitize_file_line(error.stderr()).0;
        if detail.is_empty() {
            error.to_string()
        } else {
            detail
        }
    })
}

pub(crate) use nuono_tooling::git::configure_command;

pub(crate) async fn run_git(target: &FsPath, args: &[&str]) -> Result<String, String> {
    run_git_with_network(target, args, &source_build::SourceNetwork::default()).await
}

pub(crate) async fn run_git_with_network(
    target: &FsPath,
    args: &[&str],
    network: &source_build::SourceNetwork,
) -> Result<String, String> {
    let target = target.to_path_buf();
    let timeout = if args.first() == Some(&"fetch") {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(15)
    };
    let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let network = network.clone();
    tokio::task::spawn_blocking(move || git_sync_with_network(&target, &args, timeout, &network))
        .await
        .map_err(|_| "Git 操作执行失败".to_string())?
}

pub(crate) async fn independent_repository(target: &FsPath) -> Result<(), String> {
    let target = target.to_path_buf();
    tokio::task::spawn_blocking(move || independent_repository_sync(&target))
        .await
        .map_err(|_| "Git 仓库检查失败".to_string())?
}

pub(crate) use nuono_tooling::git::independent_repository_sync;

pub(crate) async fn source_dirty(target: &FsPath) -> Result<bool, String> {
    let disabled = format!("?? {}", nuono_tooling::source_build::DISABLED_MARKER);
    Ok(
        run_git(target, &["status", "--porcelain", "--untracked-files=all"])
            .await?
            .lines()
            .any(|line| !line.is_empty() && line != "?? .nuono-pin" && line != disabled),
    )
}

/// 读取当前仓库所处的本地分支名；处于游离 HEAD 时返回 `None`。
pub(crate) async fn current_branch(target: &FsPath) -> Option<String> {
    run_git(target, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// 推导 `origin` 远端的默认分支名与完整追踪引用（优先 `origin/HEAD`，其次 `main`/`master`）。
pub(crate) async fn resolve_default_origin_branch(target: &FsPath) -> Option<(String, String)> {
    if let Ok(sym) = run_git(
        target,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .await
    {
        let trimmed = sym.trim();
        if let Some(branch) = trimmed.strip_prefix("origin/")
            && !branch.is_empty()
        {
            let reference = format!("refs/remotes/origin/{branch}");
            if run_git(
                target,
                &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
            )
            .await
            .is_ok()
            {
                return Some((branch.to_string(), reference));
            }
        }
    }
    for branch in ["main", "master"] {
        let reference = format!("refs/remotes/origin/{branch}");
        if run_git(
            target,
            &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        )
        .await
        .is_ok()
        {
            return Some((branch.to_string(), reference));
        }
    }
    None
}

pub(crate) async fn current_commit(target: &FsPath) -> Result<String, String> {
    let commit = run_git(target, &["rev-parse", "--verify", "HEAD^{commit}"])
        .await?
        .trim()
        .to_string();
    if !is_valid_commit(&commit) {
        return Err("当前插件 HEAD 无效".into());
    }
    Ok(commit)
}

pub(crate) async fn verify_commit(target: &FsPath, commit: &str) -> Result<(), String> {
    if !is_valid_commit(commit) {
        return Err("版本必须是完整的 40 位 Git commit".into());
    }
    let resolved = run_git(
        target,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )
    .await?;
    if !resolved.trim().eq_ignore_ascii_case(commit) {
        return Err("所选版本不是有效的 commit".into());
    }
    Ok(())
}

pub(crate) async fn ahead_behind(
    target: &FsPath,
    local: &str,
    remote: &str,
) -> Result<(usize, usize), String> {
    let output = run_git(
        target,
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

pub(crate) async fn framework_dirty(root: &FsPath) -> Result<bool, String> {
    Ok(
        run_git(root, &["status", "--porcelain", "--untracked-files=no"])
            .await?
            .lines()
            .any(|line| !line.trim().is_empty()),
    )
}

pub(crate) async fn expected_head(target: &FsPath, expected: &str) -> Result<(), String> {
    if !is_valid_commit(expected) {
        return Err("当前版本必须是完整的 40 位 Git commit".into());
    }
    if !current_commit(target).await?.eq_ignore_ascii_case(expected) {
        return Err("插件源码版本已经变化，请刷新版本记录后重新选择".into());
    }
    Ok(())
}

pub(crate) async fn origin(target: &FsPath) -> Result<String, String> {
    let url = run_git(target, &["remote", "get-url", "origin"])
        .await?
        .trim()
        .to_string();
    if !is_valid_repo_url(&url) {
        return Err("插件 origin 地址无效，请在终端设置无密码的 HTTPS 或 SSH Git 地址".into());
    }
    Ok(url)
}

fn safe_repo_url(repo: &str) -> Option<String> {
    if !is_valid_repo_url(repo) {
        return None;
    }
    if repo.starts_with("git@") {
        return Some(repo.into());
    }
    let mut parsed = url::Url::parse(repo).ok()?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// 校验目标仓库地址与 commit 是否有效，并确认与商店记录仓库一致。
pub(crate) fn target_policy(
    plugin: Option<&StorePlugin>,
    repo: &str,
    commit: &str,
) -> Result<(), String> {
    if !is_valid_repo_url(repo) || !is_valid_commit(commit) {
        return Err("仓库地址或目标版本无效".into());
    }
    let plugin = plugin.filter(|p| !p.repo_url.is_empty());
    if plugin.is_some_and(|p| !super::same_store_repo(repo, &p.repo_url)) {
        return Err("已安装插件的仓库与商店发布记录不同，已停止操作".into());
    }
    Ok(())
}

fn text_field(value: &str) -> String {
    nuono_runtime::telemetry::sanitize_file_line(value)
        .0
        .chars()
        .filter(|c| !c.is_control())
        .take(1024)
        .collect()
}
/// 解析仓库分支与标签：自动识别远程默认主分支置顶，并合并与 `origin/<branch>` 同名的冗余本地克隆分支。
fn parse_refs(output: &str, default_branch: Option<&str>) -> Vec<GitRef> {
    let mut remote_origin_branches = std::collections::HashSet::<String>::new();
    let mut raw: Vec<(bool, &str, String, String)> = Vec::new();
    for line in output.lines() {
        let fields = line.split('\0').collect::<Vec<_>>();
        if fields.len() != 5 {
            continue;
        }
        let commit = if fields[3] == "commit" {
            fields[1]
        } else if fields[4] == "commit" {
            fields[2]
        } else {
            continue;
        };
        if !is_valid_commit(commit) {
            continue;
        }
        if let Some(name) = fields[0].strip_prefix("refs/tags/") {
            raw.push((false, "tag", text_field(name), commit.into()));
        } else if let Some(name) = fields[0].strip_prefix("refs/remotes/origin/") {
            if name == "HEAD" {
                continue;
            }
            let clean = text_field(name);
            remote_origin_branches.insert(clean.clone());
            raw.push((false, "branch", clean, commit.into()));
        } else if let Some(name) = fields[0].strip_prefix("refs/remotes/") {
            if name.ends_with("/HEAD") {
                continue;
            }
            raw.push((false, "branch", text_field(name), commit.into()));
        } else if let Some(name) = fields[0].strip_prefix("refs/heads/") {
            raw.push((true, "branch", text_field(name), commit.into()));
        }
    }

    let mut refs: Vec<GitRef> = raw
        .into_iter()
        .filter(|(is_local, kind, name, _)| {
            !(*is_local && *kind == "branch" && remote_origin_branches.contains(name))
        })
        .map(|(_, kind, name, commit)| GitRef {
            name,
            kind: kind.into(),
            commit,
            default: false,
        })
        .collect();

    // 标记默认主分支：优先使用 `origin/HEAD` 指向的分支，缺失时依次回退 `main` / `master`。
    let resolved_default = default_branch
        .filter(|name| {
            refs.iter()
                .any(|item| item.kind == "branch" && item.name == *name)
        })
        .or_else(|| {
            ["main", "master"].into_iter().find(|candidate| {
                refs.iter()
                    .any(|item| item.kind == "branch" && item.name == *candidate)
            })
        })
        .map(str::to_string);

    if let Some(default_name) = resolved_default {
        for item in &mut refs {
            if item.kind == "branch" && item.name == default_name {
                item.default = true;
            }
        }
    }

    refs.sort_by(|a, b| {
        let rank = |item: &GitRef| -> u8 {
            if item.default {
                0
            } else if item.kind == "branch" {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name))
    });
    refs
}
fn parse_commits(output: &str) -> Vec<GitCommit> {
    let fields = output.split('\0').collect::<Vec<_>>();
    fields
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|row| {
            let commit = row[0].trim();
            is_valid_commit(commit).then(|| GitCommit {
                commit: commit.into(),
                subject: text_field(row[1]),
                author: text_field(row[2]),
                date: text_field(row[3]),
            })
        })
        .collect()
}

async fn local_history(
    id: &str,
    target: &FsPath,
    running: Option<&SourcePlugin>,
    query: &HistoryQuery,
) -> OpResult<GitHistory> {
    local_history_inner(id, target, running, query, false).await
}

async fn local_history_inner(
    id: &str,
    target: &FsPath,
    running: Option<&SourcePlugin>,
    query: &HistoryQuery,
    is_framework: bool,
) -> OpResult<GitHistory> {
    if query.offset > MAX_OFFSET {
        return Err(OpError::invalid("历史记录页码超出范围"));
    }
    if query
        .reference
        .as_deref()
        .is_some_and(|value| !is_valid_commit(value))
    {
        return Err(OpError::invalid("历史范围必须是完整的 40 位 Git commit"));
    }
    let mut view = GitHistory {
        plugin_id: id.into(),
        available: false,
        reason: None,
        repo_url: None,
        branch: None,
        source_commit: None,
        running_commit: running.and_then(|p| p.commit.clone()),
        source_version: None,
        running_version: running.map(|p| p.version.clone()),
        pending_restart: false,
        dirty: false,
        can_switch: false,
        switch_limitation: None,
        behind_count: None,
        latest_commit: None,
        latest_subject: None,
        latest_date: None,
        refs: Vec::new(),
        commits: Vec::new(),
        offset: query.offset,
        next_offset: None,
        reference: None,
    };
    view.source_version = std::fs::read_to_string(target.join("Cargo.toml"))
        .ok()
        .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
        .and_then(|manifest| {
            manifest
                .get("package")
                .and_then(|pkg| pkg.get("version"))
                .or_else(|| {
                    manifest
                        .get("workspace")
                        .and_then(|ws| ws.get("package"))
                        .and_then(|pkg| pkg.get("version"))
                })
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        });
    if let Err(error) = independent_repository(target).await {
        view.reason = Some(error.clone());
        view.switch_limitation = Some(error);
        return Ok(view);
    }
    if !is_framework {
        // 插件源码指纹计算涉及磁盘遍历哈希，放到阻塞线程池避免占用异步工作线程。
        let target_buf = target.to_path_buf();
        if let Ok(Ok(source)) =
            tokio::task::spawn_blocking(move || source_build::source_identity(&target_buf)).await
        {
            view.pending_restart = running
                .is_none_or(|p| p.source_hash != source.source_hash || p.commit != source.commit);
        }
    }
    let head = current_commit(target).await?;
    let branch = run_git(target, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .map(|s| text_field(s.trim()))
        .filter(|s| !s.is_empty());
    let remote_head = resolve_remote_head(target, branch.as_deref()).await;
    let reference = if let Some(reference) = &query.reference {
        verify_commit(target, reference)
            .await
            .map_err(OpError::invalid)?;
        reference.to_ascii_lowercase()
    } else {
        remote_head.clone().unwrap_or_else(|| head.clone())
    };
    view.available = true;
    view.source_commit = Some(head.clone());
    view.reference = Some(reference.clone());
    view.branch = branch;
    view.repo_url = origin(target).await.ok().and_then(|s| safe_repo_url(&s));
    // 框架根目录包含 data/plugins 等未跟踪目录，仅检查已跟踪文件避免整盘扫描阻塞超时。
    view.dirty = if is_framework {
        framework_dirty(target).await?
    } else {
        source_dirty(target).await?
    };
    if let Some(remote_commit) = remote_head {
        view.latest_commit = Some(remote_commit.clone());
        if let Ok(count_raw) = run_git(
            target,
            &["rev-list", "--count", &format!("{head}..{remote_commit}")],
        )
        .await
            && let Ok(count) = count_raw.trim().parse::<u64>()
        {
            view.behind_count = Some(count);
        }
        if let Ok(meta) = run_git(
            target,
            &["log", "-1", "--format=%s%x00%cI", &remote_commit, "--"],
        )
        .await
        {
            let mut parts = meta.splitn(2, '\0');
            if let Some(subject) = parts.next() {
                let subject = text_field(subject);
                if !subject.is_empty() {
                    view.latest_subject = Some(subject);
                }
            }
            if let Some(date) = parts.next() {
                let date = text_field(date);
                if !date.is_empty() {
                    view.latest_date = Some(date);
                }
            }
        }
    }
    let default_branch = run_git(
        target,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .await
    .ok()
    .and_then(|s| {
        s.trim()
            .strip_prefix("refs/remotes/origin/")
            .map(text_field)
    })
    .filter(|name| !name.is_empty());
    view.refs = parse_refs(
        &run_git(target, &["for-each-ref", "--count=256", "--sort=refname", "--format=%(refname)%00%(objectname)%00%(*objectname)%00%(objecttype)%00%(*objecttype)", "refs/heads/", "refs/remotes/", "refs/tags/"]).await?,
        default_branch.as_deref(),
    );
    let log = run_git(
        target,
        &[
            "log",
            "--max-count=21",
            &format!("--skip={}", query.offset),
            "--format=%H%x00%s%x00%an%x00%cI%x00",
            &reference,
            "--",
        ],
    )
    .await?;
    view.commits = parse_commits(&log);
    if view.commits.len() > PAGE_SIZE && query.offset + PAGE_SIZE <= MAX_OFFSET {
        view.next_offset = Some(query.offset + PAGE_SIZE);
    }
    view.commits.truncate(PAGE_SIZE);
    Ok(view)
}

/// 解析远端参照提交：优先使用 `origin/HEAD`，缺失时回退到当前分支对应的 `origin/<branch>`。
async fn resolve_remote_head(target: &FsPath, branch: Option<&str>) -> Option<String> {
    if let Ok(commit) = run_git(
        target,
        &["rev-parse", "--verify", "refs/remotes/origin/HEAD^{commit}"],
    )
    .await
    {
        let commit = commit.trim().to_string();
        if is_valid_commit(&commit) {
            return Some(commit);
        }
    }
    let branch = branch?;
    let spec = format!("refs/remotes/origin/{branch}^{{commit}}");
    let commit = run_git(target, &["rev-parse", "--verify", &spec])
        .await
        .ok()?;
    let commit = commit.trim().to_string();
    is_valid_commit(&commit).then_some(commit)
}

pub(crate) async fn history_view(
    state: &OperationContext,
    id: &str,
    query: &HistoryQuery,
) -> OpResult<GitHistory> {
    let target = plugin_target(id).map_err(OpError::invalid)?;
    let running = source_build::running_manifest()
        .into_iter()
        .find(|p| super::source_key(p.kind, &p.id) == id);
    let mut view = local_history(id, &target, running.as_ref(), query).await?;
    if !view.available {
        return Ok(view);
    }
    let limitation = if let Err(error) = jobs::source_root() {
        Some(error.to_string())
    } else if !jobs::tool_exists("git") || !jobs::tool_exists("cargo") {
        Some("切换版本需要 Git 和 Cargo".into())
    } else if view.dirty {
        Some("插件有未提交的本地修改，请先备份或提交修改".into())
    } else {
        let cfg = state.config.snapshot().await;
        match origin(&target).await {
            Err(error) => Some(error),
            Ok(repo) => match local_published_plugin(id, Some(&repo), &cfg.plugin_store).await {
                Err(error) => Some(error),
                Ok(plugin) => {
                    let candidate = plugin
                        .as_ref()
                        .and_then(|p| p.pinned_commit.as_deref())
                        .or(view.source_commit.as_deref())
                        .unwrap_or_default();
                    target_policy(plugin.as_ref(), &repo, candidate).err()
                }
            },
        }
    };
    view.can_switch = limitation.is_none();
    view.switch_limitation = limitation;
    Ok(view)
}

async fn local_published_plugin(
    id: &str,
    repo: Option<&str>,
    cfg: &nuono_runtime::config::PluginStoreConfig,
) -> Result<Option<StorePlugin>, String> {
    let root = store_root()?;
    let cached = crate::plugin_catalog::cached_plugins(&root, cfg.effective_index_url())
        .await?
        .ok_or("商店发布记录尚未缓存，请先刷新商店目录")?;
    let (kind, raw_id) = super::parse_source_key(id)?;
    let remote = cached
        .iter()
        .find(|p| p.kind == kind && p.id.eq_ignore_ascii_case(&raw_id))
        .or_else(|| {
            let repo = repo?;
            cached
                .iter()
                .find(|p| p.kind == kind && super::same_repo_identity(&p.repo, repo))
        })
        .cloned()
        .map(StorePlugin::from);
    let local = if kind == source_build::SourceKind::Plugin {
        read_store_plugin(&root.join("plugins_store").join(&raw_id), &raw_id)?
    } else {
        None
    };
    if remote.is_some() && local.is_some() {
        return Err("本地与远端商店插件 ID 冲突".into());
    }
    Ok(remote.or(local))
}

pub(crate) async fn refresh_git(state: &OperationContext, id: &str) -> OpResult<String> {
    async {
        if super::parse_source_key(id).is_err() {
            return Err(OpError::invalid("插件 ID 无效"));
        }
        jobs::source_root()?;
        let _guard = source_build::operation_lock()
            .try_lock_owned()
            .map_err(|_| OpError::conflict("已有源码操作正在运行，请稍后刷新"))?;
        let target = plugin_target(id).map_err(OpError::invalid)?;
        independent_repository(&target)
            .await
            .map_err(OpError::conflict)?;
        let repo = origin(&target).await?;
        let cfg = state.config.snapshot().await;
        if find_store_plugin(id, &cfg.plugin_store)
            .await?
            .filter(|p| !p.repo_url.is_empty())
            .is_some_and(|p| !super::same_store_repo(&repo, &p.repo_url))
        {
            return Err(OpError::conflict(
                "已安装插件的仓库与商店发布记录不同，已停止刷新",
            ));
        }
        let network = super::source_network(&cfg.plugin_store);
        run_git_with_network(
            &target,
            &["fetch", "--tags", "--no-recurse-submodules", "origin"],
            &network,
        )
        .await
        .map_err(OpError::upstream)?;
        Ok("Git 版本记录已刷新，插件源码未切换".to_string())
    }
    .await
}

pub(crate) async fn history_by_name(
    state: &OperationContext,
    name: &str,
    query: &HistoryQuery,
) -> OpResult<GitHistory> {
    let source = source_build::running_manifest()
        .into_iter()
        .find(|source| source.runtime_name.as_deref() == Some(name))
        .ok_or_else(|| OpError::missing("运行插件没有可对应的源码版本记录"))?;
    history_view(state, &source.id, query).await
}

/// 读取 Nuono 框架源码仓库自身的 Git 分支、标签与提交历史。
pub(crate) async fn framework_history_view(
    _state: &OperationContext,
    query: &HistoryQuery,
) -> OpResult<GitHistory> {
    let root = match jobs::source_root() {
        Ok(root) => root,
        Err(error) => {
            return Ok(GitHistory {
                plugin_id: "nuono".into(),
                available: false,
                reason: Some(error.to_string()),
                repo_url: None,
                branch: None,
                source_commit: None,
                running_commit: None,
                source_version: None,
                running_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                pending_restart: false,
                dirty: false,
                can_switch: false,
                switch_limitation: Some(error.to_string()),
                behind_count: None,
                latest_commit: None,
                latest_subject: None,
                latest_date: None,
                refs: Vec::new(),
                commits: Vec::new(),
                offset: query.offset,
                next_offset: None,
                reference: None,
            });
        }
    };
    let mut view = local_history_inner("nuono", &root, None, query, true).await?;
    view.running_version = Some(env!("CARGO_PKG_VERSION").to_string());
    if !view.available {
        return Ok(view);
    }
    view.pending_restart = view
        .source_version
        .as_deref()
        .is_some_and(|version| version != env!("CARGO_PKG_VERSION"));
    let limitation = if !jobs::tool_exists("git") || !jobs::tool_exists("cargo") {
        Some("切换框架版本需要 Git 和 Cargo".into())
    } else if view.dirty {
        Some("Nuono 源码存在未提交的本地修改，请先提交或清理后再切换版本".into())
    } else {
        None
    };
    view.can_switch = limitation.is_none();
    view.switch_limitation = limitation;
    Ok(view)
}

/// 刷新 Nuono 框架仓库的远程分支与标签，不改动当前工作区提交。
pub(crate) async fn refresh_framework_git(state: &OperationContext) -> OpResult<String> {
    let root = jobs::source_root()?;
    let _guard = source_build::operation_lock()
        .try_lock_owned()
        .map_err(|_| OpError::conflict("已有源码操作正在运行，请稍后刷新"))?;
    independent_repository(&root)
        .await
        .map_err(OpError::conflict)?;
    let _ = origin(&root).await?;
    let cfg = state.config.snapshot().await;
    let network = super::source_network(&cfg.plugin_store);
    run_git_with_network(
        &root,
        &["fetch", "--tags", "--no-recurse-submodules", "origin"],
        &network,
    )
    .await
    .map_err(OpError::upstream)?;
    Ok("Nuono 框架远程分支与标签已刷新，当前源码未切换".to_string())
}
