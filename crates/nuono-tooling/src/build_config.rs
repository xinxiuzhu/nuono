//! 读取本地启动配置中的构建偏好，并应用到 Cargo 子进程环境变量。
use anyhow::{Context, Result};
use serde::Deserialize;
#[derive(Deserialize)]
#[serde(default)]
struct BuildConfig {
    incremental: bool,
}
impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            incremental: nuono_domain::deployment::DEFAULT_BUILD_INCREMENTAL,
        }
    }
}
impl BuildConfig {
    fn load(path: &Path) -> Result<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => anyhow::bail!("读取 {} 失败: {error}", path.display()),
        };
        #[derive(Default, Deserialize)]
        struct BootstrapBuild {
            #[serde(default)]
            build: BuildConfig,
        }
        toml::from_str::<BootstrapBuild>(&content)
            .map(|config| config.build)
            .map_err(|error| anyhow::anyhow!("解析 {} 失败: {error}", path.display()))
    }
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

/// 当父进程由 `cargo run` 拉起并锁定在某个 rustup 工具链时，切回 rustup 代理入口并清除旧工具链环境变量。
/// 非 rustup 自定义 Cargo 路径、自定义 `RUSTC`/`RUSTDOC` 以及全局构建配置（如 `RUSTC_WRAPPER`）均保持原样。
pub(crate) fn cargo_command_for(
    program: &OsStr,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<Command> {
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
    let proxy = cargo_home.map(|home| home.join("bin").join(&cargo_name));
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
    if !uses_rustup {
        return Ok(Command::new(program));
    }

    // Cargo 启动子进程时会把具体工具链下的路径和 `RUSTUP_TOOLCHAIN` 导出到环境变量中。
    // 清除这些旧工具链锁定并重新走 rustup 代理入口，确保常驻进程在仓库 `rust-toolchain.toml`
    // 更新后无需先重启，也能按最新工具链执行构建或守护重启。
    let proxy = proxy.filter(|path| path.is_file());
    let mut command = Command::new(proxy.as_deref().unwrap_or_else(|| Path::new("cargo")));
    command.env_remove("CARGO").env_remove("RUSTUP_TOOLCHAIN");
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
    if !old_bins.is_empty() {
        for key in ["RUSTC", "RUSTDOC"] {
            if environment(key).is_some_and(|value| {
                Path::new(&value)
                    .parent()
                    .is_some_and(|parent| old_bins.iter().any(|bin| bin == parent))
            }) {
                command.env_remove(key);
            }
        }
        if let Some(path) = environment("PATH") {
            let paths = std::env::split_paths(&path)
                .filter(|entry| !old_bins.iter().any(|bin| bin == entry));
            command.env(
                "PATH",
                std::env::join_paths(paths).context("重建 Cargo 搜索路径失败")?,
            );
        }
    }
    Ok(command)
}

fn toolchain_bin_of(program: &Path, toolchains: Option<&Path>) -> Option<PathBuf> {
    let toolchains = toolchains?;
    let bin = program.parent()?;
    (bin.file_name() == Some(OsStr::new("bin"))
        && bin.parent().and_then(Path::parent) == Some(toolchains))
    .then(|| bin.to_path_buf())
}

pub fn apply(command: &mut Command, config_path: &Path) -> Result<&'static str> {
    let config = BuildConfig::load(config_path)?;
    clear_parent_package_environment(command, std::env::vars_os().map(|(key, _)| key));
    // 编译并行度交由 Cargo 根据可用 CPU 核心数或用户配置（含继承的 CARGO_BUILD_JOBS）自行决定。
    Ok(apply_overrides(
        command,
        config.incremental,
        std::env::var_os("CARGO_INCREMENTAL"),
        std::env::var_os("CARGO_BUILD_INCREMENTAL"),
    ))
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
