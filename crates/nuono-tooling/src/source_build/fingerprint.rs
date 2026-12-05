//! 工作区框架源码、工具链与构建输入指纹计算。
//!
//! 仅当全部构建输入均可完整闭合校验（不含外部路径依赖或源码目录内符号链接）时才返回指纹；
//! 任意不确定情形均返回 `None`，由调用方回退到完整 Cargo 构建，绝不误用过期二进制。
use super::*;
use sha2::{Digest, Sha256};

const WORKSPACE_FINGERPRINT_VERSION: &[u8] = b"nuono-workspace-source-v1\0";
const BUILD_FINGERPRINT_VERSION: &[u8] = b"nuono-app-build-v1\0";
const ROOT_CONFIG_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "rust-toolchain",
    ".cargo/config.toml",
    ".cargo/config",
];

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_regular_file(path: &Path, hasher: &mut Sha256) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Ok(false);
    }
    hasher.update((metadata.len()).to_le_bytes());
    let mut reader = fs::File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(true)
}

fn hash_optional_root_file(root: &Path, relative: &str, hasher: &mut Sha256) -> Result<bool> {
    let path = root.join(relative);
    update_len_prefixed(hasher, relative.as_bytes());
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Ok(false);
            }
            hasher.update([1u8]);
            hash_regular_file(&path, hasher)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            hasher.update([0u8]);
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}

fn is_plain_relative_member(member: &str) -> bool {
    if member.is_empty() || member.contains(['*', '?', '[', ']']) || Path::new(member).is_absolute()
    {
        return false;
    }
    Path::new(member)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
}

fn hash_directory_tree(root: &Path, current: &Path, hasher: &mut Sha256) -> Result<bool> {
    let mut entries = fs::read_dir(current)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" || name == "target" || name == ".DS_Store" {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Ok(false);
        }
        let path = entry.path();
        if kind.is_dir() {
            if !hash_directory_tree(root, &path, hasher)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            let relative = path.strip_prefix(root)?.to_string_lossy();
            hasher.update(b"F");
            update_len_prefixed(hasher, relative.as_bytes());
            if !hash_regular_file(&path, hasher)? {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 计算 Nuono 仓库框架源码、锁文件及工具链配置的闭合指纹。
///
/// 当工作区清单包含通配成员或源码树内存在符号链接时返回 `Ok(None)`，由调用方回退到 Cargo 校验。
pub fn workspace_source_fingerprint(root: &Path) -> Result<Option<String>> {
    let manifest_path = root.join("Cargo.toml");
    if !matches!(
        fs::symlink_metadata(&manifest_path),
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file()
    ) {
        return Ok(None);
    }
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(&manifest_path)?)?;
    let Some(members) = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
    else {
        return Ok(None);
    };
    let mut member_paths = Vec::with_capacity(members.len());
    for value in members {
        let Some(member) = value.as_str() else {
            return Ok(None);
        };
        if !is_plain_relative_member(member) {
            return Ok(None);
        }
        member_paths.push(member.to_owned());
    }
    if member_paths.is_empty() {
        return Ok(None);
    }
    member_paths.sort();

    let mut hasher = Sha256::new();
    hasher.update(WORKSPACE_FINGERPRINT_VERSION);
    for relative in ROOT_CONFIG_FILES {
        if !hash_optional_root_file(root, relative, &mut hasher)? {
            return Ok(None);
        }
    }
    for member in &member_paths {
        let path = root.join(member);
        if !matches!(
            fs::symlink_metadata(&path),
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_dir()
        ) {
            return Ok(None);
        }
        hasher.update(b"M");
        update_len_prefixed(&mut hasher, member.as_bytes());
        if !hash_directory_tree(root, &path, &mut hasher)? {
            return Ok(None);
        }
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

fn directory_contains_symlink(path: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" || name == "target" || name == ".nuono-pin" || name == ".DS_Store" {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Ok(true);
        }
        if kind.is_dir() && directory_contains_symlink(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_path_dependencies(value: &toml::Value, paths: &mut Vec<String>) {
    let mut collect_table = |section: &toml::Value| {
        for kind in ["dependencies", "build-dependencies"] {
            if let Some(dependencies) = section.get(kind).and_then(toml::Value::as_table) {
                for dependency in dependencies.values() {
                    if let Some(path) = dependency.get("path").and_then(toml::Value::as_str) {
                        paths.push(path.to_owned());
                    }
                }
            }
        }
    };
    collect_table(value);
    if let Some(workspace) = value.get("workspace") {
        collect_table(workspace);
    }
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            collect_table(target);
        }
    }
    if let Some(patches) = value.get("patch").and_then(toml::Value::as_table) {
        for registry in patches.values() {
            if let Some(entries) = registry.as_table() {
                for entry in entries.values() {
                    if let Some(path) = entry.get("path").and_then(toml::Value::as_str) {
                        paths.push(path.to_owned());
                    }
                }
            }
        }
    }
}

fn has_untracked_plugin_inputs(root: &Path, selected: &[(String, PathBuf)]) -> Result<bool> {
    let workspace_crates = root
        .join("crates")
        .canonicalize()
        .unwrap_or_else(|_| root.join("crates"));
    for (_, plugin_dir) in selected {
        if directory_contains_symlink(plugin_dir)? {
            return Ok(true);
        }
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(plugin_dir.join("Cargo.toml"))?)?;
        let mut dep_paths = Vec::new();
        collect_path_dependencies(&manifest, &mut dep_paths);
        for relative in dep_paths {
            let Ok(resolved) = plugin_dir.join(&relative).canonicalize() else {
                return Ok(true);
            };
            if !resolved.starts_with(plugin_dir) && !resolved.starts_with(&workspace_crates) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn probe_rustc_version(root: &Path) -> Option<Vec<u8>> {
    let mut command = crate::build_config::rustc_command().ok()?;
    let output = command
        .arg("-vV")
        .current_dir(external_path(root))
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// 计算当前应用构建的完整输入指纹（框架源码、生成工程、应用 `Cargo.lock`、`rustc` 版本与规范化构建环境）。
///
/// 调用方另需核对 `sources`（各插件与适配器自身源码指纹），两者共同唯一确定可复用的应用二进制。
pub(super) fn compute_build_fingerprint(
    root: &Path,
    project: &Path,
    selected: &[(String, PathBuf)],
    manifest: &str,
    main: &str,
    cargo_profile: &str,
    config_path: &Path,
) -> Result<Option<String>> {
    let Some(workspace_hash) = workspace_source_fingerprint(root)? else {
        return Ok(None);
    };
    if has_untracked_plugin_inputs(root, selected)? {
        return Ok(None);
    }
    let app_lock = project.join("Cargo.lock");
    if !matches!(
        fs::symlink_metadata(&app_lock),
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file()
    ) {
        return Ok(None);
    }
    let Some(rustc_version) = probe_rustc_version(root) else {
        return Ok(None);
    };
    let env_entries = crate::build_config::build_environment_fingerprint_entries(config_path)?;

    let mut hasher = Sha256::new();
    hasher.update(BUILD_FINGERPRINT_VERSION);
    update_len_prefixed(&mut hasher, cargo_profile.as_bytes());
    update_len_prefixed(&mut hasher, env!("NUONO_BUILD_TARGET").as_bytes());
    update_len_prefixed(&mut hasher, workspace_hash.as_bytes());
    update_len_prefixed(&mut hasher, manifest.as_bytes());
    update_len_prefixed(&mut hasher, main.as_bytes());
    update_len_prefixed(&mut hasher, APPLICATION_BUILD_SCRIPT.as_bytes());
    update_len_prefixed(&mut hasher, BUILD_METADATA_HELPER.as_bytes());
    update_len_prefixed(&mut hasher, BUILD_PROFILE_HELPER.as_bytes());
    if !hash_regular_file(&app_lock, &mut hasher)? {
        return Ok(None);
    }
    update_len_prefixed(&mut hasher, &rustc_version);
    hasher.update((env_entries.len() as u64).to_le_bytes());
    for (key, value) in &env_entries {
        update_len_prefixed(&mut hasher, key.as_bytes());
        update_len_prefixed(&mut hasher, value.as_bytes());
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_minimal_workspace(root: &Path) {
        fs::create_dir_all(root.join("crates/nuono-server/src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/nuono-server\"]\n",
        )
        .unwrap();
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(
            root.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.100.1\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/nuono-server/Cargo.toml"),
            "[package]\nname = \"nuono-server\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/nuono-server/src/lib.rs"),
            "pub fn ok() {}\n",
        )
        .unwrap();
    }

    #[test]
    fn workspace_fingerprint_tracks_framework_and_config_changes_while_ignoring_caches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_minimal_workspace(root);

        let initial = workspace_source_fingerprint(root).unwrap().unwrap();
        assert_eq!(initial.len(), 64);

        // target、.git 和 .DS_Store 不影响工作区源码指纹。
        fs::create_dir_all(root.join("crates/nuono-server/target")).unwrap();
        fs::write(root.join("crates/nuono-server/target/artifact"), "cache").unwrap();
        fs::write(root.join("crates/nuono-server/.DS_Store"), "finder").unwrap();
        assert_eq!(
            workspace_source_fingerprint(root).unwrap().as_deref(),
            Some(initial.as_str())
        );

        // 修改框架代码、Cargo.lock、rust-toolchain.toml 或 .cargo/config.toml 都会使指纹变化。
        fs::write(
            root.join("crates/nuono-server/src/lib.rs"),
            "pub fn ok() { let _ = 1; }\n",
        )
        .unwrap();
        let after_code = workspace_source_fingerprint(root).unwrap().unwrap();
        assert_ne!(after_code, initial);

        fs::create_dir_all(root.join(".cargo")).unwrap();
        fs::write(root.join(".cargo/config.toml"), "[build]\n").unwrap();
        let after_cargo_cfg = workspace_source_fingerprint(root).unwrap().unwrap();
        assert_ne!(after_cargo_cfg, after_code);

        // 工作区成员使用通配符时保守返回 None。
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        assert!(workspace_source_fingerprint(root).unwrap().is_none());
    }

    #[test]
    fn untracked_plugin_inputs_allows_internal_and_workspace_paths_but_flags_external_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_minimal_workspace(root);
        let plugin = root.join("plugins/demo");
        let subcrate = plugin.join("sub");
        let external = root.join("external-lib");
        fs::create_dir_all(&subcrate).unwrap();
        fs::create_dir_all(&external).unwrap();

        fs::write(
            plugin.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nsub = { path = \"sub\" }\nnuono-server = { path = \"../../crates/nuono-server\" }\n",
        )
        .unwrap();
        let canonical_plugin = plugin.canonicalize().unwrap();
        assert!(
            !has_untracked_plugin_inputs(root, &[("demo".into(), canonical_plugin.clone())])
                .unwrap()
        );

        fs::write(
            plugin.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\next = { path = \"../../external-lib\" }\n",
        )
        .unwrap();
        assert!(has_untracked_plugin_inputs(root, &[("demo".into(), canonical_plugin)]).unwrap());
    }
}
