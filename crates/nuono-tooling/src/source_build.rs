//! 将宿主与当前已安装的源码插件、适配器统一编译链接为单个本地应用可执行文件。
//!
//! 调用方负责管理宿主权限校验与进程生命周期策略。若需同时获取两个锁，必须先获取 `operation_lock`
//! 再获取 `application_lock`。启动恢复（`recover_before_build`）必须在获取 `application_lock` 或扫描扩展目录之前执行。
//! 所有构建函数均要求调用方已持有 `application_lock`；候选产物在发布时还会再次核对源码指纹与二进制哈希。
//! 取消构建时会强杀所属子进程组，同时保留构建日志供排障恢复。

use anyhow::{Context, Result, ensure};

// 通过 `include_str!` 内嵌构建辅助源码，确保辅助脚本变更时 Cargo 也会自动重编启动器；
// 生成的应用工程会写入同一份辅助脚本，并读取应用自身独立的 `Cargo.lock`。
const BUILD_METADATA_HELPER: &str = include_str!("../build_support.rs");
const BUILD_PROFILE_HELPER: &str = include_str!("../build_profile.rs");
const APPLICATION_BUILD_SCRIPT: &str = "mod build_support;\nfn main() { build_support::emit_build_metadata(\"nuono_server::BuildMetadata\", \"nuono_server::BuildDependencyMetadata\"); }\n";
mod artifacts;
mod cargo_build;
mod fingerprint;
mod icons;
pub use artifacts::{
    BuildArtifact, Publication, ReusedPublication, durable_json, export_validated_candidate,
    hash_file, maintain_artifacts, maintain_artifacts_cancellable, protected_job_ids,
    public_binary, read_publication, recover_publications, rollback_candidate, same_artifact,
    same_sources, try_reuse_published_binary, verify_publication,
};
pub use cargo_build::{BuildFailure, FailedExtension};
pub use fingerprint::workspace_source_fingerprint;

mod discovery;
mod process;
#[cfg(test)]
mod tests;
pub(crate) use discovery::apply_local_sdk_patches;
use discovery::generate_with_sources;
pub use discovery::{
    canonical_package_name, extensions, manifest_declared_id, manifest_kind, plugins,
    validate_adapter_manifest,
};
#[cfg(test)]
use discovery::{discover_workspace_patch_crates, generate};
#[cfg(all(test, unix))]
use process::stop_child;
#[cfg(test)]
use process::strip_verbatim_wide;
pub use process::{BuildOutput, external_path, run_logged, shutdown_operations, target_dir};
use process::{CommandLifecycle, run_logged_with_outputs, write_if_changed};
/// 暂禁编译标记文件：存在该文件的源码扩展将跳过编译链接，但完整保留源码与业务数据。
pub const DISABLED_MARKER: &str = ".nuono-disabled";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DisabledMarkerPayload {
    reason: String,
    disabled_at: String,
}

/// 判断源码扩展目录是否已被暂时隔离（跳过编译）。
#[must_use]
pub fn is_source_disabled(dir: &Path) -> bool {
    dir.join(DISABLED_MARKER).is_file()
}

/// 读取源码扩展被暂时隔离的原因说明。
#[must_use]
pub fn disabled_source_reason(dir: &Path) -> Option<String> {
    let content = fs::read_to_string(dir.join(DISABLED_MARKER)).ok()?;
    if let Ok(payload) = serde_json::from_str::<DisabledMarkerPayload>(&content) {
        let reason = payload.reason.trim();
        return (!reason.is_empty()).then(|| reason.to_owned());
    }
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 为不兼容扩展写入暂禁编译标记（保留源码、配置与数据目录）。
pub fn disable_source(dir: &Path, reason: &str) -> Result<()> {
    let payload = DisabledMarkerPayload {
        reason: reason.trim().to_owned(),
        disabled_at: chrono::Utc::now().to_rfc3339(),
    };
    durable_json(&dir.join(DISABLED_MARKER), &payload)
}

/// 移除扩展的暂禁编译标记，恢复参与统一构建。
pub fn enable_source(dir: &Path) -> Result<()> {
    let marker = dir.join(DISABLED_MARKER);
    match fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("无法移除暂禁标记: {}", marker.display())),
    }
}
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, LazyLock, RwLock},
    time::{Duration, Instant},
};

/// 源码变更操作与后台产物维护任务在完整执行周期内共用的互斥锁。
pub fn operation_lock() -> Arc<tokio::sync::Mutex<()>> {
    static LOCK: LazyLock<Arc<tokio::sync::Mutex<()>>> =
        LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(())));
    LOCK.clone()
}

/// 清理外部继承的 `GIT_*` 环境变量，确保 Git 命令始终按显式传入的工作目录解析仓库。
pub fn configure_git_command(command: &mut Command) {
    command.env("GIT_NO_LAZY_FETCH", "1");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        command.env_remove(variable);
    }
}

/// 源码拉取与构建子进程的独立网络配置。
///
/// 仅注入到 Git 与 Cargo 子进程中，绝不修改主进程环境变量或本地仓库 `.git/config`，
/// 从而避免为更新开启全局代理而影响 QQ / 平台适配器通信。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceNetwork {
    pub github_mirror: Option<String>,
    pub proxy_url: Option<String>,
}

impl SourceNetwork {
    pub fn effective_github_mirror(&self) -> Option<&str> {
        self.github_mirror
            .as_deref()
            .map(|url| url.trim().trim_end_matches('/'))
            .filter(|url| !url.is_empty())
    }

    pub fn effective_proxy_url(&self) -> Option<&str> {
        self.proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }

    /// 向 `git` 命令注入临时镜像重写与代理参数（必须在子命令参数之前调用）。
    pub fn apply_git_args(&self, command: &mut Command) {
        if let Some(mirror) = self.effective_github_mirror() {
            command.args([
                "-c",
                &format!("url.{mirror}/https://github.com/.insteadOf=https://github.com/"),
            ]);
        }
        if let Some(proxy) = self.effective_proxy_url() {
            command.args(["-c", &format!("http.proxy={proxy}")]);
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                command.env(key, proxy);
            }
        }
    }

    /// 向 `cargo` 构建子进程注入专用代理与 GitHub 镜像重写环境变量。
    pub fn apply_cargo_env(&self, command: &mut Command) {
        if let Some(proxy) = self.effective_proxy_url() {
            for key in [
                "CARGO_HTTP_PROXY",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "http_proxy",
                "https_proxy",
            ] {
                command.env(key, proxy);
            }
        }
        if let Some(mirror) = self.effective_github_mirror() {
            command
                .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
                .env("GIT_CONFIG_COUNT", "1")
                .env(
                    "GIT_CONFIG_KEY_0",
                    format!("url.{mirror}/https://github.com/.insteadOf"),
                )
                .env("GIT_CONFIG_VALUE_0", "https://github.com/");
        }
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Plugin,
    Adapter,
}

impl SourceKind {
    pub fn directory(self) -> &'static str {
        match self {
            Self::Plugin => "plugins",
            Self::Adapter => "adapters",
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SourcePlugin {
    #[serde(default)]
    pub kind: SourceKind,
    pub id: String,
    pub package: String,
    pub version: String,
    pub commit: Option<String>,
    pub source_hash: String,
    pub runtime_name: Option<String>,
}
static RUNNING: LazyLock<RwLock<Vec<SourcePlugin>>> = LazyLock::new(|| RwLock::new(Vec::new()));
static RUNNING_EXECUTABLE: std::sync::OnceLock<RunningExecutable> = std::sync::OnceLock::new();

struct RunningExecutable {
    path: PathBuf,
    sha256: std::sync::OnceLock<Option<String>>,
}

pub fn register_running_manifest(manifest: &str) {
    if let Ok(value) = serde_json::from_str(manifest) {
        *RUNNING.write().unwrap_or_else(|e| e.into_inner()) = value;
    }
}
/// 记录重启和状态查询使用的程序路径，无需读取程序内容。
pub fn remember_running_executable_path() {
    if RUNNING_EXECUTABLE.get().is_none()
        && let Ok(path) = std::env::current_exe()
    {
        let _ = RUNNING_EXECUTABLE.set(RunningExecutable {
            path: cached_running_path(path),
            sha256: std::sync::OnceLock::new(),
        });
    }
}

/// 在源码发布恢复可能替换入口之前，记录当前运行程序的摘要。
pub fn remember_running_executable() {
    remember_running_executable_path();
    if let Some(executable) = RUNNING_EXECUTABLE.get() {
        executable.sha256.get_or_init(|| {
            #[cfg(target_os = "linux")]
            let path = Path::new("/proc/self/exe");
            #[cfg(not(target_os = "linux"))]
            let path = executable.path.as_path();
            artifacts::hash_file(path).ok()
        });
    }
}
pub fn cached_running_path(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(name) = path.file_name().and_then(|name| name.to_str())
        && let Some(original) = name.strip_suffix(" (deleted)")
        && matches!(
            original,
            "nuono" | "nuono-application" | "nuono-application-candidate"
        )
    {
        return path.with_file_name(original);
    }
    path
}
pub fn running_executable() -> Option<PathBuf> {
    RUNNING_EXECUTABLE
        .get()
        .map(|executable| executable.path.clone())
}
pub fn running_binary_sha256() -> Option<&'static str> {
    RUNNING_EXECUTABLE.get()?.sha256.get()?.as_deref()
}
pub fn register_runtime_name(id: &str, name: &str) {
    if let Some(plugin) = RUNNING
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .iter_mut()
        .find(|p| p.kind == SourceKind::Plugin && p.id == id)
    {
        plugin.runtime_name = Some(name.into());
    }
}
pub fn running_manifest() -> Vec<SourcePlugin> {
    RUNNING.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn running_fingerprint() -> String {
    use sha2::{Digest, Sha256};
    let mut plugins = running_manifest();
    plugins.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    let values: Vec<_> = plugins
        .into_iter()
        .map(|p| (p.kind, p.id, p.package, p.version, p.commit, p.source_hash))
        .collect();
    hex::encode(Sha256::digest(
        serde_json::to_vec(&values).unwrap_or_default(),
    ))
}

pub fn source_identity(path: &Path) -> Result<SourcePlugin> {
    use sha2::{Digest, Sha256};
    fn hash_tree(root: &Path, path: &Path, hasher: &mut Sha256) -> Result<()> {
        let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            if name == ".git"
                || name == "target"
                || name == ".nuono-pin"
                || name == DISABLED_MARKER
                || name == ".DS_Store"
            {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            let file = entry.path();
            if kind.is_dir() {
                hash_tree(root, &file, hasher)?;
            } else if kind.is_file() {
                hasher.update(file.strip_prefix(root)?.to_string_lossy().as_bytes());
                let mut reader = fs::File::open(file)?;
                let mut buffer = [0; 16 * 1024];
                loop {
                    let size = reader.read(&mut buffer)?;
                    if size == 0 {
                        break;
                    }
                    hasher.update(&buffer[..size]);
                }
            }
        }
        Ok(())
    }
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(path.join("Cargo.toml"))?)?;
    // 先校验清单类型，避免对工作区根目录等非插件目录做无意义的整目录哈希扫描。
    let kind = manifest_kind(&manifest)?;
    let mut hasher = Sha256::new();
    hash_tree(path, path, &mut hasher)?;
    let commit = path
        .join(".git")
        .exists()
        .then(|| {
            let mut command = Command::new("git");
            configure_git_command(&mut command);
            command
                .args(["-C", &path.to_string_lossy(), "rev-parse", "HEAD"])
                .output()
                .ok()
        })
        .flatten()
        .filter(|v| v.status.success())
        .map(|v| String::from_utf8_lossy(&v.stdout).trim().to_string());
    Ok(SourcePlugin {
        kind,
        id: path
            .file_name()
            .context("missing plugin directory")?
            .to_string_lossy()
            .into(),
        package: manifest["package"]["name"]
            .as_str()
            .unwrap_or_default()
            .into(),
        version: manifest["package"]["version"]
            .as_str()
            .unwrap_or_default()
            .into(),
        commit,
        source_hash: hex::encode(hasher.finalize()),
        runtime_name: None,
    })
}

struct PreparedApplication {
    selected: Vec<(String, PathBuf)>,
    sources: Vec<SourcePlugin>,
    manifest: String,
    main: String,
    cargo_profile: String,
    profile_directory: String,
}

fn prepare_application(
    root: &Path,
    profile: &str,
    config_path: &Path,
    portable_all_db_default: bool,
) -> Result<PreparedApplication> {
    let build_config = crate::build_config::load_build_config(config_path)?;
    let selected = extensions(root)?;
    let sources = selected
        .iter()
        .map(|(_, path)| source_identity(path))
        .collect::<Result<Vec<_>>>()?;
    let database_url = crate::build_config::load_database_url(config_path);
    let mut host_features = crate::build_config::resolve_database_features(
        &build_config,
        database_url.as_deref(),
        portable_all_db_default,
    );
    if build_config.obscura {
        host_features.push("obscura");
    }
    let (mut manifest, main) = generate_with_sources(root, &selected, &sources, &host_features)?;
    manifest.push_str("\n[[bin]]\nname=\"nuono-application-candidate\"\npath=\"src/main.rs\"\n");
    let cargo_profile = if profile == "debug" {
        "dev".to_string()
    } else {
        profile.to_string()
    };
    let profile_directory = if cargo_profile == "dev" {
        "debug".to_string()
    } else {
        cargo_profile.clone()
    };
    Ok(PreparedApplication {
        selected,
        sources,
        manifest,
        main,
        cargo_profile,
        profile_directory,
    })
}

pub fn build_locked(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
) -> Result<PathBuf> {
    let build_started = Instant::now();
    let preparation = crate::startup_progress::Stage::new("扫描插件和适配器源码并准备应用工程");
    let prepared = prepare_application(root, profile, config_path, false)?;
    let project = lock.target.join("nuono-app");
    if let Some(build_fingerprint) = fingerprint::compute_build_fingerprint(
        root,
        &project,
        &prepared.selected,
        &prepared.manifest,
        &prepared.main,
        &prepared.cargo_profile,
        config_path,
    )? && let Some(reused) = artifacts::try_reuse_published_binary(
        &lock.target,
        &prepared.profile_directory,
        &prepared.sources,
        &build_fingerprint,
    )? {
        ensure!(
            same_sources(&current_sources(root)?, &prepared.sources),
            "校验期间插件源码已变化，未复用程序"
        );
        if reused.deferred_materialized {
            eprintln!(
                "已将待生效构建写入应用入口并跳过重复编译（耗时 {:.2} 秒），准备直接启动",
                build_started.elapsed().as_secs_f64()
            );
        } else {
            eprintln!(
                "工作区源码与扩展均未变化，已发布产物校验通过，跳过 Cargo 构建直接启动（耗时 {:.2} 秒）",
                build_started.elapsed().as_secs_f64()
            );
        }
        preparation.finish();
        return Ok(reused.binary);
    }
    let candidate = build_prepared_application_locked(
        root,
        prepared,
        preparation,
        build_started,
        output,
        lock,
        config_path,
        true,
        &SourceNetwork::default(),
    )?;
    let publication_started = crate::startup_progress::Stage::new("校验源码并发布应用");
    ensure!(
        same_sources(&current_sources(root)?, &candidate.artifact().sources),
        "构建后插件源码已变化，未发布程序"
    );
    let reused = candidate.is_reused();
    let deferred_reuse = candidate.is_deferred_reuse();
    let binary = artifacts::publish_validated_candidate(&lock.target, candidate, None)?;
    if deferred_reuse {
        eprintln!("已将待生效构建写入应用入口，准备启动新版本");
    } else if reused {
        eprintln!("应用产物未变化，校验通过；沿用已发布程序，无需再次复制或备份");
    }
    publication_started.finish();
    Ok(binary)
}

pub struct ApplicationBuildLock {
    pub target: PathBuf,
    _file: fs::File,
}
impl Drop for ApplicationBuildLock {
    fn drop(&mut self) {
        // fork/exec 出的子进程可能会短暂继承该文件描述符；在关闭句柄前显式解锁，避免锁被子进程意外延续。
        let _ = self._file.unlock();
    }
}
pub fn application_lock(root: &Path) -> Result<ApplicationBuildLock> {
    application_lock_mode(root, false)?.context("无法获得应用构建锁")
}
pub fn try_application_lock(root: &Path) -> Result<Option<ApplicationBuildLock>> {
    application_lock_mode(root, true)
}
fn application_lock_mode(root: &Path, nonblocking: bool) -> Result<Option<ApplicationBuildLock>> {
    let target = target_dir(root)?;
    let project = target.join("nuono-app");
    fs::create_dir_all(&project)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(project.join("build.lock"))?;
    if nonblocking {
        if let Err(error) = lock.try_lock() {
            match error {
                std::fs::TryLockError::WouldBlock => return Ok(None),
                std::fs::TryLockError::Error(error) => return Err(error.into()),
            }
        }
    } else {
        lock.lock()?;
    }
    Ok(Some(ApplicationBuildLock {
        target,
        _file: lock,
    }))
}
pub fn current_sources(root: &Path) -> Result<Vec<SourcePlugin>> {
    extensions(root)?
        .into_iter()
        .map(|(_, path)| source_identity(&path))
        .collect()
}
pub fn build_candidate_locked(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
    network: &SourceNetwork,
) -> Result<BuildArtifact> {
    build_candidate_prepared_locked(root, profile, output, lock, config_path, false, network)
        .map(artifacts::ValidatedCandidate::into_artifact)
}

pub fn build_candidate_prepared_locked(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
    reuse: bool,
    network: &SourceNetwork,
) -> Result<artifacts::ValidatedCandidate> {
    build_candidate_prepared_locked_with_db_mode(
        root,
        profile,
        output,
        lock,
        config_path,
        reuse,
        false,
        network,
    )
}

/// 导出可移植发行包专用入口：`build.database` 为默认 `auto` 时同时编译 `sqlite` 与 `postgres` 双驱动。
pub(crate) fn build_release_candidate_locked(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
    reuse: bool,
    network: &SourceNetwork,
) -> Result<artifacts::ValidatedCandidate> {
    build_candidate_prepared_locked_with_db_mode(
        root,
        profile,
        output,
        lock,
        config_path,
        reuse,
        true,
        network,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_candidate_prepared_locked_with_db_mode(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
    reuse: bool,
    portable_all_db_default: bool,
    network: &SourceNetwork,
) -> Result<artifacts::ValidatedCandidate> {
    let build_started = Instant::now();
    let preparation = crate::startup_progress::Stage::new("扫描插件和适配器源码并准备应用工程");
    let prepared = prepare_application(root, profile, config_path, portable_all_db_default)?;
    build_prepared_application_locked(
        root,
        prepared,
        preparation,
        build_started,
        output,
        lock,
        config_path,
        reuse,
        network,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_prepared_application_locked(
    root: &Path,
    prepared: PreparedApplication,
    preparation: crate::startup_progress::Stage,
    build_started: Instant,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
    reuse: bool,
    network: &SourceNetwork,
) -> Result<artifacts::ValidatedCandidate> {
    let target = &lock.target;
    let project = target.join("nuono-app");
    fs::create_dir_all(project.join("src"))?;
    write_if_changed(&project.join("Cargo.toml"), prepared.manifest.as_bytes())?;
    write_if_changed(&project.join("src/main.rs"), prepared.main.as_bytes())?;
    write_if_changed(
        &project.join("build.rs"),
        APPLICATION_BUILD_SCRIPT.as_bytes(),
    )?;
    write_if_changed(
        &project.join("build_support.rs"),
        BUILD_METADATA_HELPER.as_bytes(),
    )?;
    write_if_changed(
        &project.join("build_profile.rs"),
        BUILD_PROFILE_HELPER.as_bytes(),
    )?;
    cargo_build::sync_lockfile(root, &project)?;
    let (mut command, build_tool) = crate::build_config::build_tool_command(config_path)?;
    let incremental = crate::build_config::apply(&mut command, config_path)?;
    network.apply_cargo_env(&mut command);
    let jobs = command
        .get_envs()
        .find_map(|(key, value)| {
            (key == std::ffi::OsStr::new("CARGO_BUILD_JOBS"))
                .then(|| value.map(|v| v.to_string_lossy().into_owned()))
                .flatten()
        })
        .or_else(|| std::env::var("CARGO_BUILD_JOBS").ok())
        .unwrap_or_else(|| "自动（Cargo 配置或可用 CPU）".into());
    eprintln!(
        "构建应用：{} 个已安装源码扩展，构建工具：{}，增量编译：{}，并行任务：{}（配置：{}；正在编译宿主及源码扩展，尚未启动服务）",
        prepared.selected.len(),
        build_tool.display_name(),
        incremental,
        jobs,
        config_path.display()
    );
    command
        .args(["build", "--manifest-path"])
        .arg(external_path(&project.join("Cargo.toml")))
        .args(["--bin", "nuono-application-candidate"])
        .args(["--profile", &prepared.cargo_profile, "--target-dir"])
        .arg(external_path(target))
        // 同样去掉逐字前缀：CreateProcess 的工作目录参数不接受 `\\?\` 形式。
        .current_dir(external_path(root));
    if std::env::var_os("NUONO_CARGO_OFFLINE").is_some() {
        command.arg("--offline");
    }
    preparation.finish();
    let (compilation_stage, compilation_hint) = match build_tool {
        crate::build_config::BuildToolKind::Forge => {
            ("Forge 编译宿主与插件", "Forge 正在编译宿主与插件，请等待")
        }
        crate::build_config::BuildToolKind::Cargo => {
            ("Cargo 编译宿主与插件", "Cargo 正在编译宿主与插件，请等待")
        }
    };
    let compilation =
        crate::startup_progress::Stage::visible_with(compilation_stage, compilation_hint);
    let selected_extensions: Vec<cargo_build::SelectedExtension> = prepared
        .selected
        .iter()
        .zip(prepared.sources.iter())
        .map(|((_, dir), source)| cargo_build::SelectedExtension {
            kind: source.kind,
            id: source.id.clone(),
            package: source.package.clone(),
            dir: dir.clone(),
        })
        .collect();
    let build_timeout = crate::build_config::load_build_config(config_path)?.effective_timeout();
    let binary = cargo_build::run(
        &mut command,
        &project.join("Cargo.toml"),
        selected_extensions,
        output,
        build_timeout,
    )
    .context("应用构建失败")?;
    compilation.finish();
    let validation = crate::startup_progress::Stage::new("校验构建来源并冻结候选产物");
    ensure!(
        same_sources(&prepared.sources, &current_sources(root)?),
        "构建期间插件集合或源码已变化，候选程序未发布"
    );
    // 在 Cargo 更新完生成工程的 Cargo.lock 后计算构建输入指纹，保证与下次重启前校验的锁文件状态一致。
    let build_fingerprint = fingerprint::compute_build_fingerprint(
        root,
        &project,
        &prepared.selected,
        &prepared.manifest,
        &prepared.main,
        &prepared.cargo_profile,
        config_path,
    )?;
    let candidate = artifacts::freeze_candidate_validated(
        target,
        &prepared.profile_directory,
        &binary,
        prepared.sources,
        build_fingerprint,
        reuse,
    )?;
    validation.finish();
    eprintln!(
        "应用编译与候选校验完成（耗时 {:.2} 秒；发布及服务初始化尚未完成）",
        build_started.elapsed().as_secs_f64()
    );
    Ok(candidate)
}
pub fn prepare_job_candidate(
    root: &Path,
    artifact: &BuildArtifact,
    id: &str,
    lock: &ApplicationBuildLock,
) -> Result<Publication> {
    ensure!(
        same_sources(&current_sources(root)?, &artifact.sources),
        "插件源码与构建候选版本不一致，已停止发布"
    );
    artifacts::prepare_publication(&lock.target, artifact, Some(id))
}
pub fn complete_job_candidate(
    root: &Path,
    publication: &Publication,
    lock: &ApplicationBuildLock,
) -> Result<PathBuf> {
    ensure!(
        same_sources(&current_sources(root)?, &publication.artifact.sources),
        "任务提交期间插件源码已变化，未发布程序"
    );
    let binary = artifacts::finish_job_publication(&lock.target, publication)?;
    Ok(binary)
}

/// 检查当前源码工作区与已安装扩展是否需要重新编译，供重启前决定走「先后台预编译再重启」还是「直接秒启」。
pub fn needs_prebuild_locked(
    root: &Path,
    profile: &str,
    lock: &ApplicationBuildLock,
    config_path: &Path,
) -> Result<bool> {
    let prepared = prepare_application(root, profile, config_path, false)?;
    if artifacts::has_pending_publication_journal(&lock.target, &prepared.profile_directory)? {
        // 上次产物发布留有未恢复日志时，必须先交给启动器恢复，不在运行期内叠加新构建。
        return Ok(false);
    }
    let project = lock.target.join("nuono-app");
    let Some(build_fingerprint) = fingerprint::compute_build_fingerprint(
        root,
        &project,
        &prepared.selected,
        &prepared.manifest,
        &prepared.main,
        &prepared.cargo_profile,
        config_path,
    )?
    else {
        return Ok(true);
    };
    Ok(!artifacts::has_reusable_published_binary(
        &lock.target,
        &prepared.profile_directory,
        &prepared.sources,
        &build_fingerprint,
    )?)
}

/// 在服务保持在线期间预编译并发布新版应用产物；若框架工作区源码发生变化，同时在 Unix 下预编译启动器，
/// 使随后触发的重启尽可能缩短停机时间。
pub fn prebuild_for_restart_locked(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
) -> Result<()> {
    let artifact = build_candidate_locked(
        root,
        profile,
        output.clone(),
        lock,
        config_path,
        &SourceNetwork::default(),
    )?;
    if let Err(error) = publish_system_candidate(root, &artifact, lock) {
        let _ = rollback_candidate(&lock.target, &artifact);
        return Err(error);
    }
    #[cfg(unix)]
    prebuild_launcher_if_needed(root, profile, output, lock, config_path)?;
    #[cfg(not(unix))]
    let _ = output;
    Ok(())
}

#[cfg(unix)]
fn prebuild_launcher_if_needed(
    root: &Path,
    profile: &str,
    output: Option<BuildOutput>,
    lock: &ApplicationBuildLock,
    config_path: &Path,
) -> Result<()> {
    let Some(expected) = std::env::var("NUONO_LAUNCHER_WORKSPACE_FINGERPRINT")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    if fingerprint::workspace_source_fingerprint(root)?.as_deref() == Some(expected.as_str()) {
        return Ok(());
    }
    let cargo_profile = if profile == "debug" { "dev" } else { profile };
    let (mut command, _) = crate::build_config::build_tool_command(config_path)?;
    crate::build_config::apply(&mut command, config_path)?;
    command
        .args(["build", "--manifest-path"])
        .arg(external_path(&root.join("Cargo.toml")))
        .args(["--bin", "nuono", "--profile", cargo_profile])
        .current_dir(external_path(root));
    if let Some(executable) = running_executable()
        && let Ok(canonical_target) = lock.target.canonicalize()
        && let Ok(layout) = executable.canonicalize()
        && layout.parent().and_then(|path| path.parent())
            == Some(canonical_target.join(env!("NUONO_BUILD_TARGET")).as_path())
    {
        command.args(["--target", env!("NUONO_BUILD_TARGET")]);
    }
    if std::env::var_os("NUONO_CARGO_OFFLINE").is_some() {
        command.arg("--offline");
    }
    crate::build_config::clear_parent_package_environment(
        &mut command,
        std::env::vars_os().map(|(key, _)| key),
    );
    command.env_remove("CARGO_MAKEFLAGS");
    let build_timeout = crate::build_config::load_build_config(config_path)?.effective_timeout();
    let lifecycle = if output.is_some() {
        CommandLifecycle::Managed {
            timeout: build_timeout,
        }
    } else {
        CommandLifecycle::Foreground
    };
    let sink = output.unwrap_or_else(|| Arc::new(|line| eprintln!("{line}")));
    run_logged_with_outputs(&mut command, sink.clone(), sink, 4096, lifecycle)
        .context("预编译 Nuono 启动器失败")
}

/// 准备并完成系统级全量更新构建的候选产物发布（与单插件任务同样支持运行中入口锁定的延迟发布）。
pub fn publish_system_candidate(
    root: &Path,
    artifact: &BuildArtifact,
    lock: &ApplicationBuildLock,
) -> Result<PathBuf> {
    ensure!(
        same_sources(&current_sources(root)?, &artifact.sources),
        "扩展源码与构建候选版本不一致，已停止发布"
    );
    let publication = artifacts::prepare_publication(&lock.target, artifact, None)?;
    ensure!(
        same_sources(&current_sources(root)?, &publication.artifact.sources),
        "发布期间扩展源码已变化，未发布程序"
    );
    artifacts::finish_job_publication(&lock.target, &publication)
}

pub fn launch(binary: &Path) -> Result<()> {
    let mut command = Command::new(binary);
    command.args(std::env::args_os().skip(1));
    crate::startup_progress::forward_to(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).context("无法启动已构建应用")
    }
    #[cfg(not(unix))]
    {
        let status = command.status().context("无法启动已构建应用")?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

pub const MAX_ICON_BYTES: usize = 512 * 1024;
pub const ICON_FILES: [(&str, &str); 4] = [
    ("icon.svg", "image/svg+xml"),
    ("icon.png", "image/png"),
    ("icon.webp", "image/webp"),
    ("icon.ico", "image/x-icon"),
];
