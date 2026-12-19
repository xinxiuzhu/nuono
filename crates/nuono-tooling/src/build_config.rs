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
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

/// 构造用于宿主应用构建与发行校验的 Cargo 命令，按目标仓库的 `rust-toolchain.toml` 重新选择工具链。
pub fn cargo_command() -> Result<Command> {
    cargo_command_for(OsStr::new("cargo"), |key| std::env::var_os(key))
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
    Ok(build_environment_fingerprint_entries_from(
        &config, &env_map,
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

pub(crate) fn build_environment_fingerprint_entries_from(
    configured: &BuildConfig,
    environment: &std::collections::BTreeMap<OsString, OsString>,
) -> Vec<(String, String)> {
    let lookup = |key: &str| environment.get(OsStr::new(key)).cloned();
    let context = inspect_rustup(OsStr::new("cargo"), &lookup);
    let mut entries = Vec::new();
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
    for (env_key, configured_value) in [
        (
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            configured.opt_level.as_deref(),
        ),
        ("CARGO_PROFILE_RELEASE_LTO", configured.lto.as_deref()),
        ("CARGO_PROFILE_RELEASE_DEBUG", configured.debug.as_deref()),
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
    for (env_key, configured) in [
        (
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            config.opt_level.as_deref(),
        ),
        ("CARGO_PROFILE_RELEASE_LTO", config.lto.as_deref()),
        ("CARGO_PROFILE_RELEASE_DEBUG", config.debug.as_deref()),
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
