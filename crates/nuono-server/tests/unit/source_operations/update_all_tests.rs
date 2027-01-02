use super::*;

fn allow_any_remote(_: &str) -> bool {
    true
}

async fn git_ok(dir: &Path, args: &[&str]) -> String {
    git::run_git(dir, args)
        .await
        .unwrap_or_else(|error| panic!("git {args:?} in {} failed: {error}", dir.display()))
}

async fn init_bare_with_commit(
    root: &Path,
    name: &str,
    files: &[(&str, &str)],
) -> (PathBuf, PathBuf, String) {
    let bare = root.join(format!("{name}-origin.git"));
    fs::create_dir_all(&bare).unwrap();
    git_ok(
        &bare,
        &["-c", "init.templateDir=", "init", "--bare", "-b", "main"],
    )
    .await;

    let seed = root.join(format!("{name}-seed"));
    fs::create_dir_all(&seed).unwrap();
    git_ok(&seed, &["-c", "init.templateDir=", "init", "-b", "main"]).await;
    for (relative, content) in files {
        let path = seed.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    git_ok(&seed, &["add", "."]).await;
    git_ok(
        &seed,
        &[
            "-c",
            "user.name=Nuono Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "initial",
        ],
    )
    .await;
    git_ok(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]).await;
    git_ok(&seed, &["push", "-u", "origin", "main"]).await;
    let commit = git::current_commit(&seed).await.unwrap();
    (bare, seed, commit)
}

async fn push_update(seed: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (relative, content) in files {
        let path = seed.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    git_ok(seed, &["add", "."]).await;
    git_ok(
        seed,
        &[
            "-c",
            "user.name=Nuono Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
        ],
    )
    .await;
    git_ok(seed, &["push", "origin", "main"]).await;
    git::current_commit(seed).await.unwrap()
}

fn plugin_manifest(name: &str, version: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n\n[workspace]\n\n[dependencies]\nnuono-plugin = \"0.0.3\"\n"
    )
}

fn adapter_manifest(name: &str, version: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n\n[workspace]\n\n[package.metadata.nuono]\nkind = \"adapter\"\n\n[dependencies]\nnuono-adapter = \"0.0.3\"\n"
    )
}

#[tokio::test]
async fn framework_check_detects_up_to_date_fast_forward_ahead_diverged_dirty_and_detached() {
    let temp = tempfile::tempdir().unwrap();
    let (bare, seed, v1) = init_bare_with_commit(
        temp.path(),
        "nuono",
        &[(
            "Cargo.toml",
            "[workspace]\n[workspace.package]\nversion = \"0.0.2\"\n",
        )],
    )
    .await;

    let work = temp.path().join("work");
    git_ok(
        temp.path(),
        &["clone", &bare.to_string_lossy(), &work.to_string_lossy()],
    )
    .await;

    let network = source_build::SourceNetwork::default();

    // 生产校验器必须拒绝本地文件路径远端。
    assert!(matches!(
        check_framework_repo(&work, is_valid_repo_url, &network).await,
        FrameworkCheck::Skipped { ref reason, .. } if reason.contains("地址无效")
    ));

    // 与远端一致 -> UpToDate。
    assert_eq!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::UpToDate {
            commit: v1.clone(),
            version: Some("0.0.2".into()),
        }
    );

    // 远端推送新提交 -> 可快进更新。
    let v2 = push_update(
        &seed,
        &[(
            "Cargo.toml",
            "[workspace]\n[workspace.package]\nversion = \"0.0.3\"\n",
        )],
        "bump to 0.0.3",
    )
    .await;
    assert_eq!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::UpdateAvailable(FrameworkUpdate {
            branch: "main".into(),
            from: v1.clone(),
            to: v2.clone(),
            behind: 1,
            from_version: Some("0.0.2".into()),
            was_detached: false,
        })
    );

    // 有未提交的跟踪文件修改 -> 安全跳过。
    fs::write(work.join("Cargo.toml"), "# dirty\n").unwrap();
    assert!(matches!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::Skipped { ref reason, .. } if reason.contains("未提交")
    ));
    git_ok(&work, &["checkout", "--", "Cargo.toml"]).await;

    // 游离 HEAD 且严格落后于远端默认分支 -> 自动识别为可快进自愈更新。
    git_ok(&work, &["checkout", "--detach", &v1]).await;
    let detached_update = FrameworkUpdate {
        branch: "main".into(),
        from: v1.clone(),
        to: v2.clone(),
        behind: 1,
        from_version: Some("0.0.2".into()),
        was_detached: true,
    };
    assert_eq!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::UpdateAvailable(detached_update.clone())
    );
    // 验证游离 HEAD 升级后切回 main 分支，失败回滚时恢复游离原提交。
    let mut rollback = RollbackPlan::default();
    apply_source_updates(&work, Some(&detached_update), &[], &[], &mut rollback)
        .await
        .unwrap();
    assert_eq!(git::current_branch(&work).await.as_deref(), Some("main"));
    assert_eq!(git::current_commit(&work).await.unwrap(), v2);
    rollback.restore(&work).await.unwrap();
    assert_eq!(git::current_branch(&work).await, None);
    assert_eq!(git::current_commit(&work).await.unwrap(), v1);
    git_ok(&work, &["checkout", "main"]).await;

    // 本地产生分叉提交 -> 安全跳过。
    fs::write(work.join("local.txt"), "diverged\n").unwrap();
    git_ok(&work, &["add", "local.txt"]).await;
    git_ok(
        &work,
        &[
            "-c",
            "user.name=Nuono Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "local diverged",
        ],
    )
    .await;
    assert!(matches!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::Skipped { ref reason, .. } if reason.contains("分叉")
    ));

    // 本地严格领先远端 -> LocalAhead（不报错误也不强行回退）。
    git_ok(&work, &["reset", "--hard", &v2]).await;
    fs::write(work.join("ahead.txt"), "ahead\n").unwrap();
    git_ok(&work, &["add", "ahead.txt"]).await;
    git_ok(
        &work,
        &[
            "-c",
            "user.name=Nuono Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "local ahead",
        ],
    )
    .await;
    let ahead_head = git::current_commit(&work).await.unwrap();
    assert_eq!(
        check_framework_repo(&work, allow_any_remote, &network).await,
        FrameworkCheck::LocalAhead {
            commit: ahead_head,
            version: Some("0.0.3".into()),
            ahead: 1,
        }
    );
}

#[tokio::test]
async fn apply_and_rollback_restores_framework_and_all_extensions_including_pins() {
    let temp = tempfile::tempdir().unwrap();
    let (fw_bare, fw_seed, fw_v1) = init_bare_with_commit(
        temp.path(),
        "fw",
        &[(
            "Cargo.toml",
            "[workspace]\n[workspace.package]\nversion = \"0.0.2\"\n",
        )],
    )
    .await;
    let (plugin_bare, plugin_seed, plugin_v1) = init_bare_with_commit(
        temp.path(),
        "demo-plugin",
        &[
            ("Cargo.toml", &plugin_manifest("demo-plugin", "0.1.0")),
            ("src/lib.rs", "pub fn v() -> u8 { 1 }\n"),
        ],
    )
    .await;
    let (adapter_bare, adapter_seed, adapter_v1) = init_bare_with_commit(
        temp.path(),
        "demo-adapter",
        &[
            ("Cargo.toml", &adapter_manifest("demo-adapter", "0.1.0")),
            ("src/lib.rs", "pub fn v() -> u8 { 1 }\n"),
        ],
    )
    .await;

    let work = temp.path().join("workspace");
    git_ok(
        temp.path(),
        &["clone", &fw_bare.to_string_lossy(), &work.to_string_lossy()],
    )
    .await;
    fs::create_dir_all(work.join("plugins")).unwrap();
    fs::create_dir_all(work.join("adapters")).unwrap();
    let plugin_dir = work.join("plugins/demo");
    let adapter_dir = work.join("adapters/qq");
    git_ok(
        temp.path(),
        &[
            "clone",
            &plugin_bare.to_string_lossy(),
            &plugin_dir.to_string_lossy(),
        ],
    )
    .await;
    git_ok(
        temp.path(),
        &[
            "clone",
            &adapter_bare.to_string_lossy(),
            &adapter_dir.to_string_lossy(),
        ],
    )
    .await;
    // 模拟商店安装的适配器（detached HEAD + .nuono-pin）与链接安装的插件（留在 main 分支）。
    git_ok(&adapter_dir, &["checkout", "--detach", &adapter_v1]).await;
    fs::write(adapter_dir.join(".nuono-pin"), format!("{adapter_v1}\n")).unwrap();

    let fw_v2 = push_update(
        &fw_seed,
        &[(
            "Cargo.toml",
            "[workspace]\n[workspace.package]\nversion = \"0.0.3\"\n",
        )],
        "fw 0.0.3",
    )
    .await;
    let plugin_v2 = push_update(
        &plugin_seed,
        &[("Cargo.toml", &plugin_manifest("demo-plugin", "0.2.0"))],
        "plugin 0.2.0",
    )
    .await;
    let adapter_v2 = push_update(
        &adapter_seed,
        &[("Cargo.toml", &adapter_manifest("demo-adapter", "0.2.0"))],
        "adapter 0.2.0",
    )
    .await;

    let catalog = vec![StorePlugin {
        kind: SourceKind::Adapter,
        id: "qq".into(),
        name: "QQ".into(),
        version: "0.2.0".into(),
        description: String::new(),
        author: "nuono".into(),
        repo_url: adapter_bare.to_string_lossy().into_owned(),
        pinned_commit: Some(adapter_v2.clone()),
        license: None,
        updated_at: None,
        installed: true,
        installed_version: Some("0.1.0".into()),
        installed_commit: Some(adapter_v1.clone()),
        update_available: true,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        icon_url: None,
        sdk_profile: None,
    }];

    let network = source_build::SourceNetwork::default();
    let fw_check = check_framework_repo(&work, allow_any_remote, &network).await;
    let fw_update = match fw_check {
        FrameworkCheck::UpdateAvailable(update) => update,
        other => panic!("expected framework update, got {other:?}"),
    };
    let ext_checks =
        check_installed_extensions(&work, &catalog, allow_any_remote, &network, false).await;
    assert_eq!(ext_checks.len(), 2);
    let ext_updates: Vec<_> = ext_checks
        .iter()
        .filter_map(|item| match item {
            ExtensionCheck::UpdateAvailable(update) => Some(update.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ext_updates.len(), 2);

    // 模拟原本被暂禁的插件在收到新版本后自动解除暂禁，且同时隔离另一扩展并在回滚时完整还原。
    source_build::disable_source(&plugin_dir, "旧版不兼容").unwrap();
    let mut rollback = RollbackPlan::default();
    let isolate = vec![IsolateExtension {
        kind: SourceKind::Adapter,
        id: "qq".into(),
        reason: "测试隔离".into(),
    }];
    apply_source_updates(
        &work,
        Some(&fw_update),
        &ext_updates,
        &isolate,
        &mut rollback,
    )
    .await
    .unwrap();

    assert!(!source_build::is_source_disabled(&plugin_dir));
    assert!(source_build::is_source_disabled(&adapter_dir));
    assert_eq!(git::current_commit(&work).await.unwrap(), fw_v2);
    assert_eq!(git::current_commit(&plugin_dir).await.unwrap(), plugin_v2);
    assert_eq!(git::current_commit(&adapter_dir).await.unwrap(), adapter_v2);
    assert_eq!(
        fs::read_to_string(adapter_dir.join(".nuono-pin")).unwrap(),
        format!("{adapter_v2}\n")
    );
    assert_eq!(
        fs::read_to_string(plugin_dir.join(".nuono-pin")).unwrap(),
        format!("{plugin_v2}\n")
    );

    // 模拟编译失败后执行事务回滚：框架、插件分支、适配器游离提交、`.nuono-pin` 与 `.nuono-disabled` 均需完全还原。
    rollback.restore(&work).await.unwrap();
    assert!(source_build::is_source_disabled(&plugin_dir));
    assert!(!source_build::is_source_disabled(&adapter_dir));
    assert_eq!(git::current_commit(&work).await.unwrap(), fw_v1);
    assert_eq!(git::current_commit(&plugin_dir).await.unwrap(), plugin_v1);
    assert_eq!(git::current_commit(&adapter_dir).await.unwrap(), adapter_v1);
    assert_eq!(
        fs::read_to_string(adapter_dir.join(".nuono-pin")).unwrap(),
        format!("{adapter_v1}\n")
    );
    assert!(
        !plugin_dir.join(".nuono-pin").exists(),
        "原本没有 .nuono-pin 的扩展回滚后不应残留文件"
    );
}

#[tokio::test]
async fn store_policy_mismatch_and_invalid_manifest_prevent_unsafe_extension_update() {
    let temp = tempfile::tempdir().unwrap();
    let (adapter_bare, adapter_seed, adapter_v1) = init_bare_with_commit(
        temp.path(),
        "bad-adapter",
        &[("Cargo.toml", &adapter_manifest("bad-adapter", "0.1.0"))],
    )
    .await;
    let work = temp.path().join("workspace");
    let adapter_dir = work.join("adapters/qq");
    fs::create_dir_all(work.join("adapters")).unwrap();
    git_ok(
        temp.path(),
        &[
            "clone",
            &adapter_bare.to_string_lossy(),
            &adapter_dir.to_string_lossy(),
        ],
    )
    .await;

    let mismatch_catalog = vec![StorePlugin {
        kind: SourceKind::Adapter,
        id: "qq".into(),
        name: "QQ".into(),
        version: "0.2.0".into(),
        description: String::new(),
        author: "nuono".into(),
        repo_url: "https://github.com/xinxiuzhu/nuono-adapter-qq.git".into(),
        pinned_commit: Some("a".repeat(40)),
        license: None,
        updated_at: None,
        installed: true,
        installed_version: Some("0.1.0".into()),
        installed_commit: Some(adapter_v1.clone()),
        update_available: true,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        icon_url: None,
        sdk_profile: None,
    }];
    let network = source_build::SourceNetwork::default();
    let checks =
        check_installed_extensions(&work, &mismatch_catalog, allow_any_remote, &network, false)
            .await;
    assert!(matches!(
        checks.as_slice(),
        [ExtensionCheck::Skipped { reason, .. }] if reason.contains("仓库地址与商店发布记录不一致")
    ));

    // 远端把适配器清单位篡改为普通插件 -> 清单校验必须拦截并回滚。
    let broken_v2 = push_update(
        &adapter_seed,
        &[("Cargo.toml", &plugin_manifest("not-an-adapter", "0.2.0"))],
        "break kind",
    )
    .await;
    let matching_catalog = vec![StorePlugin {
        repo_url: adapter_bare.to_string_lossy().into_owned(),
        pinned_commit: Some(broken_v2),
        ..mismatch_catalog[0].clone()
    }];
    let checks =
        check_installed_extensions(&work, &matching_catalog, allow_any_remote, &network, false)
            .await;
    let update = match checks.as_slice() {
        [ExtensionCheck::UpdateAvailable(update)] => update.clone(),
        other => panic!("expected update candidate, got {other:?}"),
    };
    let mut rollback = RollbackPlan::default();
    let error = apply_source_updates(&work, None, &[update], &[], &mut rollback)
        .await
        .unwrap_err();
    assert!(error.contains("清单校验失败"));
    rollback.restore(&work).await.unwrap();
    assert_eq!(
        git::current_commit(&work.join("adapters/qq"))
            .await
            .unwrap(),
        adapter_v1
    );
}

#[tokio::test]
async fn store_pinned_older_commit_never_downgrades_newer_local_extension() {
    let temp = tempfile::tempdir().unwrap();
    let (plugin_bare, plugin_seed, v1) = init_bare_with_commit(
        temp.path(),
        "ahead-plugin",
        &[("Cargo.toml", &plugin_manifest("ahead-plugin", "0.1.0"))],
    )
    .await;
    let v2 = push_update(
        &plugin_seed,
        &[("Cargo.toml", &plugin_manifest("ahead-plugin", "0.2.0"))],
        "release v0.2.0",
    )
    .await;
    let work = temp.path().join("workspace");
    let plugin_dir = work.join("plugins/ahead-plugin");
    fs::create_dir_all(work.join("plugins")).unwrap();
    git_ok(
        temp.path(),
        &[
            "clone",
            &plugin_bare.to_string_lossy(),
            &plugin_dir.to_string_lossy(),
        ],
    )
    .await;
    assert_eq!(git::current_commit(&plugin_dir).await.unwrap(), v2);

    // 商店目录仍停留在旧的 v1 提交，全量更新必须识别为本地领先而不是回退到 v1。
    let stale_store = vec![StorePlugin {
        kind: SourceKind::Plugin,
        id: "ahead-plugin".into(),
        name: "Ahead".into(),
        version: "0.1.0".into(),
        description: String::new(),
        author: "nuono".into(),
        repo_url: plugin_bare.to_string_lossy().into_owned(),
        pinned_commit: Some(v1.clone()),
        license: None,
        updated_at: None,
        installed: true,
        installed_version: Some("0.2.0".into()),
        installed_commit: Some(v2),
        update_available: false,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        icon_url: None,
        sdk_profile: None,
    }];
    let network = source_build::SourceNetwork::default();
    let checks =
        check_installed_extensions(&work, &stale_store, allow_any_remote, &network, false).await;
    assert!(matches!(
        checks.as_slice(),
        [ExtensionCheck::LocalAhead { id, ahead: 1, ahead_of_store: true, .. }] if id == "ahead-plugin"
    ));

    // 当远端仓库继续推送 v3 时，已领先商店固定版本（v1）的本地扩展（v2）应自动追踪远端并升级至 v3。
    fs::write(
        plugin_seed.join("Cargo.toml"),
        "[package]\nname = \"ahead-plugin\"\nversion = \"0.3.0\"\nedition = \"2024\"\n\n[package.metadata.nuono]\nkind = \"plugin\"\nid = \"ahead-plugin\"\n",
    )
    .unwrap();
    git_ok(&plugin_seed, &["add", "."]).await;
    git_ok(&plugin_seed, &["commit", "-m", "v3"]).await;
    git_ok(&plugin_seed, &["push", "origin", "HEAD"]).await;
    let v3 = git::current_commit(&plugin_seed).await.unwrap();

    let follow_checks =
        check_installed_extensions(&work, &stale_store, allow_any_remote, &network, false).await;
    assert!(matches!(
        follow_checks.as_slice(),
        [ExtensionCheck::UpdateAvailable(update)] if update.id == "ahead-plugin" && update.to == v3
    ));

    // 即使本地停留在商店固定版本 v1，开启 follow_upstream 后也会直接跳过商店锁定并更新至远端 v3。
    git_ok(&plugin_dir, &["checkout", "--detach", &v1]).await;
    let pinned_checks =
        check_installed_extensions(&work, &stale_store, allow_any_remote, &network, false).await;
    assert!(matches!(
        pinned_checks.as_slice(),
        [ExtensionCheck::UpToDate { id, .. }] if id == "ahead-plugin"
    ));
    let upstream_checks =
        check_installed_extensions(&work, &stale_store, allow_any_remote, &network, true).await;
    assert!(matches!(
        upstream_checks.as_slice(),
        [ExtensionCheck::UpdateAvailable(update)] if update.id == "ahead-plugin" && update.to == v3
    ));
}

#[test]
fn up_to_date_summary_lists_each_extension_name_and_status() {
    let framework = FrameworkCheck::UpToDate {
        commit: "7605a87000000000000000000000000000000000".into(),
        version: Some("0.0.32".into()),
    };
    let extensions = vec![
        ExtensionCheck::UpToDate {
            kind: SourceKind::Plugin,
            id: "alpha".into(),
            version: Some("0.1.0".into()),
            commit: "1111111000000000000000000000000000000000".into(),
        },
        ExtensionCheck::LocalAhead {
            kind: SourceKind::Plugin,
            id: "WuWaNN".into(),
            version: Some("0.1.3".into()),
            commit: "7909210000000000000000000000000000000000".into(),
            ahead: 3,
            ahead_of_store: true,
        },
        ExtensionCheck::Skipped {
            kind: SourceKind::Adapter,
            id: "napcat".into(),
            reason: "有未提交的本地修改".into(),
        },
    ];
    let summary = format_up_to_date_summary(&framework, &extensions, None);
    assert!(
        summary.contains("插件 alpha（v0.1.0 · 1111111）：已是最新"),
        "{summary}"
    );
    assert!(
        summary
            .contains("插件 WuWaNN（v0.1.3 · 7909210）：已是远端最新（领先商店固定版本 3 个提交）"),
        "{summary}"
    );
    assert!(
        summary.contains("适配器 napcat：已跳过（有未提交的本地修改）"),
        "{summary}"
    );
}

#[test]
fn tee_build_output_persists_job_log_and_captures_error_tail_for_chat() {
    let temp = tempfile::tempdir().unwrap();
    let job_log = jobs::log_output(temp.path().to_path_buf(), "chat-job-1".into());
    let captured = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
        MAX_CAPTURED_BUILD_LINES,
    )));
    let sink = tee_build_output(job_log, Some(captured.clone()));

    sink("   Compiling nuono-runtime v0.0.17");
    sink("error[E0425]: cannot find value `missing` in this scope");
    sink("error: could not compile `demo-plugin`");

    let persisted = fs::read_to_string(temp.path().join("chat-job-1.log")).unwrap();
    assert!(persisted.contains("Compiling nuono-runtime v0.0.17"));
    assert!(persisted.contains("error[E0425]: cannot find value `missing` in this scope"));
    assert!(persisted.contains("error: could not compile `demo-plugin`"));

    let detail = captured_error_detail(&captured, "构建失败");
    assert!(detail.contains("构建失败"));
    assert!(detail.contains("error[E0425]"));
    assert!(detail.contains("could not compile"));
}
