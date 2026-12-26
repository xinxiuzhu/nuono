use super::*;

#[test]
fn link_install_id_follows_repository_name() {
    assert_eq!(
        link_install_id("https://github.com/xinxiuzhu/nuono-adapter-qq.git").unwrap(),
        "qq"
    );
    assert_eq!(
        link_install_id("https://github.com/xinxiuzhu/nuono-adapter-qq/").unwrap(),
        "qq"
    );
    assert_eq!(
        link_install_id("git@github.com:xinxiuzhu/nuono-adapter-qq.git").unwrap(),
        "qq"
    );
    assert_eq!(
        link_install_id("ssh://git@github.com/xinxiuzhu/nuono-plugin-store.git").unwrap(),
        "store"
    );
    assert_eq!(
        link_install_id("https://github.com/xinxiuzhu/LinkShowNN").unwrap(),
        "LinkShowNN"
    );
    assert_eq!(
        link_install_id("https://github.com/xinxiuzhu/nuono-adapter-demo-2").unwrap(),
        "demo-2"
    );
}

#[test]
fn link_install_id_rejects_urls_without_a_valid_name() {
    assert!(link_install_id("https://github.com").is_err());
    assert!(link_install_id("https://github.com/xinxiuzhu/nuono-adapter-").is_err());
    assert!(link_install_id("https://github.com/xinxiuzhu/hub").is_err());
    assert!(link_install_id("file:///tmp/nuono-adapter-demo").is_err());
    assert!(link_install_id("").is_err());
}

fn sample_store_plugin() -> StorePlugin {
    StorePlugin {
        kind: SourceKind::Plugin,
        id: "demo".into(),
        name: "Demo".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new(),
        repo_url: "https://example.com/demo.git".into(),
        pinned_commit: None,
        license: None,
        updated_at: None,
        installed: false,
        installed_version: None,
        installed_commit: None,
        update_available: false,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        icon_url: None,
        sdk_profile: None,
    }
}

#[test]
fn precompiled_catalog_keeps_running_plugins_without_source() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("demo");
    let running = nuono_tooling::source_build::SourcePlugin {
        version: "1.2.3".into(),
        commit: Some("compiled-commit".into()),
        ..Default::default()
    };
    let mut plugin = sample_store_plugin();
    mark_catalog_state(root.path(), &mut plugin, &target, Some(&running), false);
    assert!(!plugin.installed);
    assert_eq!(plugin.running_version.as_deref(), Some("1.2.3"));
    assert_eq!(plugin.running_commit.as_deref(), Some("compiled-commit"));
    assert!(!plugin.pending_restart);

    mark_catalog_state(root.path(), &mut plugin, &target, Some(&running), true);
    assert!(
        plugin.pending_restart,
        "source removal still requires a restart"
    );
}

#[test]
fn catalog_compares_local_source_only_for_source_deployments() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("demo");
    std::fs::create_dir_all(target.join("src")).unwrap();
    std::fs::write(
        target.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='1.0.0'\n",
    )
    .unwrap();
    let source = target.join("src/lib.rs");
    std::fs::write(&source, "pub const VALUE: u8 = 1;\n").unwrap();
    let running = nuono_tooling::source_build::source_identity(&target).unwrap();
    let mut plugin = sample_store_plugin();
    mark_catalog_state(root.path(), &mut plugin, &target, Some(&running), true);
    assert!(!plugin.pending_restart);

    std::fs::write(&source, "pub const VALUE: u8 = 2;\n").unwrap();
    mark_catalog_state(root.path(), &mut plugin, &target, Some(&running), true);
    assert!(
        plugin.pending_restart,
        "same-version source edits must be detected"
    );
    mark_catalog_state(root.path(), &mut plugin, &target, Some(&running), false);
    assert!(
        !plugin.pending_restart,
        "exported programs cannot apply local source edits"
    );

    mark_catalog_state(root.path(), &mut plugin, &target, None, true);
    assert!(
        plugin.pending_restart,
        "new source plugins need to be loaded"
    );
    mark_catalog_state(root.path(), &mut plugin, &target, None, false);
    assert!(!plugin.pending_restart);
}

#[test]
fn commit_validation_requires_full_hex_sha() {
    assert!(is_valid_commit("0123456789abcdef0123456789abcdef01234567"));
    assert!(
        !is_valid_commit("0123456789abcdef"),
        "短 SHA 有歧义，必须拒绝"
    );
    assert!(!is_valid_commit("0123456789abcdef0123456789abcdef0123456g"));
    assert!(!is_valid_commit(""));
}

#[test]
fn store_source_cannot_be_replaced_by_install_body() {
    let plugin = sample_store_plugin();
    assert!(select_repo(Some("https://evil.example/demo.git"), Some(&plugin)).is_err());
    assert!(select_repo(Some("http://example.com/demo.git"), Some(&plugin)).is_err());
    assert_eq!(select_repo(None, Some(&plugin)).unwrap(), plugin.repo_url);
    assert_eq!(
        select_repo(Some(&plugin.repo_url), Some(&plugin)).unwrap(),
        plugin.repo_url
    );
    assert_eq!(
        select_repo(Some("https://EXAMPLE.COM/demo/"), Some(&plugin)).unwrap(),
        plugin.repo_url
    );
}

#[test]
fn repo_identity_normalizes_protocols_suffixes_and_case() {
    let variants = [
        "https://github.com/MoonShadow1976/nuono-plugin-memes-api.git",
        "https://github.com/MoonShadow1976/nuono-plugin-memes-api",
        "https://github.com/moonshadow1976/nuono-plugin-memes-api/",
        "git@github.com:MoonShadow1976/nuono-plugin-memes-api.git",
        "ssh://git@github.com/MoonShadow1976/nuono-plugin-memes-api.git",
    ];
    for url in variants {
        assert_eq!(
            canonical_repo_key(url).as_deref(),
            Some("github.com/moonshadow1976/nuono-plugin-memes-api"),
            "failed to normalize {url}"
        );
        assert!(same_repo_identity(variants[0], url));
        assert!(same_store_repo(url, variants[0]));
    }
    assert!(same_repo_identity(
        "http://github.com/MoonShadow1976/nuono-plugin-memes-api",
        variants[0]
    ));
    assert!(
        !same_store_repo(
            "http://github.com/MoonShadow1976/nuono-plugin-memes-api.git",
            variants[0]
        ),
        "商店仓库校验不得允许明文 HTTP 降级"
    );
    assert!(!same_repo_identity(
        "https://github.com/other/nuono-plugin-memes-api.git",
        variants[0]
    ));
}

#[test]
fn installed_conflict_detection_blocks_duplicate_repo_package_and_id() {
    let installed = vec![InstalledSource {
        kind: SourceKind::Plugin,
        id: "memes-api".into(),
        path: PathBuf::from("/tmp/plugins/memes-api"),
        package: "nuono-plugin-memes-api".into(),
        declared_id: Some("memes_canonical".into()),
        origin: Some("https://github.com/MoonShadow1976/nuono-plugin-memes-api.git".into()),
    }];

    // 目录 ID 忽略大小写查重。
    assert!(
        find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: Some(SourceKind::Plugin),
                id: Some("Memes-API"),
                ..Default::default()
            },
        )
        .is_some()
    );
    // 同一 Git 仓库（即使不带 .git 或走 SSH 且换了目录名）必须拦截。
    assert!(
        find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: Some(SourceKind::Plugin),
                id: Some("nuono-plugin-memes-api"),
                repo_url: Some("https://github.com/MoonShadow1976/nuono-plugin-memes-api"),
                ..Default::default()
            },
        )
        .is_some()
    );
    // 不同仓库（如 fork）但相同 Cargo 包名（含 - / _ 与大小写差异）必须拦截。
    assert!(
        find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: Some(SourceKind::Plugin),
                id: Some("my-memes-fork"),
                repo_url: Some("https://github.com/fork/nuono-plugin-memes-api.git"),
                package: Some("Nuono_Plugin_Memes_Api"),
                ..Default::default()
            },
        )
        .is_some()
    );
    // 同声明 ID 必须拦截。
    assert!(
        find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: Some(SourceKind::Plugin),
                id: Some("another-dir"),
                declared_id: Some("MEMES_CANONICAL"),
                ..Default::default()
            },
        )
        .is_some()
    );
    // 无关扩展正常放行。
    assert!(
        find_installed_conflict(
            &installed,
            &InstallCandidate {
                kind: Some(SourceKind::Plugin),
                id: Some("unrelated"),
                repo_url: Some("https://github.com/example/unrelated.git"),
                package: Some("nuono-plugin-unrelated"),
                declared_id: Some("unrelated"),
            },
        )
        .is_none()
    );
}

#[test]
fn store_catalog_merges_link_installed_extension_by_repo_without_duplicate_cards() {
    let root = tempfile::tempdir().unwrap();
    let installed_dir = root.path().join("plugins/memes-api");
    std::fs::create_dir_all(&installed_dir).unwrap();
    std::fs::write(
        installed_dir.join("Cargo.toml"),
        "[package]\nname = \"nuono-plugin-memes-api\"\nversion = \"0.3.0\"\nauthors = [\"MoonShadow1976\"]\nlicense = \"GPL-3.0-only\"\n",
    )
    .unwrap();

    let mut published = sample_store_plugin();
    published.id = "nuono-plugin-memes-api".into();
    published.name = "表情包制作".into();
    published.version = "0.3.0".into();
    published.author = "MoonShadow1976".into();
    published.repo_url = "https://github.com/MoonShadow1976/nuono-plugin-memes-api.git".into();

    let installed = vec![InstalledSource {
        kind: SourceKind::Plugin,
        id: "memes-api".into(),
        path: installed_dir,
        package: "nuono-plugin-memes-api".into(),
        declared_id: None,
        origin: Some("https://github.com/MoonShadow1976/nuono-plugin-memes-api".into()),
    }];

    let merged = merge_installed_into_catalog(root.path(), vec![published], &installed, &[], true);
    assert_eq!(merged.len(), 1, "同一仓库不应同时显示两张卡片");
    assert_eq!(merged[0].name, "表情包制作");
    assert_eq!(merged[0].id, "memes-api");
    assert!(merged[0].installed);
    assert_eq!(merged[0].installed_version.as_deref(), Some("0.3.0"));
}

#[test]
fn store_catalog_excludes_unpublished_local_and_running_extensions() {
    let root = tempfile::tempdir().unwrap();
    let local_plugin = root.path().join("plugins/LinkShowNN");
    std::fs::create_dir_all(&local_plugin).unwrap();
    std::fs::write(
        local_plugin.join("Cargo.toml"),
        "[package]\nname = \"linkshownn\"\nversion = \"0.1.0\"\nlicense = \"Apache-2.0\"\n",
    )
    .unwrap();

    let mut published = sample_store_plugin();
    published.id = "nuono-plugin-memes-api".into();
    published.name = "表情包制作".into();
    published.repo_url = "https://github.com/MoonShadow1976/nuono-plugin-memes-api.git".into();

    let installed = vec![InstalledSource {
        kind: SourceKind::Plugin,
        id: "LinkShowNN".into(),
        path: local_plugin,
        package: "linkshownn".into(),
        declared_id: None,
        origin: Some("https://github.com/xinxiuzhu/LinkShowNN.git".into()),
    }];
    let running = vec![nuono_tooling::source_build::SourcePlugin {
        kind: SourceKind::Plugin,
        id: "LinkShowNN".into(),
        package: "linkshownn".into(),
        version: "0.1.0".into(),
        commit: None,
        source_hash: "0".repeat(64),
        runtime_name: Some("LinkShowNN".into()),
    }];

    let merged =
        merge_installed_into_catalog(root.path(), vec![published], &installed, &running, true);
    assert_eq!(
        merged.len(),
        1,
        "未上架的本地或运行中扩展不应出现在商店目录"
    );
    assert_eq!(merged[0].id, "nuono-plugin-memes-api");
    assert!(!merged[0].installed);
}

#[test]
fn installed_extensions_includes_unpublished_local_and_pending_restart_entries() {
    let root = tempfile::tempdir().unwrap();
    let local_plugin = root.path().join("plugins/LinkShowNN");
    std::fs::create_dir_all(&local_plugin).unwrap();
    std::fs::write(
        local_plugin.join("Cargo.toml"),
        "[package]\nname = \"linkshownn\"\nversion = \"0.1.0\"\ndescription = \"多站点链接解析\"\nauthors = [\"Nuono <dev@example.com>\"]\nlicense = \"Apache-2.0\"\n[package.metadata.nuono]\nname = \"链接解析\"\n",
    )
    .unwrap();

    let local_adapter = root.path().join("adapters/my_adapter");
    std::fs::create_dir_all(&local_adapter).unwrap();
    std::fs::write(
        local_adapter.join("Cargo.toml"),
        "[package]\nname = \"nuono-adapter-my\"\nversion = \"0.2.0\"\n[package.metadata.nuono]\nkind = \"adapter\"\nname = \"私有适配器\"\n",
    )
    .unwrap();

    let installed = vec![
        InstalledSource {
            kind: SourceKind::Plugin,
            id: "LinkShowNN".into(),
            path: local_plugin.clone(),
            package: "linkshownn".into(),
            declared_id: None,
            origin: None,
        },
        InstalledSource {
            kind: SourceKind::Adapter,
            id: "my_adapter".into(),
            path: local_adapter,
            package: "nuono-adapter-my".into(),
            declared_id: None,
            origin: None,
        },
    ];
    let local_identity = nuono_tooling::source_build::source_identity(&local_plugin).unwrap();
    let running = vec![
        nuono_tooling::source_build::SourcePlugin {
            kind: SourceKind::Plugin,
            id: "LinkShowNN".into(),
            package: "linkshownn".into(),
            version: "0.1.0".into(),
            commit: local_identity.commit,
            source_hash: local_identity.source_hash,
            runtime_name: Some("LinkShowNN".into()),
        },
        nuono_tooling::source_build::SourcePlugin {
            kind: SourceKind::Plugin,
            id: "removed_plugin".into(),
            package: "nuono-plugin-removed".into(),
            version: "0.3.0".into(),
            commit: None,
            source_hash: "1".repeat(64),
            runtime_name: Some("Removed".into()),
        },
    ];

    let items = collect_installed_extensions(root.path(), &installed, &running, true);
    assert_eq!(items.len(), 3);

    let link = items.iter().find(|item| item.id == "LinkShowNN").unwrap();
    assert_eq!(link.name, "链接解析");
    assert_eq!(link.author, "Nuono");
    assert_eq!(link.runtime_name.as_deref(), Some("LinkShowNN"));
    assert!(link.installed);
    assert!(!link.pending_restart);

    let adapter = items.iter().find(|item| item.id == "my_adapter").unwrap();
    assert_eq!(adapter.kind, SourceKind::Adapter);
    assert_eq!(adapter.name, "私有适配器");
    assert!(adapter.installed);
    assert!(
        adapter.pending_restart,
        "尚未编译进运行程序的本地适配器应标记待重启"
    );

    let removed = items
        .iter()
        .find(|item| item.id == "removed_plugin")
        .unwrap();
    assert!(!removed.installed);
    assert!(
        removed.pending_restart,
        "源码已卸载但仍在运行的插件应标记待重启"
    );
    assert_eq!(removed.runtime_name.as_deref(), Some("Removed"));
}

#[test]
fn local_toml_is_parsed_as_toml_and_invalid_json_is_rejected() {
    let root = std::env::temp_dir().join(format!("nuono-local-catalog-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("plugin.toml"),
        "[plugin]\nname = 'A = B' # a comment\nrepo = 'https://example.com/plugin.git'\n",
    )
    .unwrap();
    assert_eq!(
        read_store_plugin(&root, "demo").unwrap().unwrap().name,
        "A = B"
    );
    std::fs::write(root.join("plugin.json"), "{invalid = 'not json'}").unwrap();
    assert!(read_store_plugin(&root, "demo").is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn update_without_tags_detects_commit_and_failed_build_restores_source_and_pin() {
    let root = std::env::temp_dir().join(format!("nuono-store-update-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    successful_git(git_at(&root, &["-c", "init.templateDir=", "init"]).await).unwrap();
    let commit = || {
        [
            "-c",
            "user.name=Nuono Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
        ]
    };
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='1.0.0'\n",
    )
    .unwrap();
    successful_git(git_at(&root, &["add", "Cargo.toml"]).await).unwrap();
    successful_git(git_at(&root, &commit()).await).unwrap();
    let old = installed_commit(&root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='1.0.1'\n",
    )
    .unwrap();
    successful_git(git_at(&root, &["add", "Cargo.toml"]).await).unwrap();
    successful_git(git_at(&root, &commit()).await).unwrap();
    let new = installed_commit(&root).unwrap();
    successful_git(git_at(&root, &["checkout", "--detach", &old]).await).unwrap();
    std::fs::write(root.join(".nuono-pin"), format!("{old}\n")).unwrap();
    let mut plugin = sample_store_plugin();
    plugin.pinned_commit = Some(new.clone());
    mark_installed(&mut plugin, &root);
    assert!(
        plugin.update_available,
        "update detection must work without tags"
    );
    assert_eq!(plugin.installed_version.as_deref(), Some("1.0.0"));
    let error = checkout_and_build(&root, &new, |path| async move {
        assert!(
            std::fs::read_to_string(path.join("Cargo.toml"))
                .unwrap()
                .contains("1.0.1")
        );
        Err("fixture compile failure".into())
    })
    .await
    .unwrap_err();
    assert!(error.contains("已恢复旧源码"));
    assert_eq!(installed_commit(&root).unwrap(), old);
    assert_eq!(
        std::fs::read_to_string(root.join(".nuono-pin")).unwrap(),
        format!("{old}\n")
    );
    checkout_and_build(&root, &new, |_| async { Ok(()) })
        .await
        .unwrap();
    mark_installed(&mut plugin, &root);
    assert!(!plugin.update_available);
    assert_eq!(
        std::fs::read_to_string(root.join(".nuono-pin")).unwrap(),
        format!("{new}\n")
    );

    // 本地提交领先于商店固定提交时，绝不能标记为「可更新」（否则会诱发版本回退）。
    let mut older_store = sample_store_plugin();
    older_store.version = "1.0.0".into();
    older_store.pinned_commit = Some(old.clone());
    mark_installed(&mut older_store, &root);
    assert!(
        !older_store.update_available,
        "local commit ahead of store pinned commit must not be flagged as updatable"
    );

    // 商店提交尚未在本地缓存时，若本地 semver 已高于商店版本，也不得提示更新。
    let mut uncached_older = sample_store_plugin();
    uncached_older.version = "1.0.0".into();
    uncached_older.pinned_commit = Some("1111111111111111111111111111111111111111".into());
    mark_installed(&mut uncached_older, &root);
    assert!(!uncached_older.update_available);

    std::fs::remove_dir_all(root).unwrap();
}
