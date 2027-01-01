//! 源码操作任务账本、恢复与状态对账单元测试。

use super::executor::{adopt_manifest_identity, enforce_link_install_store_policy};
use super::submit::resolve_link_install_id;
use super::*;
use nuono_tooling::recovery::{read_job, recover_before_build};
fn job(operation: &str) -> StoreJob {
    StoreJob {
        kind: SourceKind::Plugin,
        id: uuid::Uuid::new_v4().to_string(),
        plugin_id: "demo".into(),
        operation: operation.into(),
        phase: "building".into(),
        message: String::new(),
        error: None,
        created_at: "2026-01-01".into(),
        updated_at: "2026-01-01".into(),
        repo_url: None,
        previous_commit: None,
        previous_branch: None,
        target_commit: None,
        expected_source_commit: None,
        source_switched: Some(false),
        staged_name: Some(".nuono-removed-fixture".into()),
        runtime_name: None,
        previously_enabled: false,
        purge_config: false,
        purge_data: false,
        follow_upstream: false,
        expected: None,
        artifact: None,
        failed_extensions: Vec::new(),
        owner_pid: std::process::id(),
        log: String::new(),
        last_log_line: None,
    }
}
#[test]
fn same_id_in_another_source_kind_cannot_apply_or_satisfy_an_uninstall() {
    let mut job = job("install");
    job.kind = SourceKind::Adapter;
    let mut source = SourcePlugin {
        kind: SourceKind::Adapter,
        id: "demo".into(),
        source_hash: "selected".into(),
        ..Default::default()
    };
    job.expected = Some(source.clone());
    assert!(job_is_applied(&job, &[source.clone()]));
    source.kind = SourceKind::Plugin;
    assert!(!job_is_applied(&job, &[source.clone()]));
    job.operation = "uninstall".into();
    assert!(job_is_applied(&job, &[source]));
}

#[test]
fn obsolete_failed_jobs_auto_clear_when_running_code_moves_forward() {
    let mut framework = job("framework_checkout");
    framework.phase = "failed".into();
    framework.plugin_id = "nuono".into();
    framework.previous_commit = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
    framework.target_commit = Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into());
    framework.owner_pid = 100;

    // 同一进程内刚失败，不能立刻自动消警。
    assert!(!failed_job_is_obsolete(
        &framework,
        &[],
        Some("cccccccccccccccccccccccccccccccccccccccc"),
        100
    ));
    // 重启后仍在旧提交，保留告警。
    assert!(!failed_job_is_obsolete(
        &framework,
        &[],
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        200
    ));
    // 重启后已切到更新提交，自动归档。
    assert!(failed_job_is_obsolete(
        &framework,
        &[],
        Some("cccccccccccccccccccccccccccccccccccccccc"),
        200
    ));

    let mut plugin_update = job("update");
    plugin_update.phase = "failed".into();
    plugin_update.plugin_id = "linkshownn".into();
    plugin_update.previous_commit = Some("1111111111111111111111111111111111111111".into());
    let running_old = [SourcePlugin {
        kind: SourceKind::Plugin,
        id: "linkshownn".into(),
        commit: Some("1111111111111111111111111111111111111111".into()),
        ..Default::default()
    }];
    let running_new = [SourcePlugin {
        kind: SourceKind::Plugin,
        id: "linkshownn".into(),
        commit: Some("2222222222222222222222222222222222222222".into()),
        ..Default::default()
    }];
    assert!(!failed_job_is_obsolete(
        &plugin_update,
        &running_old,
        None,
        200
    ));
    assert!(failed_job_is_obsolete(
        &plugin_update,
        &running_new,
        None,
        200
    ));
}
#[test]
fn interrupted_adapter_install_recovers_only_the_adapter_directory() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("adapters/demo")).unwrap();
    fs::create_dir_all(root.path().join("plugins/demo")).unwrap();
    fs::write(
        root.path().join("adapters/demo/Cargo.toml"),
        "broken candidate",
    )
    .unwrap();
    fs::write(
        root.path().join("plugins/demo/Cargo.toml"),
        "unrelated plugin",
    )
    .unwrap();
    let mut job = job("install");
    job.kind = SourceKind::Adapter;
    job.owner_pid = 0;
    persist(&root.path().join("data/runtime/plugin-jobs"), &job).unwrap();
    recover_before_build(root.path()).unwrap();
    assert!(!root.path().join("adapters/demo").exists());
    assert!(
        root.path()
            .join("adapters/.nuono-removed-fixture/Cargo.toml")
            .exists()
    );
    assert_eq!(
        fs::read_to_string(root.path().join("plugins/demo/Cargo.toml")).unwrap(),
        "unrelated plugin"
    );
}

const ADAPTER_MANIFEST: &str = "[package]\nname = \"demo-adapter\"\nversion = \"0.1.0\"\n\n[workspace]\n\n[package.metadata.nuono]\nkind = \"adapter\"\n";
const PLUGIN_MANIFEST: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[workspace]\n";

fn staged_install(root: &FsPath, job: &StoreJob, manifest: &str) -> PathBuf {
    let staged = root
        .join(SourceKind::Plugin.directory())
        .join(job.staged_name.as_ref().unwrap());
    fs::create_dir_all(&staged).unwrap();
    fs::write(staged.join("Cargo.toml"), manifest).unwrap();
    staged
}

#[test]
fn link_install_adopts_adapter_manifest_and_moves_source() {
    let root = tempfile::tempdir().unwrap();
    let jobs = root.path().join("data/runtime/plugin-jobs");
    let mut job = job("install");
    job.repo_url = Some("https://example.invalid/nuono-adapter-demo.git".into());
    job.staged_name = Some(".nuono-install-fixture".into());
    let staged = staged_install(root.path(), &job, ADAPTER_MANIFEST);

    let moved = adopt_manifest_identity(root.path(), &jobs, &mut job, &staged, true, None).unwrap();

    assert_eq!(job.kind, SourceKind::Adapter);
    assert_eq!(job.plugin_id, "demo");
    assert_eq!(moved, root.path().join("adapters/.nuono-install-fixture"));
    assert!(moved.join("Cargo.toml").is_file());
    assert!(!staged.exists());
    assert_eq!(read_job(&jobs, &job.id).unwrap().kind, SourceKind::Adapter);
    assert!(
        fs::read_to_string(jobs.join(format!("{}.log", job.id)))
            .unwrap()
            .contains("adapters/")
    );
}

#[test]
fn link_install_aligns_default_id_with_store_or_manifest() {
    let root = tempfile::tempdir().unwrap();
    let jobs = root.path().join("data/runtime/plugin-jobs");

    // 未填自定义 ID 时，默认对齐 Cargo.toml 的 package.name，与商店目录保持同一目录名。
    let mut memes = job("install");
    memes.plugin_id = "memes-api".into();
    memes.repo_url = Some("https://github.com/MoonShadow1976/nuono-plugin-memes-api".into());
    memes.staged_name = Some(".nuono-install-memes".into());
    let staged = staged_install(
        root.path(),
        &memes,
        "[package]\nname = \"nuono-plugin-memes-api\"\nversion = \"0.3.0\"\n\n[workspace]\n",
    );
    adopt_manifest_identity(root.path(), &jobs, &mut memes, &staged, false, None).unwrap();
    assert_eq!(memes.kind, SourceKind::Plugin);
    assert_eq!(memes.plugin_id, "nuono-plugin-memes-api");
    assert_eq!(
        read_job(&jobs, &memes.id).unwrap().plugin_id,
        "nuono-plugin-memes-api"
    );

    // 适配器在 [package.metadata.nuono] 声明了规范 ID 时，自动对齐该 ID（如 qq -> qq_official）。
    let mut qq = job("install");
    qq.plugin_id = "qq".into();
    qq.repo_url = Some("https://github.com/xinxiuzhu/nuono-adapter-qq.git".into());
    qq.staged_name = Some(".nuono-install-qq".into());
    let staged = staged_install(
        root.path(),
        &qq,
        "[package]\nname = \"nuono-adapter-qq\"\nversion = \"0.1.0\"\n\n[workspace]\n\n[package.metadata.nuono]\nkind = \"adapter\"\nid = \"qq_official\"\n",
    );
    let moved = adopt_manifest_identity(root.path(), &jobs, &mut qq, &staged, false, None).unwrap();
    assert_eq!(qq.kind, SourceKind::Adapter);
    assert_eq!(qq.plugin_id, "qq_official");
    assert_eq!(moved, root.path().join("adapters/.nuono-install-qq"));

    // 商店目录若显式覆盖了 ID，优先对齐商店规范 ID。
    let mut overridden = job("install");
    overridden.plugin_id = "demo".into();
    overridden.repo_url = Some("https://github.com/example/demo.git".into());
    overridden.staged_name = Some(".nuono-install-store-id".into());
    let staged = staged_install(root.path(), &overridden, PLUGIN_MANIFEST);
    adopt_manifest_identity(
        root.path(),
        &jobs,
        &mut overridden,
        &staged,
        false,
        Some((SourceKind::Plugin, "store-canonical-demo")),
    )
    .unwrap();
    assert_eq!(overridden.plugin_id, "store-canonical-demo");
}

#[test]
fn link_install_keeps_plugin_and_store_installs_never_switch() {
    let root = tempfile::tempdir().unwrap();
    let jobs = root.path().join("data/runtime/plugin-jobs");
    let mut link = job("install");
    link.repo_url = Some("https://example.invalid/demo.git".into());
    link.staged_name = Some(".nuono-install-plugin".into());
    let staged = staged_install(root.path(), &link, PLUGIN_MANIFEST);
    let kept =
        adopt_manifest_identity(root.path(), &jobs, &mut link, &staged, false, None).unwrap();
    assert_eq!(kept, staged);
    assert_eq!(link.kind, SourceKind::Plugin);
    assert_eq!(link.plugin_id, "demo");
    assert!(!jobs.join(format!("{}.json", link.id)).exists());

    // 商店安装没有仓库地址，类型与 ID 以商店清单为准，不根据源码清单改写。
    let mut store = job("install");
    store.staged_name = Some(".nuono-install-store".into());
    let staged = staged_install(root.path(), &store, ADAPTER_MANIFEST);
    let kept =
        adopt_manifest_identity(root.path(), &jobs, &mut store, &staged, false, None).unwrap();
    assert_eq!(kept, staged);
    assert_eq!(store.kind, SourceKind::Plugin);
    assert_eq!(store.plugin_id, "demo");
    assert!(!root.path().join("adapters/.nuono-install-store").exists());
}

#[test]
fn link_install_id_respects_custom_or_derives_from_repo() {
    assert_eq!(
        resolve_link_install_id("https://github.com/xinxiuzhu/nuono-adapter-qq.git", None).unwrap(),
        "qq"
    );
    assert_eq!(
        resolve_link_install_id(
            "https://github.com/xinxiuzhu/nuono-adapter-qq.git",
            Some("   "),
        )
        .unwrap(),
        "qq"
    );
    assert_eq!(
        resolve_link_install_id(
            "https://github.com/xinxiuzhu/nuono-adapter-qq.git",
            Some("qq-fork"),
        )
        .unwrap(),
        "qq-fork"
    );
    // 仓库名撞保留字时，用户可通过显式 ID 正常安装。
    assert_eq!(
        resolve_link_install_id("https://github.com/xinxiuzhu/hub", Some("my-hub")).unwrap(),
        "my-hub"
    );
    // 留空且无法从仓库名推导合法 ID 时报错并引导显式填写。
    assert!(resolve_link_install_id("https://github.com/xinxiuzhu/nuono-adapter-", None).is_err());
    // 显式 ID 不允许包含非法字符、保留名或 adapter: 前缀。
    assert!(
        resolve_link_install_id(
            "https://github.com/xinxiuzhu/nuono-adapter-qq.git",
            Some("hub"),
        )
        .is_err()
    );
    assert!(
        resolve_link_install_id(
            "https://github.com/xinxiuzhu/nuono-adapter-qq.git",
            Some("adapter:qq"),
        )
        .is_err()
    );
}

#[test]
fn link_install_store_policy_checks_adopted_adapter_kind() {
    let root = tempfile::tempdir().unwrap();
    let jobs = root.path().join("data/runtime/plugin-jobs");
    let mut job = job("install");
    job.plugin_id = "qq".into();
    job.repo_url = Some("https://evil.example/nuono-adapter-qq.git".into());
    job.staged_name = Some(".nuono-install-adapter-policy".into());
    let staged = staged_install(root.path(), &job, ADAPTER_MANIFEST);

    adopt_manifest_identity(root.path(), &jobs, &mut job, &staged, true, None).unwrap();
    assert_eq!(
        super::super::source_key(job.kind, &job.plugin_id),
        "adapter:qq"
    );

    let official_adapter = super::super::StorePlugin {
        kind: SourceKind::Adapter,
        id: "qq".into(),
        name: "QQ".into(),
        version: "0.1.0".into(),
        description: String::new(),
        author: String::new(),
        repo_url: "https://github.com/xinxiuzhu/nuono-adapter-qq.git".into(),
        pinned_commit: Some("a".repeat(40)),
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
    };
    assert!(enforce_link_install_store_policy(&job, Some(&official_adapter)).is_err());

    job.repo_url = Some("https://github.com/xinxiuzhu/nuono-adapter-qq".into());
    assert_eq!(
        enforce_link_install_store_policy(&job, Some(&official_adapter)).unwrap(),
        official_adapter.pinned_commit
    );
    assert_eq!(enforce_link_install_store_policy(&job, None).unwrap(), None);
}

#[test]
fn failed_kind_switch_persist_restores_source_and_kind() {
    let root = tempfile::tempdir().unwrap();
    let jobs = root.path().join("data/runtime/plugin-jobs");
    fs::create_dir_all(jobs.parent().unwrap()).unwrap();
    fs::write(&jobs, "blocked").unwrap();
    let mut job = job("install");
    job.repo_url = Some("https://example.invalid/nuono-adapter-demo.git".into());
    job.staged_name = Some(".nuono-install-fixture".into());
    let staged = staged_install(root.path(), &job, ADAPTER_MANIFEST);

    assert!(adopt_manifest_identity(root.path(), &jobs, &mut job, &staged, false, None).is_err());
    assert_eq!(job.kind, SourceKind::Plugin);
    assert_eq!(job.plugin_id, "demo");
    assert!(staged.join("Cargo.toml").is_file());
    assert!(!root.path().join("adapters/.nuono-install-fixture").exists());
}
#[test]
fn build_logs_hide_bare_sensitive_environment_values_and_credentials() {
    let result = sanitize_build_line(
        "build script printed bare-sensitive-value and https://user:pass@example.invalid/repo",
        &["bare-sensitive-value".into()],
    );
    assert!(!result.contains("bare-sensitive-value"));
    assert!(!result.contains("user:pass"));
}
#[test]
fn job_survives_reload_and_log_is_bounded_and_redacted() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let job = job("install");
    persist(&root, &job).unwrap();
    assert_eq!(read_job(&root, &job.id).unwrap().phase, "building");
    let log = log_output(root.clone(), job.id.clone());
    log("token=secret-value password=hidden-value https://alice:secret@example.invalid/path");
    let text = fs::read_to_string(root.join(format!("{}.log", job.id))).unwrap();
    assert!(!text.contains("secret-value"));
    assert!(!text.contains("hidden-value"));
    assert!(!text.contains("alice:secret"));
    for _ in 0..100 {
        log(&"x".repeat(4000));
    }
    assert!(
        fs::metadata(root.join(format!("{}.log", job.id)))
            .unwrap()
            .len()
            <= MAX_LOG_BYTES as u64
    );
    fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
async fn interrupted_uninstall_restores_source_without_touching_data() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let job = job("uninstall");
    fs::create_dir_all(root.join("plugins/.nuono-removed-fixture")).unwrap();
    fs::create_dir_all(root.join("data/demo")).unwrap();
    fs::write(
        root.join("plugins/.nuono-removed-fixture/Cargo.toml"),
        "source",
    )
    .unwrap();
    fs::write(root.join("data/demo/config.toml"), "keep").unwrap();
    recover_source(&root, &job).await.unwrap();
    assert!(root.join("plugins/demo/Cargo.toml").is_file());
    assert_eq!(
        fs::read_to_string(root.join("data/demo/config.toml")).unwrap(),
        "keep"
    );
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn pending_restart_requires_compiled_source_hash_not_version_number() {
    let mut job = job("update");
    let previous = SourcePlugin {
        id: "demo".into(),
        version: "1.0.0".into(),
        source_hash: "old".into(),
        ..Default::default()
    };
    let next = SourcePlugin {
        source_hash: "new".into(),
        ..previous.clone()
    };
    job.expected = Some(next.clone());
    assert!(!job_is_applied(&job, &[previous]));
    assert!(!job_is_applied(&job, &[]));
    assert!(job_is_applied(&job, std::slice::from_ref(&next)));
    job.operation = "uninstall".into();
    assert!(!job_is_applied(&job, &[next]));
    assert!(job_is_applied(&job, &[]));
}

fn artifact(sources: Vec<SourcePlugin>) -> source_build::BuildArtifact {
    source_build::BuildArtifact {
        id: uuid::Uuid::new_v4().to_string(),
        profile: "debug".into(),
        sha256: "a".repeat(64),
        sources,
        build_fingerprint: None,
    }
}
fn publication(job: &StoreJob) -> source_build::Publication {
    serde_json::from_value(serde_json::json!({
        "artifact": job.artifact,
        "job_id": job.id,
        "previous_sha256": null,
        "previous_receipt": false
    }))
    .unwrap()
}

#[test]
fn one_verified_restart_applies_multiple_plugin_jobs_using_the_latest_complete_manifest() {
    let first = SourcePlugin {
        id: "demo".into(),
        source_hash: "first changed".into(),
        ..Default::default()
    };
    let second = SourcePlugin {
        id: "second".into(),
        source_hash: "second changed".into(),
        ..Default::default()
    };
    let mut earlier = job("update");
    earlier.expected = Some(first.clone());
    earlier.phase = "awaiting_restart".into();
    earlier.artifact = Some(artifact(vec![first.clone()]));
    let mut latest = job("update");
    latest.plugin_id = second.id.clone();
    latest.expected = Some(second.clone());
    latest.phase = "awaiting_restart".into();
    latest.artifact = Some(artifact(vec![first.clone(), second.clone()]));
    let published = publication(&latest);
    let running = vec![first, second];
    for selected in [&earlier, &latest] {
        assert!(artifact_is_applied_by_binary(
            selected,
            &running,
            Some(&published),
            Some(&published.artifact.sha256)
        ));
        assert!(!artifact_is_applied_by_binary(
            selected,
            &running,
            Some(&published),
            Some("previous binary")
        ));
        assert!(!artifact_is_applied_by_binary(
            selected,
            &running[..1],
            Some(&published),
            Some(&published.artifact.sha256)
        ));
    }
}

#[test]
fn publication_requires_a_durable_matching_awaiting_job_and_persists_the_full_manifest() {
    let mut selected = job("uninstall");
    selected.artifact = Some(artifact(vec![]));
    let publication = publication(&selected);
    assert!(!publication_authorized(&publication, &[selected.clone()]));
    selected.phase = "awaiting_restart".into();
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    persist(&root, &selected).unwrap();
    let restored = read_job(&root, &selected.id).unwrap();
    assert!(publication_authorized(
        &publication,
        std::slice::from_ref(&restored)
    ));
    assert!(artifact_is_applied_by_binary(
        &restored,
        &[],
        Some(&publication),
        Some(&publication.artifact.sha256)
    ));
    let mut other = restored;
    other.artifact.as_mut().unwrap().sha256 = "b".repeat(64);
    assert!(!publication_authorized(&publication, &[other]));
    assert!(!publication_authorized(&publication, &[]));
    let mut deferred = publication;
    deferred.deferred_binary = true;
    assert!(!artifact_is_applied_by_binary(
        &selected,
        &[],
        Some(&deferred),
        Some(&deferred.artifact.sha256)
    ));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn git_version_is_applied_only_when_the_running_commit_matches() {
    let mut job = job("update");
    let running = SourcePlugin {
        source_hash: "same tree".into(),
        commit: Some("1111111111111111111111111111111111111111".into()),
        ..Default::default()
    };
    let selected = SourcePlugin {
        commit: Some("2222222222222222222222222222222222222222".into()),
        ..running.clone()
    };
    job.plugin_id = running.id.clone();
    job.expected = Some(selected.clone());
    assert!(!job_is_applied(&job, &[running]));
    assert!(job_is_applied(&job, &[selected]));
}

#[test]
fn version_selection_survives_job_persistence_and_legacy_jobs_remain_readable() {
    let mut selected = job("update");
    selected.target_commit = Some("1111111111111111111111111111111111111111".into());
    selected.expected_source_commit = Some("2222222222222222222222222222222222222222".into());
    let mut value = serde_json::to_value(&selected).unwrap();
    let restored: StoreJob = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(restored.target_commit, selected.target_commit);
    assert_eq!(
        restored.expected_source_commit,
        selected.expected_source_commit
    );
    assert_eq!(restored.source_switched, Some(false));
    for key in ["target_commit", "expected_source_commit", "source_switched"] {
        value.as_object_mut().unwrap().remove(key);
    }
    let legacy: StoreJob = serde_json::from_value(value).unwrap();
    assert!(
        legacy.target_commit.is_none()
            && legacy.expected_source_commit.is_none()
            && legacy.source_switched.is_none()
    );
}

#[tokio::test]
async fn failed_update_recovers_its_switch_but_preserves_external_edits() {
    let root = std::env::temp_dir().join(format!("nuono-git-job-test-{}", uuid::Uuid::new_v4()));
    let target = root.join("plugins/demo");
    fs::create_dir_all(&target).unwrap();
    let run = |args: &[&str]| {
        git::git_sync(
            &target,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            std::time::Duration::from_secs(15),
        )
        .unwrap()
        .trim()
        .to_string()
    };
    run(&["init", "--initial-branch=main"]);
    fs::write(target.join("source.rs"), "old").unwrap();
    run(&["add", "."]);
    run(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "old",
    ]);
    let previous = run(&["rev-parse", "HEAD"]);
    fs::write(target.join("source.rs"), "selected").unwrap();
    run(&["add", "."]);
    run(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "selected",
    ]);
    let selected = run(&["rev-parse", "HEAD"]);
    let mut selected_job = job("update");
    selected_job.previous_commit = Some(previous.clone());
    selected_job.target_commit = Some(selected.clone());
    // 若任务在尚未执行 git checkout（`source_switched != Some(true)`）前就失败，恢复时不得重置用户外部手动切换过的 HEAD。
    recover_source(&root, &selected_job).await.unwrap();
    assert_eq!(run(&["rev-parse", "HEAD"]), selected);
    selected_job.source_switched = Some(true);
    fs::write(target.join("source.rs"), "external uncommitted edit").unwrap();
    assert!(recover_source(&root, &selected_job).await.is_err());
    assert_eq!(
        fs::read_to_string(target.join("source.rs")).unwrap(),
        "external uncommitted edit"
    );
    fs::write(target.join("source.rs"), "selected").unwrap();
    fs::write(target.join("other.rs"), "external commit").unwrap();
    run(&["add", "."]);
    run(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "external",
    ]);
    let external = run(&["rev-parse", "HEAD"]);
    assert!(recover_source(&root, &selected_job).await.is_err());
    assert_eq!(run(&["rev-parse", "HEAD"]), external);
    run(&["checkout", "--detach", &selected]);
    recover_source(&root, &selected_job).await.unwrap();
    assert_eq!(run(&["rev-parse", "HEAD"]), previous);
    // 启动前的 `recover_before_build` 同样走这一套受保护的源码恢复路径。
    run(&["checkout", "--detach", &selected]);
    selected_job.owner_pid = 0;
    selected_job.phase = "building".into();
    persist(&root.join("data/runtime/plugin-jobs"), &selected_job).unwrap();
    recover_before_build(&root).unwrap();
    assert_eq!(run(&["rev-parse", "HEAD"]), previous);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn startup_recovers_interrupted_install_before_build_scans_plugins() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(root.join("plugins/demo")).unwrap();
    fs::write(root.join("plugins/demo/Cargo.toml"), "broken new source").unwrap();
    let mut job = job("install");
    job.owner_pid = 0;
    persist(&root.join("data/runtime/plugin-jobs"), &job).unwrap();
    recover_before_build(&root).unwrap();
    assert!(!root.join("plugins/demo").exists());
    assert!(
        root.join("plugins/.nuono-removed-fixture/Cargo.toml")
            .exists()
    );
    assert_eq!(
        read_job(&root.join("data/runtime/plugin-jobs"), &job.id)
            .unwrap()
            .phase,
        "failed"
    );
    fs::remove_dir_all(root).unwrap();
}
