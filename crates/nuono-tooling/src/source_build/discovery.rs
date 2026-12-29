//! 源码插件/适配器目录发现、清单校验、工作区 patch 注入与应用工程生成。

#[cfg(test)]
use super::source_identity;
use super::{SourceKind, SourcePlugin, external_path, icons, is_source_disabled};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub fn validate_adapter_manifest(manifest: &toml::Value) -> Result<()> {
    ensure!(
        manifest_kind(manifest)? == SourceKind::Adapter,
        "适配器需要 [package.metadata.nuono] kind = \"adapter\""
    );
    ensure!(
        manifest.get("workspace").is_some(),
        "适配器需要独立 [workspace]"
    );
    ensure!(
        manifest["package"]["name"].as_str().is_some(),
        "适配器缺少 package.name"
    );
    ensure!(
        manifest
            .get("dependencies")
            .and_then(|dependencies| dependencies.get("nuono-adapter"))
            .is_some(),
        "适配器缺少 nuono-adapter 契约依赖"
    );
    if let Some(types) = manifest
        .get("lib")
        .and_then(|lib| lib.get("crate-type"))
        .and_then(toml::Value::as_array)
    {
        ensure!(
            types
                .iter()
                .any(|kind| matches!(kind.as_str(), Some("rlib" | "lib")))
                && !types
                    .iter()
                    .any(|kind| matches!(kind.as_str(), Some("dylib" | "cdylib"))),
            "适配器必须提供普通 Rust 库"
        );
    }
    Ok(())
}

/// 按 Cargo/Rust crate 规范归一化包名，忽略大小写以及连字符与下划线差异。
#[must_use]
pub fn canonical_package_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

/// 读取 `Cargo.toml` 中 `[package.metadata.nuono].id` 声明的规范扩展 ID。
#[must_use]
pub fn manifest_declared_id(manifest: &toml::Value) -> Option<String> {
    manifest
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("nuono"))
        .and_then(|nuono| nuono.get("id"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(super) fn ensure_unique_packages(sources: &[(String, PathBuf)]) -> Result<()> {
    let mut seen = std::collections::HashMap::<String, &Path>::new();
    for (package, path) in sources {
        let key = canonical_package_name(package);
        if let Some(existing) = seen.insert(key, path.as_path()) {
            anyhow::bail!(
                "检测到重复的源码扩展包 `{package}`：{} 与 {} 不能同时存在，请移除重复目录后重试",
                existing.display(),
                path.display()
            );
        }
    }
    Ok(())
}

pub fn plugins(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let sources = discover_sources(root, SourceKind::Plugin)?;
    ensure_unique_packages(&sources)?;
    Ok(sources)
}

pub fn extensions(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut sources = plugins(root)?;
    sources.extend(discover_sources(root, SourceKind::Adapter)?);
    ensure_unique_packages(&sources)?;
    Ok(sources)
}

pub fn manifest_kind(manifest: &toml::Value) -> Result<SourceKind> {
    match manifest
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("nuono"))
        .and_then(|nuono| nuono.get("kind"))
        .and_then(toml::Value::as_str)
    {
        None | Some("plugin") => Ok(SourceKind::Plugin),
        Some("adapter") => Ok(SourceKind::Adapter),
        Some(_) => anyhow::bail!("未知 Nuono 源码扩展类型"),
    }
}

fn discover_sources(root: &Path, kind: SourceKind) -> Result<Vec<(String, PathBuf)>> {
    let directory = root.join(kind.directory());
    // 发现结果会成为已安装插件清单；访问失败不能被误认为插件已卸载。
    let directory_metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("无法检查插件目录: {}", directory.display()));
        }
    };
    let directory_metadata = if directory_metadata.is_symlink() {
        fs::metadata(&directory)
            .with_context(|| format!("无法访问插件目录: {}", directory.display()))?
    } else {
        directory_metadata
    };
    ensure!(
        directory_metadata.is_dir(),
        "插件路径不是目录: {}",
        directory.display()
    );
    let mut entries = fs::read_dir(&directory)
        .with_context(|| format!("无法读取插件目录: {}", directory.display()))?
        .map(|v| v.map(|v| v.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("无法枚举插件目录: {}", directory.display()))?;
    entries.sort();
    let mut result = Vec::new();
    for path in entries {
        if path
            .file_name()
            .is_some_and(|v| v.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        if !fs::metadata(&path)
            .with_context(|| format!("无法检查插件候选路径: {}", path.display()))?
            .is_dir()
        {
            continue;
        }
        if is_source_disabled(&path) {
            continue;
        }
        let manifest_path = path.join("Cargo.toml");
        let manifest_metadata = match fs::symlink_metadata(&manifest_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // 候选目录若在扫描期间消失，也不能当成正常的无清单目录。
                ensure!(
                    fs::metadata(&path)
                        .with_context(|| format!("无法检查插件候选路径: {}", path.display()))?
                        .is_dir(),
                    "插件候选路径已不再是目录: {}",
                    path.display()
                );
                continue;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("无法检查插件清单: {}", manifest_path.display()));
            }
        };
        let manifest_metadata = if manifest_metadata.is_symlink() {
            fs::metadata(&manifest_path)
                .with_context(|| format!("无法访问插件清单: {}", manifest_path.display()))?
        } else {
            manifest_metadata
        };
        ensure!(
            manifest_metadata.is_file(),
            "插件清单不是普通文件: {}",
            manifest_path.display()
        );
        let path = path.canonicalize()?;
        let manifest: toml::Value = toml::from_str(&fs::read_to_string(path.join("Cargo.toml"))?)?;
        let declared = manifest_kind(&manifest)?;
        ensure!(
            declared == kind,
            "源码扩展类型与安装目录不一致: {}",
            path.display()
        );
        match kind {
            SourceKind::Plugin => crate::plugin_dev::validate_manifest(&manifest),
            SourceKind::Adapter => validate_adapter_manifest(&manifest),
        }
        .with_context(|| format!("无效源码扩展工程: {}", path.display()))?;
        result.push((
            manifest["package"]["name"]
                .as_str()
                .context("plugin package name missing")?
                .to_string(),
            path,
        ));
    }
    Ok(result)
}

#[cfg(test)]
pub(super) fn generate(root: &Path, selected: &[(String, PathBuf)]) -> Result<(String, String)> {
    let sources = selected
        .iter()
        .map(|(name, path)| {
            if path.join("Cargo.toml").is_file() {
                source_identity(path)
            } else {
                Ok(SourcePlugin {
                    id: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into(),
                    package: name.clone(),
                    ..Default::default()
                })
            }
        })
        .collect::<Result<Vec<_>>>()?;
    generate_with_sources(root, selected, &sources, &[])
}

/// 不参与外部插件 `[patch]` 重定向的宿主内部 crate。
const PATCH_EXCLUDED_CRATES: &[&str] = &[
    "nuono-build-meta",
    "nuono-server",
    "nuono-tooling",
    "nuono-cli",
];

/// 动态扫描 `<root>/crates/*/Cargo.toml`，发现当前工作区中可供插件复用的共享 crate。
/// 这样即便由旧版运行中进程触发源码预编译或跨版本升级，也能自动为新引入的工作区 crate 生成 `[patch]`，
/// 避免宿主与插件分别链接本地 path 与远端 git 两份同名 crate 导致类型不匹配。
pub(super) fn discover_workspace_patch_crates(
    root: &Path,
    include_test_sdk: bool,
) -> Result<std::collections::BTreeMap<String, PathBuf>> {
    let crates_dir = root.join("crates");
    let mut discovered = std::collections::BTreeMap::new();
    let Ok(entries) = fs::read_dir(&crates_dir) else {
        return Ok(discovered);
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let content = fs::read_to_string(&manifest_path)?;
        let value: toml::Value = toml::from_str(&content)?;
        let Some(name) = value
            .get("package")
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
        else {
            continue;
        };
        if PATCH_EXCLUDED_CRATES.contains(&name) {
            continue;
        }
        if !include_test_sdk && name == "nuono-plugin-test" {
            continue;
        }
        discovered.insert(name.to_owned(), path);
    }
    Ok(discovered)
}

fn shared_dependency_sources(
    value: &toml::Value,
    workspace_crates: &std::collections::BTreeMap<String, PathBuf>,
) -> std::collections::BTreeSet<String> {
    let mut sources = std::collections::BTreeSet::new();
    let mut collect = |section: &toml::Value| {
        for kind in ["dependencies", "build-dependencies"] {
            if let Some(dependencies) = section.get(kind).and_then(toml::Value::as_table) {
                for (alias, dependency) in dependencies {
                    let dependency = if dependency.get("workspace").and_then(toml::Value::as_bool)
                        == Some(true)
                    {
                        value
                            .get("workspace")
                            .and_then(|workspace| workspace.get("dependencies"))
                            .and_then(|dependencies| dependencies.get(alias.as_str()))
                            .unwrap_or(dependency)
                    } else {
                        dependency
                    };
                    let package = dependency
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(alias);
                    if !workspace_crates.contains_key(package) {
                        continue;
                    }
                    if let Some(git) = dependency.get("git").and_then(toml::Value::as_str) {
                        sources.insert(git.to_owned());
                    } else if dependency.get("registry").is_none()
                        && dependency.get("path").is_none()
                        && (dependency.as_str().is_some() || dependency.get("version").is_some())
                    {
                        sources.insert("crates-io".to_owned());
                    }
                }
            }
        }
    };
    collect(value);
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            collect(target);
        }
    }
    sources
}

/// 为独立插件/适配器本地开发命令注入 `--config patch.*`，让通过 Git 依赖 SDK 的外部工程直接复用本地仓库源码。
pub(crate) fn apply_local_sdk_patches(
    command: &mut Command,
    root: &Path,
    manifest_path: &Path,
) -> Result<()> {
    let Ok(content) = fs::read_to_string(manifest_path) else {
        return Ok(());
    };
    let workspace_crates = discover_workspace_patch_crates(root, true)?;
    let value: toml::Value = toml::from_str(&content)?;
    let mut patches = std::collections::BTreeSet::<(String, String)>::new();
    let mut collect = |section: &toml::Value| {
        for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(dependencies) = section.get(kind).and_then(toml::Value::as_table) {
                for (alias, dependency) in dependencies {
                    let package = dependency
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(alias);
                    if !workspace_crates.contains_key(package) {
                        continue;
                    }
                    if let Some(git) = dependency.get("git").and_then(toml::Value::as_str) {
                        patches.insert((git.to_owned(), package.to_owned()));
                    } else if dependency.get("registry").is_none()
                        && dependency.get("path").is_none()
                        && (dependency.as_str().is_some() || dependency.get("version").is_some())
                    {
                        patches.insert(("crates-io".to_owned(), package.to_owned()));
                    }
                }
            }
        }
    };
    collect(&value);
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            collect(target);
        }
    }
    for (source, name) in patches {
        let Some(local_crate) = workspace_crates.get(&name) else {
            continue;
        };
        let quoted_source = serde_json::to_string(&source)?;
        let quoted_path = serde_json::to_string(&external_path(local_crate).to_string_lossy())?;
        command
            .arg("--config")
            .arg(format!("patch.{quoted_source}.{name}.path={quoted_path}"));
    }
    Ok(())
}

pub(super) fn generate_with_sources(
    root: &Path,
    selected: &[(String, PathBuf)],
    sources: &[SourcePlugin],
    host_features: &[&str],
) -> Result<(String, String)> {
    let quote = |value: &str| serde_json::to_string(value);
    let server_path = quote(&external_path(&root.join("crates/nuono-server")).to_string_lossy())?;
    let server_dependency = if host_features.is_empty() {
        format!("nuono-server={{path={server_path}}}\n")
    } else {
        let features = host_features
            .iter()
            .map(|feature| quote(feature))
            .collect::<std::result::Result<Vec<_>, _>>()?
            .join(",");
        format!(
            "nuono-server={{path={server_path},default-features=false,features=[{features}]}}\n"
        )
    };
    let mut manifest = format!(
        "[package]\nname=\"nuono-application\"\nversion=\"0.0.1\"\nedition=\"2024\"\npublish=false\n[workspace]\nresolver=\"3\"\n[dependencies]\n{server_dependency}",
    );
    let workspace_crates = discover_workspace_patch_crates(root, false)?;
    let mut factories = Vec::new();
    let mut adapters = Vec::new();
    let mut shared_sources = std::collections::BTreeSet::new();
    for (i, (name, path)) in selected.iter().enumerate() {
        let source = sources.get(i).context("源码清单与发现结果不一致")?;
        manifest.push_str(&format!(
            "plugin_{i}={{package={},path={}}}\n",
            quote(name)?,
            quote(&external_path(path).to_string_lossy())?
        ));
        let id = path
            .file_name()
            .context("missing plugin id")?
            .to_string_lossy();
        // 在生成代码时直接内嵌已校验通过的图标字节字面量，而不使用 `include_bytes!` 在编译期延迟读取源码路径。
        // 构建前后的源码一致性校验同样覆盖图标文件。
        if source.kind == SourceKind::Adapter {
            adapters.push(format!("plugin_{i}::nuono_create_adapter"));
        } else {
            let icon_registration = icons::load(path)?
                .map(|icon| icon.registration())
                .unwrap_or_default();
            factories.push(format!("|| {{ let plugin = plugin_{i}::nuono_create_plugin(); let plugin_id = plugin.describe().id; nuono_server::register_source_runtime_name({}, &plugin_id); {icon_registration} plugin }}", quote(&id)?));
        }
        if let Ok(content) = fs::read_to_string(path.join("Cargo.toml")) {
            let value: toml::Value = toml::from_str(&content)?;
            shared_sources.extend(shared_dependency_sources(&value, &workspace_crates));
        }
    }
    // 即使插件通过外部 Git 仓库或 crates.io 别名引入了共享基础 crate，
    // 也通过 `[patch]` 统一重定向到本地仓库源码，确保宿主、SDK 与插件中的公共类型完全一致。
    for source in shared_sources {
        manifest.push_str(&format!("[patch.{}]\n", quote(&source)?));
        for (name, crate_path) in &workspace_crates {
            manifest.push_str(&format!(
                "{name}={{path={}}}\n",
                quote(&external_path(crate_path).to_string_lossy())?
            ));
        }
    }
    // 生成的顶层应用工程统一掌管整个依赖图的编译 profile 配置。
    let workspace: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    let toml_dependency = workspace
        .get("workspace")
        .and_then(|value| value.get("dependencies"))
        .and_then(|value| value.get("toml"))
        .context("workspace toml dependency missing")?
        .clone();
    let mut build_dependencies = toml::map::Map::new();
    build_dependencies.insert("toml".into(), toml_dependency);
    build_dependencies.insert(
        "sha2".into(),
        workspace["workspace"]["dependencies"]["sha2"].clone(),
    );
    let mut build_values = toml::map::Map::new();
    build_values.insert(
        "build-dependencies".into(),
        toml::Value::Table(build_dependencies),
    );
    manifest.push_str(&toml::to_string(&toml::Value::Table(build_values))?);
    let mut profiles = workspace
        .get("profile")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    for name in ["dev", "release"] {
        let profile = profiles
            .entry(name)
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("invalid build profile")?;
        profile.insert("incremental".into(), toml::Value::Boolean(true));
        profile.insert("debug".into(), toml::Value::Integer(0));
    }
    let mut values = toml::map::Map::new();
    values.insert("profile".into(), toml::Value::Table(profiles));
    manifest.push_str(&toml::to_string(&toml::Value::Table(values))?);
    let sources = quote(&serde_json::to_string(&sources)?)?;
    let main = format!(
        "#[global_allocator]\nstatic GLOBAL_ALLOCATOR: nuono_server::MiMalloc = nuono_server::MiMalloc;\nstatic BUILD_METADATA: nuono_server::BuildMetadata = include!(concat!(env!(\"OUT_DIR\"), \"/build_metadata.rs\"));\nfn main() {{ nuono_server::register_build_metadata(&BUILD_METADATA); nuono_server::register_source_manifest({sources}); if let Err(error) = nuono_server::run_with_extensions(vec![{}], vec![{}]) {{ eprintln!(\"{{error:#}}\"); std::process::exit(1); }} }}\n",
        factories.join(","),
        adapters.join(",")
    );
    Ok((manifest, main))
}
