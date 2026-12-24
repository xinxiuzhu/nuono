//! 读取本地启动配置中的构建偏好，并应用到 Cargo 子进程环境变量。
use anyhow::{Context, Result};
use nuono_domain::deployment::BuildConfig;
use serde::Deserialize;

pub(crate) fn load_build_config(path: &Path) -> Result<BuildConfig> {
    let content = match std::fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BuildConfig::default());
        }
        Err(error) => anyhow::bail!("读取 {} 失败: {error}", path.display()),
    };
    if content.trim().is_empty() {
        return Ok(BuildConfig::default());
    }
    #[derive(Default, Deserialize)]
    struct BootstrapBuild {
        #[serde(default)]
        build: BuildConfig,
    }
    let build = toml::from_str::<BootstrapBuild>(&content)
        .map(|config| config.build)
        .map_err(|error| anyhow::anyhow!("解析 {} 失败: {error}", path.display()))?;
    if let Err(errors) = build.validate() {
        anyhow::bail!(
            "{} 的 [build] 配置无效：{}",
            path.display(),
            errors.join("；")
        );
    }
    Ok(build)
}

/// 读取 `NUONO_DATABASE_URL`、`NUONO_DATABASE_URL_FILE` 或 `nuono.toml [database].url`，
/// 供源码启动按需决定编译 `sqlite` 还是 `postgres` 驱动；读取失败或未配置时返回 `None`（回退默认 SQLite）。
pub(crate) fn load_database_url(path: &Path) -> Option<String> {
    if let Ok(value) = std::env::var("NUONO_DATABASE_URL") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(file_path) = std::env::var("NUONO_DATABASE_URL_FILE")
        && let Ok(content) = std::fs::read_to_string(file_path.trim())
    {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let content = std::fs::read_to_string(path).ok()?;
    #[derive(Default, Deserialize)]
    struct BootstrapDatabase {
        #[serde(default)]
        database: DatabaseUrlSection,
    }
    #[derive(Default, Deserialize)]
    struct DatabaseUrlSection {
        #[serde(default)]
        url: Option<String>,
    }
    toml::from_str::<BootstrapDatabase>(&content)
        .ok()
        .and_then(|cfg| cfg.database.url)
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
}

/// 解析本次应用构建应启用的 `nuono-server` 数据库驱动特性列表。
///
/// - `database = "sqlite"` / `"postgres"` / `"all"`：显式固定驱动集合。
/// - 未填或 `database = "auto"`：导出发行包（`portable_all_default = true`）默认包含双驱动，
///   本地源码启动按目标 `database_url` 仅编译实际使用的单驱动以节省编译内存与时间。
pub(crate) fn resolve_database_features(
    configured: &BuildConfig,
    database_url: Option<&str>,
    portable_all_default: bool,
) -> Vec<&'static str> {
    match configured.database.as_deref().unwrap_or("auto") {
        "sqlite" => vec!["sqlite"],
        "postgres" => vec!["postgres"],
        "all" => vec!["postgres", "sqlite"],
        _ => {
            if portable_all_default {
                vec!["postgres", "sqlite"]
            } else if database_url.is_some_and(|url| {
                let lower = url.trim().to_ascii_lowercase();
                lower.starts_with("postgres://") || lower.starts_with("postgresql://")
            }) {
                vec!["postgres"]
            } else {
                vec!["sqlite"]
            }
        }
    }
}
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

/// 实际用于源码编译与重启的构建前端（标准 Cargo 或兼容 Cargo CLI 的 Forge）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildToolKind {
    Cargo,
    Forge,
}

impl BuildToolKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Forge => "forge",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Cargo => "Cargo",
            Self::Forge => "Forge",
        }
    }
}

/// 构造用于宿主应用构建与发行校验的 Cargo 命令，按目标仓库的 `rust-toolchain.toml` 重新选择工具链。
pub fn cargo_command() -> Result<Command> {
    cargo_command_for(OsStr::new("cargo"), |key| std::env::var_os(key))
}

/// 根据 `NUONO_BUILD_TOOL`、`nuono.toml [build].tool`、当前进程环境与编译期记录，
/// 自动选择 `forge` 或 `cargo` 执行源码构建。
pub fn build_tool_command(config_path: &Path) -> Result<(Command, BuildToolKind)> {
    let config = load_build_config(config_path)?;
    build_tool_command_for(
        &config,
        OsStr::new("cargo"),
        env!("NUONO_BUILD_TOOL"),
        |key| std::env::var_os(key),
    )
}

/// 为启动器重启构造构建与运行命令：优先沿用当前识别到的 Forge，否则回退到指定的 Cargo 入口。
#[cfg(unix)]
pub(crate) fn build_tool_command_for_restart(
    config_path: &Path,
    fallback_cargo: &OsStr,
) -> Result<(Command, BuildToolKind)> {
    let config = load_build_config(config_path)?;
    build_tool_command_for(&config, fallback_cargo, env!("NUONO_BUILD_TOOL"), |key| {
        std::env::var_os(key)
    })
}

/// 检查当前环境下是否具备可用的源码构建工具（Cargo 或已识别/配置的 Forge）。
pub fn has_build_tool(config_path: &Path) -> bool {
    let Ok(config) = load_build_config(config_path) else {
        return false;
    };
    let lookup = |key: &str| std::env::var_os(key);
    if resolve_forge_program(&config, env!("NUONO_BUILD_TOOL"), &lookup)
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    lookup("CARGO").is_some_and(|path| Path::new(&path).is_file())
        || find_executable_in_path("cargo", &lookup).is_some()
}

fn is_forge_binary_name(value: &OsStr) -> bool {
    Path::new(value)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("forge"))
}

fn is_forge_wrapper(value: &OsStr) -> bool {
    Path::new(value)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| {
            let lower = stem.to_ascii_lowercase();
            lower == "forge" || lower.starts_with("forge-")
        })
}

fn find_executable_in_path(
    name: &str,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = environment("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(&filename))
        .find(|candidate| candidate.is_file())
}

fn find_forge_executable(environment: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    for key in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO"] {
        if let Some(value) = environment(key)
            && is_forge_binary_name(&value)
        {
            let candidate = PathBuf::from(&value);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(found) = find_executable_in_path("forge", environment) {
        return Some(found);
    }
    let filename = format!("forge{}", std::env::consts::EXE_SUFFIX);
    let home = environment("HOME")
        .or_else(|| environment("USERPROFILE"))
        .map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(forge_home) = environment("FORGE_HOME").map(PathBuf::from) {
        candidates.push(forge_home.join("bin").join(&filename));
    }
    if let Some(home) = &home {
        candidates.push(home.join(".forge").join("bin").join(&filename));
    }
    if let Some(cargo_home) = environment("CARGO_HOME").map(PathBuf::from) {
        candidates.push(cargo_home.join("bin").join(&filename));
    }
    if let Some(home) = &home {
        candidates.push(home.join(".cargo").join("bin").join(&filename));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn runtime_env_uses_forge(environment: &impl Fn(&str) -> Option<OsString>) -> bool {
    for key in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO"] {
        if environment(key).is_some_and(|value| is_forge_wrapper(&value)) {
            return true;
        }
    }
    if environment("FORGE_BACKEND").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    for key in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        if environment(key)
            .is_some_and(|value| value.to_string_lossy().contains("rustc_codegen_forge"))
        {
            return true;
        }
    }
    false
}

fn requested_tool_mode(
    configured: &BuildConfig,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<String> {
    if let Some(raw) = environment("NUONO_BUILD_TOOL") {
        let mode = raw.to_string_lossy().trim().to_ascii_lowercase();
        if !mode.is_empty() {
            if !matches!(mode.as_str(), "auto" | "cargo" | "forge") {
                anyhow::bail!(
                    "环境变量 NUONO_BUILD_TOOL 无效：{mode}（仅支持 auto / cargo / forge）"
                );
            }
            return Ok(mode);
        }
    }
    Ok(configured.tool.as_deref().unwrap_or("auto").to_string())
}

fn resolve_forge_program(
    configured: &BuildConfig,
    compiled_tool: &str,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<Option<PathBuf>> {
    match requested_tool_mode(configured, environment)?.as_str() {
        "cargo" => Ok(None),
        "forge" => find_forge_executable(environment)
            .map(Some)
            .context("已指定使用 Forge 构建，但未找到 forge 可执行文件，请检查 PATH 或 FORGE_HOME"),
        _ => {
            if runtime_env_uses_forge(environment) || compiled_tool == "forge" {
                Ok(find_forge_executable(environment))
            } else {
                Ok(None)
            }
        }
    }
}

pub(crate) fn build_tool_command_for(
    configured: &BuildConfig,
    fallback_cargo: &OsStr,
    compiled_tool: &str,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<(Command, BuildToolKind)> {
    if let Some(forge) = resolve_forge_program(configured, compiled_tool, &environment)? {
        let context = inspect_rustup(fallback_cargo, &environment);
        let mut command = Command::new(forge);
        if context.uses_rustup {
            apply_rustup_unpin(&mut command, &context, &environment)?;
        }
        // 外层 `forge run` 会把自身写入 `RUSTC_WRAPPER` 传递给子进程；
        // 再次调用顶层 `forge` 前先清除自指包装器，交由新一轮 `forge` 自行配置，同时保留 sccache 等其他包装器。
        for key in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
            if environment(key).is_some_and(|value| is_forge_wrapper(&value)) {
                command.env_remove(key);
            }
        }
        return Ok((command, BuildToolKind::Forge));
    }
    Ok((
        cargo_command_for(fallback_cargo, environment)?,
        BuildToolKind::Cargo,
    ))
}

/// 构造用于探测当前有效编译器的 `rustc` 命令，复用与 `cargo_command` 相同的工具链解除锁定规则。
pub(crate) fn rustc_command() -> Result<Command> {
    rustc_command_for(|key| std::env::var_os(key))
}

struct RustupContext {
    cargo_home: Option<PathBuf>,
    old_bins: Vec<PathBuf>,
    uses_rustup: bool,
}

fn inspect_rustup(
    program: &OsStr,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> RustupContext {
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let is_bare_cargo = program == OsStr::new("cargo") || program == OsStr::new(&cargo_name);
    let home = environment("HOME")
        .or_else(|| environment("USERPROFILE"))
        .map(PathBuf::from);
    let cargo_home = environment("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".cargo")));
    let rustup_home = environment("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".rustup")));
    let proxy = cargo_home
        .as_ref()
        .map(|home| home.join("bin").join(&cargo_name));
    let is_proxy = proxy.as_deref() == Some(Path::new(program));
    let toolchains = rustup_home.map(|home| home.join("toolchains"));
    let inherited_toolchain = environment("RUSTUP_TOOLCHAIN");
    let inherited_cargo = (is_bare_cargo || is_proxy)
        .then(|| environment("CARGO"))
        .flatten();
    let direct_bin = toolchain_bin_of(Path::new(program), toolchains.as_deref()).or_else(|| {
        inherited_cargo
            .as_deref()
            .and_then(|value| toolchain_bin_of(Path::new(value), toolchains.as_deref()))
    });
    let uses_rustup = direct_bin.is_some()
        || is_proxy
        || (is_bare_cargo
            && (inherited_toolchain.is_some()
                || inherited_cargo
                    .as_deref()
                    .is_some_and(|value| proxy.as_deref() == Some(Path::new(value)))));
    let mut old_bins = Vec::new();
    if let Some(bin) = direct_bin {
        old_bins.push(bin);
    }
    if let (Some(toolchains), Some(toolchain)) = (toolchains.as_deref(), inherited_toolchain) {
        let bin = toolchains.join(toolchain).join("bin");
        if !old_bins.contains(&bin) {
            old_bins.push(bin);
        }
    }
    RustupContext {
        cargo_home,
        old_bins,
        uses_rustup,
    }
}

fn is_old_toolchain_binary(value: &OsStr, old_bins: &[PathBuf]) -> bool {
    Path::new(value)
        .parent()
        .is_some_and(|parent| old_bins.iter().any(|bin| bin == parent))
}

fn apply_rustup_unpin(
    command: &mut Command,
    context: &RustupContext,
    environment: &impl Fn(&str) -> Option<OsString>,
) -> Result<()> {
    command.env_remove("CARGO").env_remove("RUSTUP_TOOLCHAIN");
    if !context.old_bins.is_empty() {
        for key in ["RUSTC", "RUSTDOC"] {
            if environment(key)
                .is_some_and(|value| is_old_toolchain_binary(&value, &context.old_bins))
            {
                command.env_remove(key);
            }
        }
        if let Some(path) = environment("PATH") {
            let paths = std::env::split_paths(&path)
                .filter(|entry| !context.old_bins.iter().any(|bin| bin == entry));
            command.env(
                "PATH",
                std::env::join_paths(paths).context("重建 Cargo 搜索路径失败")?,
            );
        }
    }
    Ok(())
}

/// 当父进程由 `cargo run` 拉起并锁定在某个 rustup 工具链时，切回 rustup 代理入口并清除旧工具链环境变量。
/// 非 rustup 自定义 Cargo 路径、自定义 `RUSTC`/`RUSTDOC` 以及全局构建配置（如 `RUSTC_WRAPPER`）均保持原样。
pub(crate) fn cargo_command_for(
    program: &OsStr,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<Command> {
    let context = inspect_rustup(program, &environment);
    if !context.uses_rustup {
        return Ok(Command::new(program));
    }

    // Cargo 启动子进程时会把具体工具链下的路径和 `RUSTUP_TOOLCHAIN` 导出到环境变量中。
    // 清除这些旧工具链锁定并重新走 rustup 代理入口，确保常驻进程在仓库 `rust-toolchain.toml`
    // 更新后无需先重启，也能按最新工具链执行构建或守护重启。
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let proxy = context
        .cargo_home
        .as_ref()
        .map(|home| home.join("bin").join(&cargo_name))
        .filter(|path| path.is_file());
    let mut command = Command::new(proxy.as_deref().unwrap_or_else(|| Path::new("cargo")));
    apply_rustup_unpin(&mut command, &context, &environment)?;
    Ok(command)
}

pub(crate) fn rustc_command_for(environment: impl Fn(&str) -> Option<OsString>) -> Result<Command> {
    let context = inspect_rustup(OsStr::new("cargo"), &environment);
    let custom_rustc = environment("RUSTC").filter(|value| {
        !value.is_empty()
            && (!context.uses_rustup || !is_old_toolchain_binary(value, &context.old_bins))
    });
    if let Some(rustc) = custom_rustc {
        let mut command = Command::new(rustc);
        if context.uses_rustup {
            apply_rustup_unpin(&mut command, &context, &environment)?;
        }
        return Ok(command);
    }
    if !context.uses_rustup {
        return Ok(Command::new("rustc"));
    }
    let rustc_name = format!("rustc{}", std::env::consts::EXE_SUFFIX);
    let proxy = context
        .cargo_home
        .as_ref()
        .map(|home| home.join("bin").join(&rustc_name))
        .filter(|path| path.is_file());
    let mut command = Command::new(proxy.as_deref().unwrap_or_else(|| Path::new("rustc")));
    apply_rustup_unpin(&mut command, &context, &environment)?;
    Ok(command)
}

/// 采集真正会影响 Cargo 编译产物字节的规范化构建配置与环境变量，
/// 排除代理、并发数以及外层 `cargo run` 注入的包级环境变量，避免误触发重建。
pub(crate) fn build_environment_fingerprint_entries(
    config_path: &Path,
) -> Result<Vec<(String, String)>> {
    let config = load_build_config(config_path)?;
    let env_map: std::collections::BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    Ok(build_environment_fingerprint_entries_with_tool(
        &config,
        &env_map,
        env!("NUONO_BUILD_TOOL"),
    ))
}

fn is_build_affecting_env(key: &str) -> bool {
    matches!(
        key,
        "RUSTFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "CARGO_BUILD_RUSTFLAGS"
            | "CARGO_BUILD_TARGET"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "RUSTC_LINKER"
            | "NUONO_CARGO_OFFLINE"
    ) || key.starts_with("CARGO_PROFILE_")
        || (key.starts_with("CARGO_TARGET_")
            && key != "CARGO_TARGET_DIR"
            && key != "CARGO_TARGET_TMPDIR")
}

#[cfg(test)]
pub(crate) fn build_environment_fingerprint_entries_from(
    configured: &BuildConfig,
    environment: &std::collections::BTreeMap<OsString, OsString>,
) -> Vec<(String, String)> {
    build_environment_fingerprint_entries_with_tool(configured, environment, "cargo")
}

pub(crate) fn build_environment_fingerprint_entries_with_tool(
    configured: &BuildConfig,
    environment: &std::collections::BTreeMap<OsString, OsString>,
    compiled_tool: &str,
) -> Vec<(String, String)> {
    let lookup = |key: &str| environment.get(OsStr::new(key)).cloned();
    let context = inspect_rustup(OsStr::new("cargo"), &lookup);
    let active_tool = match resolve_forge_program(configured, compiled_tool, &lookup) {
        Ok(Some(_)) => BuildToolKind::Forge,
        _ => BuildToolKind::Cargo,
    };
    let mut entries = Vec::new();
    entries.push((
        "NUONO_BUILD_TOOL".to_string(),
        active_tool.as_str().to_string(),
    ));
    if let Some(value) = lookup("CARGO_INCREMENTAL") {
        entries.push((
            "CARGO_INCREMENTAL".to_string(),
            value.to_string_lossy().into_owned(),
        ));
    } else if let Some(value) = lookup("CARGO_BUILD_INCREMENTAL") {
        entries.push((
            "CARGO_BUILD_INCREMENTAL".to_string(),
            value.to_string_lossy().into_owned(),
        ));
    } else {
        entries.push((
            "CARGO_INCREMENTAL".to_string(),
            if configured.incremental { "1" } else { "0" }.to_string(),
        ));
    }

    // `nuono.toml` 中会影响最终编译产物字节的 profile 覆盖项（外部环境变量优先，避免重复记录）。
    let codegen_units = configured.codegen_units.map(|value| value.to_string());
    for (env_key, configured_value) in [
        (
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            configured.opt_level.as_deref(),
        ),
        ("CARGO_PROFILE_RELEASE_LTO", configured.lto.as_deref()),
        ("CARGO_PROFILE_RELEASE_DEBUG", configured.debug.as_deref()),
        (
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
            codegen_units.as_deref(),
        ),
    ] {
        if lookup(env_key).is_none()
            && let Some(value) = configured_value
        {
            entries.push((env_key.to_string(), value.to_string()));
        }
    }

    if let Some(rustc) = lookup("RUSTC")
        && (!context.uses_rustup || !is_old_toolchain_binary(&rustc, &context.old_bins))
    {
        entries.push(("RUSTC".to_string(), rustc.to_string_lossy().into_owned()));
    }

    for (key, value) in environment {
        if is_package_environment(key) {
            continue;
        }
        let Some(name) = key.to_str() else {
            continue;
        };
        if is_build_affecting_env(name) {
            // 使用 Forge 时，我们会在调用顶层 `forge` 前剥离其自指的 `RUSTC_WRAPPER`；
            // 这里同步归一化，确保 `forge run` 与直接运行 `./target/.../nuono` 产生一致的构建指纹。
            if active_tool == BuildToolKind::Forge
                && matches!(name, "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER")
                && is_forge_wrapper(value)
            {
                continue;
            }
            entries.push((name.to_string(), value.to_string_lossy().into_owned()));
        }
    }
    entries.sort();
    entries
}

fn toolchain_bin_of(program: &Path, toolchains: Option<&Path>) -> Option<PathBuf> {
    let toolchains = toolchains?;
    let bin = program.parent()?;
    (bin.file_name() == Some(OsStr::new("bin"))
        && bin.parent().and_then(Path::parent) == Some(toolchains))
    .then(|| bin.to_path_buf())
}

pub fn apply(command: &mut Command, config_path: &Path) -> Result<&'static str> {
    let config = load_build_config(config_path)?;
    clear_parent_package_environment(command, std::env::vars_os().map(|(key, _)| key));
    apply_build_profile_overrides(command, &config, |key| std::env::var_os(key));
    Ok(apply_overrides(
        command,
        config.incremental,
        std::env::var_os("CARGO_INCREMENTAL"),
        std::env::var_os("CARGO_BUILD_INCREMENTAL"),
    ))
}

fn command_has_env(command: &Command, target: &str) -> bool {
    command
        .get_envs()
        .any(|(key, value)| key == OsStr::new(target) && value.is_some())
}

fn apply_build_profile_overrides(
    command: &mut Command,
    config: &BuildConfig,
    environment: impl Fn(&str) -> Option<OsString>,
) {
    if let Some(jobs) = config.jobs
        && environment("CARGO_BUILD_JOBS").is_none()
        && !command_has_env(command, "CARGO_BUILD_JOBS")
    {
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
    let codegen_units = config.codegen_units.map(|value| value.to_string());
    for (env_key, configured) in [
        (
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            config.opt_level.as_deref(),
        ),
        ("CARGO_PROFILE_RELEASE_LTO", config.lto.as_deref()),
        ("CARGO_PROFILE_RELEASE_DEBUG", config.debug.as_deref()),
        (
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
            codegen_units.as_deref(),
        ),
    ] {
        if let Some(value) = configured
            && environment(env_key).is_none()
            && !command_has_env(command, env_key)
        {
            command.env(env_key, value);
        }
    }
}

fn is_package_environment(key: &OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };
    matches!(
        key,
        "OUT_DIR"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_MANIFEST_LINKS"
            | "CARGO_CRATE_NAME"
            | "CARGO_BIN_NAME"
            | "CARGO_PRIMARY_PACKAGE"
            | "CARGO_TARGET_TMPDIR"
    ) || [
        "CARGO_PKG_",
        "CARGO_FEATURE_",
        "CARGO_CFG_",
        "CARGO_BIN_EXE_",
        "DEP_",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

pub fn clear_parent_package_environment(
    command: &mut Command,
    inherited_keys: impl IntoIterator<Item = OsString>,
) {
    // 通过 `cargo run` 启动时，父进程环境变量中会带有启动器自身的包元数据和 `OUT_DIR`。
    // Cargo 计算构建指纹时会记录被 `build.rs` 读取的环境变量；如果不清理这些变量，
    // 直接运行二进制与通过 `cargo run` 启动就会互相使对方的增量构建缓存失效。
    // 此处保留全局构建输入（如 `RUSTFLAGS`、`CARGO_BUILD_*`、target 配置、工具链和 jobserver），
    // 仅剔除父级 Cargo 注入的单包级别环境变量。
    let keys: Vec<_> = inherited_keys
        .into_iter()
        .chain(command.get_envs().map(|(key, _)| key.to_owned()))
        .filter(|key| is_package_environment(key))
        .collect();
    for key in keys {
        command.env_remove(key);
    }
}

fn apply_overrides(
    command: &mut Command,
    configured: bool,
    incremental: Option<OsString>,
    build_incremental: Option<OsString>,
) -> &'static str {
    let (key, value, label) = if let Some(value) = incremental {
        let label = if value == "1" {
            "开启（环境变量）"
        } else if value == "0" {
            "关闭（环境变量）"
        } else {
            "由环境变量指定"
        };
        ("CARGO_INCREMENTAL", value, label)
    } else if let Some(value) = build_incremental {
        let label = if value == "true" {
            "开启（环境变量）"
        } else if value == "false" {
            "关闭（环境变量）"
        } else {
            "由环境变量指定"
        };
        ("CARGO_BUILD_INCREMENTAL", value, label)
    } else {
        (
            "CARGO_INCREMENTAL",
            OsString::from(if configured { "1" } else { "0" }),
            if configured { "开启" } else { "关闭" },
        )
    };
    command.env(key, value);
    label
}

#[cfg(test)]
#[path = "../tests/unit/build_config/tests.rs"]
mod tests;
