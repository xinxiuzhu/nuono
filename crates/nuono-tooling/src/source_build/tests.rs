use super::*;
#[cfg(unix)]
use std::process::Stdio;

#[test]
fn strip_verbatim_wide_handles_drive_unc_and_device_paths() {
    let to_utf16 = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
    let from_utf16 = |units: Vec<u16>| String::from_utf16(&units).unwrap();

    assert_eq!(
        strip_verbatim_wide(&to_utf16(r"\\?\C:\dir\app")).map(from_utf16),
        Some(r"C:\dir\app".into())
    );
    assert_eq!(
        strip_verbatim_wide(&to_utf16(r"\\?\UNC\server\share\app")).map(from_utf16),
        Some(r"\\server\share\app".into())
    );
    assert_eq!(
        strip_verbatim_wide(&to_utf16(r"\\?\unc\server\share\app")).map(from_utf16),
        Some(r"\\server\share\app".into())
    );
    assert_eq!(
        strip_verbatim_wide(&to_utf16(
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir"
        )),
        None
    );
    assert_eq!(strip_verbatim_wide(&to_utf16(r"C:\dir\app")), None);
}

#[cfg(windows)]
#[test]
fn external_path_strips_the_verbatim_prefix() {
    assert_eq!(
        external_path(Path::new(r"\\?\C:\dir\app")),
        PathBuf::from(r"C:\dir\app")
    );
    assert_eq!(
        external_path(Path::new(r"\\?\UNC\server\share\app")),
        PathBuf::from(r"\\server\share\app")
    );
    assert_eq!(
        external_path(Path::new(
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir"
        )),
        PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir")
    );
    assert_eq!(
        external_path(Path::new(r"C:\dir\app")),
        PathBuf::from(r"C:\dir\app")
    );
}

#[cfg(windows)]
#[test]
fn external_path_preserves_the_target_directory() {
    let directory = tempfile::tempdir().unwrap();
    let canonical = directory.path().canonicalize().unwrap();
    let converted = external_path(&canonical);
    assert!(!converted.to_string_lossy().starts_with(r"\\?\"));
    assert_eq!(
        converted.canonicalize().unwrap(),
        canonical,
        "去掉前缀后必须仍解析到同一目录"
    );
}

fn write_discovery_plugin(root: &Path) -> PathBuf {
    let plugin = root.join("plugins/discovery-probe");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(
        plugin.join("Cargo.toml"),
        "[package]\nname='discovery-probe'\nversion='0.1.0'\n[workspace]\n[dependencies]\nnuono-plugin='0.4'\n",
    )
    .unwrap();
    plugin
}

#[test]
fn plugin_discovery_accepts_missing_directory_and_ignores_non_plugin_entries() {
    let directory = tempfile::tempdir().unwrap();
    assert!(plugins(directory.path()).unwrap().is_empty());
    let plugin = write_discovery_plugin(directory.path());
    fs::write(
        directory.path().join("plugins/PLUGIN_DEVELOPMENT.md"),
        "Plugin development documentation",
    )
    .unwrap();
    fs::create_dir(directory.path().join("plugins/no-manifest")).unwrap();
    assert_eq!(
        plugins(directory.path()).unwrap(),
        vec![("discovery-probe".into(), plugin.canonicalize().unwrap())]
    );
}

#[test]
fn plugin_discovery_rejects_an_existing_non_directory_plugin_path() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("plugins"), "not a directory").unwrap();
    let error = plugins(directory.path()).unwrap_err();
    assert!(error.to_string().contains("插件路径不是目录"));
}

#[test]
fn plugin_discovery_rejects_a_manifest_that_is_a_directory() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir_all(directory.path().join("plugins/broken/Cargo.toml")).unwrap();
    let error = plugins(directory.path()).unwrap_err();
    assert!(error.to_string().contains("插件清单不是普通文件"));
}

#[cfg(unix)]
#[test]
fn plugin_discovery_rejects_dangling_directory_candidate_and_manifest_symlinks() {
    use std::os::unix::fs::symlink;

    for relative in ["plugins", "plugins/broken", "plugins/broken/Cargo.toml"] {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join(relative);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(directory.path().join("missing-target"), &link).unwrap();
        let error = plugins(directory.path()).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound,
            "断链不能被视为未安装插件: {relative}"
        );
    }
}

#[cfg(unix)]
#[test]
fn plugin_discovery_keeps_working_directory_and_manifest_symlinks() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let plugin = write_discovery_plugin(directory.path());
    fs::rename(plugin.join("Cargo.toml"), plugin.join("manifest.toml")).unwrap();
    symlink("manifest.toml", plugin.join("Cargo.toml")).unwrap();
    fs::rename(
        directory.path().join("plugins"),
        directory.path().join("sources"),
    )
    .unwrap();
    symlink("sources", directory.path().join("plugins")).unwrap();
    fs::rename(
        directory.path().join("sources/discovery-probe"),
        directory.path().join("external-probe"),
    )
    .unwrap();
    symlink("../external-probe", plugin).unwrap();
    assert_eq!(
        plugins(directory.path()).unwrap(),
        vec![(
            "discovery-probe".into(),
            directory
                .path()
                .join("external-probe")
                .canonicalize()
                .unwrap()
        )]
    );
}

#[cfg(unix)]
#[test]
fn plugin_discovery_propagates_an_unsearchable_candidate_directory() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let plugin = write_discovery_plugin(directory.path());
    let original_permissions = fs::metadata(&plugin).unwrap().permissions();
    fs::set_permissions(&plugin, fs::Permissions::from_mode(0o600)).unwrap();
    let manifest_access = fs::symlink_metadata(plugin.join("Cargo.toml"));
    let discovered = plugins(directory.path());
    fs::set_permissions(&plugin, original_permissions).unwrap();

    // root 等具有额外权限的执行用户不会触发搜索权限失败。
    if let Err(error) = manifest_access {
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            discovered
                .unwrap_err()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}

#[cfg(unix)]
#[test]
fn logged_command_discards_oversized_lines_instead_of_retaining_secret_fragments() {
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let observed = lines.clone();
    let output: BuildOutput = Arc::new(move |line| observed.lock().unwrap().push(line.into()));
    run_logged(
        Command::new("printf").arg("private-token-fragment".repeat(500)),
        output,
    )
    .unwrap();
    assert_eq!(
        *lines.lock().unwrap(),
        vec!["[输出行超过 4096 字节，已隐藏]"]
    );
}
#[cfg(unix)]
#[test]
fn stopping_a_command_terminates_its_owned_process_group_promptly() {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new("sh")
        .args(["-c", "sleep 60 & wait"])
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    stop_child(&mut child);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(child.try_wait().unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn managed_command_enforces_configured_timeout_and_allows_unlimited_mode() {
    let noop: BuildOutput = Arc::new(|_| {});
    let mut slow = Command::new("sleep");
    slow.arg("5");
    let err = run_logged_with_outputs(
        &mut slow,
        noop.clone(),
        noop.clone(),
        4096,
        CommandLifecycle::Managed {
            timeout: Some(Duration::from_millis(80)),
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("timeout_mins"));

    let mut fast = Command::new("true");
    run_logged_with_outputs(
        &mut fast,
        noop.clone(),
        noop,
        4096,
        CommandLifecycle::Managed { timeout: None },
    )
    .unwrap();
}
#[test]
fn source_identity_changes_with_code_but_not_build_cache_pin_or_finder_metadata() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "fn first() {}").unwrap();
    let first = source_identity(&root).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("target/file"), "cache").unwrap();
    fs::write(root.join(".nuono-pin"), "pin").unwrap();
    fs::write(root.join(".DS_Store"), "Finder root metadata").unwrap();
    fs::write(root.join("src/.DS_Store"), "Finder nested metadata").unwrap();
    assert_eq!(
        first.source_hash,
        source_identity(&root).unwrap().source_hash
    );
    fs::write(root.join(".DS_Store"), "updated Finder root metadata").unwrap();
    fs::write(root.join("src/.DS_Store"), "updated Finder nested metadata").unwrap();
    assert_eq!(
        first.source_hash,
        source_identity(&root).unwrap().source_hash
    );
    fs::write(root.join("src/lib.rs"), "fn second() {}").unwrap();
    assert_ne!(
        first.source_hash,
        source_identity(&root).unwrap().source_hash
    );
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn application_registers_only_selected_plugins_and_defaults_to_incremental() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let (manifest, main) = generate(
        &root,
        &[("chosen-plugin".into(), root.join("plugins/chosen"))],
    )
    .unwrap();
    let value: toml::Value = toml::from_str(&manifest).unwrap();
    assert_eq!(value["dependencies"].as_table().unwrap().len(), 2);
    assert!(main.contains("plugin_0::nuono_create_plugin"));
    assert!(!main.contains("plugin_1"));
    assert_eq!(
        value["build-dependencies"]["toml"],
        toml::from_str::<toml::Value>(&fs::read_to_string(root.join("Cargo.toml")).unwrap())
            .unwrap()["workspace"]["dependencies"]["toml"]
    );
    assert!(main.contains("#[global_allocator]"));
    assert!(main.contains("nuono_server::MiMalloc"));
    assert!(main.contains("include!(concat!(env!(\"OUT_DIR\"), \"/build_metadata.rs\"))"));
    assert!(
        main.find("register_build_metadata").unwrap() < main.find("run_with_extensions").unwrap()
    );
    assert!(APPLICATION_BUILD_SCRIPT.contains("emit_build_metadata"));
    assert_eq!(value["profile"]["dev"]["incremental"].as_bool(), Some(true));
    assert_eq!(
        value["profile"]["release"]["incremental"].as_bool(),
        Some(true)
    );
    assert!(!main.contains("register_plugin_icon"));
}

#[test]
fn managed_service_policy_framework_build_needs_no_private_plugins() {
    let empty = tempfile::tempdir().unwrap();
    assert!(extensions(empty.path()).unwrap().is_empty());
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let (manifest, main) = generate(&root, &[]).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    let dependencies = manifest["dependencies"].as_table().unwrap();
    assert_eq!(dependencies.len(), 1);
    assert!(dependencies.contains_key("nuono-server"));
    assert!(dependencies["nuono-server"].get("features").is_none());
    assert!(main.contains("run_with_extensions(vec![], vec![])"));
    assert!(!main.contains("nuono_create_plugin"));

    let (obscura_manifest, _) =
        generate_with_sources(&root, &[], &[], &["sqlite", "obscura"]).unwrap();
    let obscura_manifest: toml::Value = toml::from_str(&obscura_manifest).unwrap();
    assert_eq!(
        obscura_manifest["dependencies"]["nuono-server"]["default-features"].as_bool(),
        Some(false)
    );
    let obscura_features = obscura_manifest["dependencies"]["nuono-server"]["features"]
        .as_array()
        .unwrap();
    assert_eq!(
        obscura_features,
        &[
            toml::Value::String("sqlite".to_string()),
            toml::Value::String("obscura".to_string()),
        ]
    );
}

#[test]
fn adapter_only_workspace_generates_an_adapter_factory_without_business_plugins() {
    let framework = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let directory = tempfile::tempdir().unwrap();
    let adapter = directory.path().join("adapters/fixture");
    fs::create_dir_all(adapter.join("src")).unwrap();
    fs::write(adapter.join("Cargo.toml"), "[workspace]\n[package]\nname='fixture-adapter'\nversion='0.1.0'\n[package.metadata.nuono]\nkind='adapter'\n[dependencies]\nnuono-adapter={path='/fixture/sdk'}\n").unwrap();
    fs::write(adapter.join("src/lib.rs"), "// code generation fixture\n").unwrap();
    let selected = extensions(directory.path()).unwrap();
    assert_eq!(selected.len(), 1);
    let sources = current_sources(directory.path()).unwrap();
    assert_eq!(sources[0].kind, SourceKind::Adapter);
    let (manifest, main) = generate(&framework, &selected).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    assert_eq!(manifest["dependencies"].as_table().unwrap().len(), 2);
    assert!(main.contains("run_with_extensions(vec![], vec![plugin_0::nuono_create_adapter])"));
    assert!(!main.contains("nuono_create_plugin"));
}

#[test]
fn source_kind_is_part_of_publication_identity_and_old_records_are_business_plugins() {
    let plugin: SourcePlugin = serde_json::from_value(
        serde_json::json!({"id":"same","package":"same","version":"0.1.0","source_hash":"same"}),
    )
    .unwrap();
    assert_eq!(plugin.kind, SourceKind::Plugin);
    let mut adapter = plugin.clone();
    adapter.kind = SourceKind::Adapter;
    assert!(!same_sources(&[plugin], &[adapter]));
}

#[test]
fn an_adapter_cannot_be_installed_through_the_business_plugin_directory() {
    let directory = tempfile::tempdir().unwrap();
    let adapter = directory.path().join("plugins/fixture");
    fs::create_dir_all(&adapter).unwrap();
    fs::write(adapter.join("Cargo.toml"), "[workspace]\n[package]\nname='fixture-adapter'\nversion='0.1.0'\n[package.metadata.nuono]\nkind='adapter'\n[dependencies]\nnuono-adapter={path='/fixture/sdk'}\n").unwrap();
    assert!(extensions(directory.path()).is_err());
}

#[test]
fn duplicate_extension_packages_across_directories_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("plugins/memes-api");
    let second = directory.path().join("plugins/nuono-plugin-memes-api");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(
        first.join("Cargo.toml"),
        "[workspace]\n[package]\nname='nuono-plugin-memes-api'\nversion='0.3.0'\n[dependencies]\nnuono-plugin={path='/fixture/sdk'}\n",
    )
    .unwrap();
    fs::write(
        second.join("Cargo.toml"),
        "[workspace]\n[package]\nname='Nuono_Plugin_Memes_Api'\nversion='0.3.0'\n[dependencies]\nnuono-plugin={path='/fixture/sdk'}\n",
    )
    .unwrap();
    let error = extensions(directory.path()).unwrap_err().to_string();
    assert!(
        error.contains("重复的源码扩展包"),
        "unexpected error: {error}"
    );
}

#[test]
fn external_shared_sources_use_the_local_ai_and_rag_type_definitions() {
    let framework = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let directory = tempfile::tempdir().unwrap();
    for (source, dependency) in [
        ("crates-io", "nuono-plugin='0.4'"),
        (
            "https://example.com/framework.git",
            "nuono-plugin={git='https://example.com/framework.git'}",
        ),
        (
            "https://example.com/contracts.git",
            "nuono-plugin={path='/fixture/sdk'}\nai-contracts={package='nuono-ai',git='https://example.com/contracts.git'}",
        ),
        (
            "crates-io",
            "nuono-plugin={path='/fixture/sdk'}\nretrieval={package='nuono-rag',version='0.4'}",
        ),
        (
            "https://example.com/contracts.git",
            "nuono-plugin={path='/fixture/sdk'}\n[target.'cfg(unix)'.dependencies]\nai-contracts={package='nuono-ai',git='https://example.com/contracts.git'}",
        ),
        (
            "https://example.com/contracts.git",
            "nuono-plugin={path='/fixture/sdk'}\nai-contracts={workspace=true}\n[workspace.dependencies]\nai-contracts={package='nuono-ai',git='https://example.com/contracts.git'}",
        ),
    ] {
        fs::write(
            directory.path().join("Cargo.toml"),
            format!(
                "[package]\nname='ai-fixture'\nversion='0.1.0'\n[dependencies]\n{dependency}\n"
            ),
        )
        .unwrap();
        let (manifest, _) = generate(
            &framework,
            &[("ai-fixture".into(), directory.path().to_path_buf())],
        )
        .unwrap();
        let value: toml::Value = toml::from_str(&manifest).unwrap();
        for name in [
            "nuono-plugin",
            "nuono-canvas",
            "nuono-app",
            "nuono-ai",
            "nuono-rag",
        ] {
            assert_eq!(
                value["patch"][source][name]["path"].as_str(),
                Some(framework.join("crates").join(name).to_str().unwrap()),
            );
        }
    }
}

#[test]
fn dynamic_workspace_crate_discovery_patches_newly_added_crates() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("crates/nuono-future")).unwrap();
    fs::write(
        root.path().join("crates/nuono-future/Cargo.toml"),
        "[package]\nname = \"nuono-future\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("crates/nuono-server")).unwrap();
    fs::write(
        root.path().join("crates/nuono-server/Cargo.toml"),
        "[package]\nname = \"nuono-server\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("crates/nuono-build-meta")).unwrap();
    fs::write(
        root.path().join("crates/nuono-build-meta/Cargo.toml"),
        "[package]\nname = \"nuono-build-meta\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("crates/nuono-plugin-test")).unwrap();
    fs::write(
        root.path().join("crates/nuono-plugin-test/Cargo.toml"),
        "[package]\nname = \"nuono-plugin-test\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let runtime = discover_workspace_patch_crates(root.path(), false).unwrap();
    assert!(runtime.contains_key("nuono-future"));
    assert!(!runtime.contains_key("nuono-server"));
    assert!(!runtime.contains_key("nuono-build-meta"));
    assert!(!runtime.contains_key("nuono-plugin-test"));

    let dev = discover_workspace_patch_crates(root.path(), true).unwrap();
    assert!(dev.contains_key("nuono-future"));
    assert!(dev.contains_key("nuono-plugin-test"));
    assert!(!dev.contains_key("nuono-server"));
    assert!(!dev.contains_key("nuono-build-meta"));
}

#[test]
fn application_embeds_package_icon_under_actual_runtime_plugin_name() {
    let framework = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let root = tempfile::tempdir().unwrap();
    let plugin = root.path().join("outer-directory");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("Cargo.toml"),
        "[package]\nname=\"icon-fixture\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    fs::write(plugin.join("icon.ico"), [0, 0, 1, 0]).unwrap();
    let before = source_identity(&plugin).unwrap();
    let (_, main) = generate(&framework, &[("icon-fixture".into(), plugin.clone())]).unwrap();
    assert!(main.contains("register_source_runtime_name(\"outer-directory\", &plugin_id)"));
    assert!(
        main.contains(
            "register_plugin_icon(&plugin_id, \"image/x-icon\", b\"\\x00\\x00\\x01\\x00\")"
        )
    );
    assert!(!main.contains("include_bytes!"));
    // 图标文件变更也会改变插件的 `source_hash`，与插件源码享受同等级别的发布一致性保护。
    fs::write(plugin.join("icon.ico"), [0, 0, 1, 1]).unwrap();
    assert_ne!(
        before.source_hash,
        source_identity(&plugin).unwrap().source_hash
    );
}

#[test]
fn source_network_injects_temporary_git_and_cargo_overrides_only_into_child_commands() {
    let network = SourceNetwork {
        github_mirror: Some(" https://gh-proxy.org/ ".into()),
        proxy_url: Some(" http://127.0.0.1:7890 ".into()),
    };

    let mut git = Command::new("git");
    network.apply_git_args(&mut git);
    let git_args: Vec<String> = git
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        git_args,
        vec![
            "-c",
            "url.https://gh-proxy.org/https://github.com/.insteadOf=https://github.com/",
            "-c",
            "http.proxy=http://127.0.0.1:7890",
        ]
    );
    let git_envs: std::collections::HashMap<String, Option<String>> = git
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        git_envs.get("HTTPS_PROXY"),
        Some(&Some("http://127.0.0.1:7890".into()))
    );
    assert_eq!(
        git_envs.get("HTTP_PROXY"),
        Some(&Some("http://127.0.0.1:7890".into()))
    );

    let mut cargo = Command::new("cargo");
    network.apply_cargo_env(&mut cargo);
    let cargo_envs: std::collections::HashMap<String, Option<String>> = cargo
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        cargo_envs.get("CARGO_HTTP_PROXY"),
        Some(&Some("http://127.0.0.1:7890".into()))
    );
    assert_eq!(
        cargo_envs.get("CARGO_NET_GIT_FETCH_WITH_CLI"),
        Some(&Some("true".into()))
    );
    assert_eq!(cargo_envs.get("GIT_CONFIG_COUNT"), Some(&Some("1".into())));
    assert_eq!(
        cargo_envs.get("GIT_CONFIG_KEY_0"),
        Some(&Some(
            "url.https://gh-proxy.org/https://github.com/.insteadOf".into()
        ))
    );
    assert_eq!(
        cargo_envs.get("GIT_CONFIG_VALUE_0"),
        Some(&Some("https://github.com/".into()))
    );
}
