use super::*;

#[test]
fn cargo_children_leave_parallelism_to_cargo_and_keep_overrides() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("nuono.toml");
    for jobs in [None, Some("1"), Some("8"), Some("-1")] {
        let mut command = Command::new("cargo");
        if let Some(value) = jobs {
            command.env("CARGO_BUILD_JOBS", value);
        }
        apply(&mut command, &config_path).unwrap();
        let actual = command
            .get_envs()
            .find(|(key, _)| *key == "CARGO_BUILD_JOBS");
        assert_eq!(
            actual,
            jobs.map(|value| (OsStr::new("CARGO_BUILD_JOBS"), Some(OsStr::new(value))))
        );
        assert_eq!(command.get_args().len(), 0);
    }
}

#[test]
fn child_cargo_does_not_inherit_the_launchers_build_fingerprint() {
    // 模拟 `cargo run` 注入的父级包环境变量，无需修改当前测试进程的真实全局环境，也不依赖测试的启动方式。
    let outer_package = [
        (
            "OUT_DIR",
            "/workspace/target/release/build/nuono-server/out",
        ),
        ("CARGO_MANIFEST_DIR", "/workspace/crates/nuono-server"),
        ("CARGO_PKG_NAME", "nuono-server"),
        ("CARGO_PKG_VERSION", "0.0.1"),
    ];
    let mut command = Command::new("cargo");
    clear_parent_package_environment(
        &mut command,
        outer_package.map(|(key, _)| OsString::from(key)),
    );
    let removed: std::collections::BTreeMap<_, _> = command.get_envs().collect();
    assert_eq!(removed.len(), outer_package.len());
    assert!(removed.values().all(Option::is_none));
    assert!(removed.contains_key(OsStr::new("OUT_DIR")));
    assert!(removed.contains_key(OsStr::new("CARGO_MANIFEST_DIR")));
    assert!(removed.contains_key(OsStr::new("CARGO_PKG_NAME")));
}

#[test]
fn child_cargo_preserves_explicit_build_settings_and_unrelated_environment() {
    let preserved = [
        ("CARGO_INCREMENTAL", "1"),
        ("CARGO_BUILD_INCREMENTAL", "true"),
        ("CARGO_BUILD_JOBS", "4"),
        ("CARGO_TARGET_DIR", "/build/cache"),
        ("CARGO_BUILD_TARGET", "aarch64-apple-darwin"),
        ("CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER", "clang"),
        ("CARGO_PROFILE_RELEASE_OPT_LEVEL", "2"),
        ("RUSTFLAGS", "-C debuginfo=0"),
        ("CARGO_ENCODED_RUSTFLAGS", "-C\x1fdebuginfo=0"),
        ("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\x1fdocs"),
        ("CARGO", "/toolchain/bin/cargo"),
        ("CARGO_HOME", "/toolchain/cargo"),
        ("CARGO_MAKEFLAGS", "--jobserver-auth=3,4"),
        ("RUSTC", "/toolchain/bin/rustc"),
        ("RUSTDOC", "/toolchain/bin/rustdoc"),
        ("RUSTC_WRAPPER", "sccache"),
        ("RUSTC_LINKER", "clang"),
        ("PATH", "/toolchain/bin"),
        ("CUSTOM_APP_VAR", "/assets"),
    ];
    let mut command = Command::new("cargo");
    command.envs(preserved);
    command.env("OUT_DIR", "/outer/build/out");
    clear_parent_package_environment(&mut command, preserved.map(|(key, _)| OsString::from(key)));
    for (key, value) in preserved {
        assert!(
            command
                .get_envs()
                .any(|(actual, actual_value)| actual == key
                    && actual_value == Some(OsStr::new(value))),
            "child Cargo must preserve {key}"
        );
    }
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "OUT_DIR" && value.is_none())
    );
}

#[test]
fn nuono_config_controls_cargo_children_without_changing_process_environment() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nuono.toml");
    let mut command = Command::new("cargo");
    let config = load_build_config(&path).unwrap();
    assert_eq!(
        apply_overrides(&mut command, config.incremental, None, None),
        "开启"
    );
    assert!(
        command
            .get_envs()
            .any(|(key, value)| { key == "CARGO_INCREMENTAL" && value == Some(OsStr::new("1")) })
    );
    assert!(!path.exists());
    std::fs::write(&path, "[build]\nincremental = true\n").unwrap();
    let mut command = Command::new("cargo");
    // 解析与生产环境相同格式的配置文件，通过参数注入环境变量覆盖项，避免修改当前测试进程的全局环境变量。
    let config = load_build_config(&path).unwrap();
    assert_eq!(
        apply_overrides(&mut command, config.incremental, None, None),
        "开启"
    );
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "CARGO_INCREMENTAL" && value == Some("1".as_ref()))
    );
    std::fs::write(&path, "[build]\nincremental = false\n").unwrap();
    let config = load_build_config(&path).unwrap();
    apply_overrides(&mut command, config.incremental, None, None);
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "CARGO_INCREMENTAL" && value == Some("0".as_ref()))
    );
}

#[test]
fn explicit_cargo_environment_takes_precedence_over_nuono_config() {
    for (configured, value) in [(false, "1"), (true, "0")] {
        let mut command = Command::new("cargo");
        apply_overrides(
            &mut command,
            configured,
            Some(value.into()),
            Some("true".into()),
        );
        assert!(
            command
                .get_envs()
                .any(|(key, actual)| key == "CARGO_INCREMENTAL" && actual == Some(value.as_ref()))
        );
        assert!(
            !command
                .get_envs()
                .any(|(key, _)| key == "CARGO_BUILD_INCREMENTAL")
        );
    }
    let mut command = Command::new("cargo");
    apply_overrides(&mut command, false, None, Some("true".into()));
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "CARGO_BUILD_INCREMENTAL" && value == Some("true".as_ref()))
    );
    assert!(
        !command
            .get_envs()
            .any(|(key, _)| key == "CARGO_INCREMENTAL")
    );
}

#[test]
fn cargo_command_unpins_rustup_toolchain_and_keeps_custom_build_settings() {
    let root = tempfile::tempdir().unwrap();
    let cargo_home = root.path().join("cargo home");
    let rustup_home = root.path().join("rustup home");
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let rustc_name = format!("rustc{}", std::env::consts::EXE_SUFFIX);
    let rustdoc_name = format!("rustdoc{}", std::env::consts::EXE_SUFFIX);
    let old_bin = rustup_home.join("toolchains/1.100.0-host/bin");
    let proxy = cargo_home.join("bin").join(&cargo_name);
    std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    std::fs::write(&proxy, "proxy").unwrap();
    let mut environment = std::collections::BTreeMap::from([
        ("CARGO_HOME", cargo_home.into_os_string()),
        ("RUSTUP_HOME", rustup_home.into_os_string()),
        // 即使外层传入简写通道名（例如 CI 的 `RUSTUP_TOOLCHAIN=1.100.0`），也必须从 `CARGO`
        // 识别真实旧工具链 bin 目录并从 `PATH` 中剔除。
        ("RUSTUP_TOOLCHAIN", OsString::from("1.100.0")),
        ("CARGO", old_bin.join(&cargo_name).into_os_string()),
        ("RUSTC", old_bin.join(&rustc_name).into_os_string()),
        ("RUSTDOC", old_bin.join(&rustdoc_name).into_os_string()),
        ("RUSTC_WRAPPER", OsString::from("/custom/sccache")),
        ("CARGO_BUILD_JOBS", OsString::from("3")),
        (
            "PATH",
            std::env::join_paths([old_bin.as_path(), Path::new("/usr/bin")]).unwrap(),
        ),
    ]);

    for program in [
        old_bin.join(&cargo_name).into_os_string(),
        proxy.clone().into_os_string(),
        OsString::from("cargo"),
    ] {
        let mut command =
            cargo_command_for(program.as_os_str(), |key| environment.get(key).cloned()).unwrap();
        let config_path = root.path().join("nuono.toml");
        apply(&mut command, &config_path).unwrap();
        assert_eq!(command.get_program(), proxy.as_os_str());
        let changes: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for key in ["CARGO", "RUSTUP_TOOLCHAIN", "RUSTC", "RUSTDOC"] {
            assert_eq!(changes.get(OsStr::new(key)), Some(&None), "{key}");
        }
        assert_eq!(
            changes.get(OsStr::new("PATH")),
            Some(&Some(OsStr::new("/usr/bin")))
        );
        for key in ["RUSTC_WRAPPER", "CARGO_BUILD_JOBS"] {
            assert!(!changes.contains_key(OsStr::new(key)), "{key}");
        }
    }

    // 自定义 RUSTC / RUSTDOC（不在旧工具链目录内）必须保留。
    environment.insert("RUSTC", OsString::from("/custom/rustc"));
    environment.insert("RUSTDOC", OsString::from("/custom/rustdoc"));
    let command =
        cargo_command_for(OsStr::new("cargo"), |key| environment.get(key).cloned()).unwrap();
    assert!(
        command
            .get_envs()
            .all(|(key, _)| key != "RUSTC" && key != "RUSTDOC")
    );

    // 显式指定的非 rustup Cargo 路径不应被改写。
    let custom = cargo_command_for(OsStr::new("/custom/cargo"), |key| {
        environment.get(key).cloned()
    })
    .unwrap();
    assert_eq!(custom.get_program(), "/custom/cargo");
    assert_eq!(custom.get_envs().count(), 0);
}

#[test]
fn cargo_command_supports_userprofile_home_and_keeps_non_rustup_cargo() {
    let root = tempfile::tempdir().unwrap();
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let old_bin = root.path().join(".rustup/toolchains/old/bin");
    let proxy = root.path().join(".cargo/bin").join(&cargo_name);
    std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    std::fs::write(&proxy, "proxy").unwrap();

    // 仅设置 USERPROFILE（模拟 Windows 环境）也能识别 rustup 代理并清除旧工具链锁定。
    let windows_env = std::collections::BTreeMap::from([
        ("USERPROFILE", root.path().as_os_str().to_os_string()),
        ("CARGO", old_bin.join(&cargo_name).into_os_string()),
        (
            "PATH",
            std::env::join_paths([old_bin.as_path(), Path::new("/tools")]).unwrap(),
        ),
    ]);
    let command =
        cargo_command_for(OsStr::new("cargo"), |key| windows_env.get(key).cloned()).unwrap();
    assert_eq!(command.get_program(), proxy.as_os_str());
    let changes: std::collections::BTreeMap<_, _> = command.get_envs().collect();
    assert_eq!(changes.get(OsStr::new("CARGO")), Some(&None));
    assert_eq!(changes.get(OsStr::new("RUSTUP_TOOLCHAIN")), Some(&None));
    assert_eq!(
        changes.get(OsStr::new("PATH")),
        Some(&Some(OsStr::new("/tools")))
    );

    // 非 rustup 环境下仅有普通 CARGO 路径时原样返回 `cargo`。
    let plain_env = std::collections::BTreeMap::from([
        ("USERPROFILE", root.path().as_os_str().to_os_string()),
        ("CARGO", OsString::from("/usr/bin/cargo")),
    ]);
    let plain = cargo_command_for(OsStr::new("cargo"), |key| plain_env.get(key).cloned()).unwrap();
    assert_eq!(plain.get_program(), "cargo");
    assert_eq!(plain.get_envs().count(), 0);
}

#[test]
fn build_environment_fingerprint_ignores_proxy_and_parent_package_vars_but_tracks_compiler_flags() {
    let root = tempfile::tempdir().unwrap();
    let cargo_home = root.path().join("cargo");
    let rustup_home = root.path().join("rustup");
    let old_bin = rustup_home.join("toolchains/1.100.1-host/bin");
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let rustc_name = format!("rustc{}", std::env::consts::EXE_SUFFIX);
    let mut base = std::collections::BTreeMap::from([
        (OsString::from("CARGO_HOME"), cargo_home.into_os_string()),
        (OsString::from("RUSTUP_HOME"), rustup_home.into_os_string()),
        (
            OsString::from("RUSTUP_TOOLCHAIN"),
            OsString::from("1.100.1"),
        ),
        (
            OsString::from("CARGO"),
            old_bin.join(&cargo_name).into_os_string(),
        ),
        (
            OsString::from("RUSTC"),
            old_bin.join(&rustc_name).into_os_string(),
        ),
    ]);
    let default_cfg = BuildConfig::default();
    let non_incremental_cfg = BuildConfig {
        incremental: false,
        ..BuildConfig::default()
    };
    let baseline = build_environment_fingerprint_entries_from(&default_cfg, &base);

    // 代理、并发数及外层 `cargo run` 注入的包级环境变量不得改变指纹。
    let mut with_noise = base.clone();
    with_noise.insert(
        OsString::from("HTTP_PROXY"),
        OsString::from("http://127.0.0.1:7890"),
    );
    with_noise.insert(
        OsString::from("CARGO_HTTP_PROXY"),
        OsString::from("http://127.0.0.1:7890"),
    );
    with_noise.insert(OsString::from("CARGO_BUILD_JOBS"), OsString::from("2"));
    with_noise.insert(OsString::from("CARGO_PKG_NAME"), OsString::from("nuono"));
    with_noise.insert(OsString::from("OUT_DIR"), OsString::from("/tmp/out"));
    with_noise.insert(
        OsString::from("CARGO_TARGET_TMPDIR"),
        OsString::from("/tmp/target-tmp"),
    );
    let with_jobs_cfg = BuildConfig {
        jobs: Some(2),
        timeout_mins: Some(120),
        ..BuildConfig::default()
    };
    assert_eq!(
        build_environment_fingerprint_entries_from(&with_jobs_cfg, &with_noise),
        baseline
    );

    // 真实编译参数（RUSTFLAGS、自定义 RUSTC、incremental 及 profile 覆盖项）变化必须反映在指纹中。
    assert_ne!(
        build_environment_fingerprint_entries_from(&non_incremental_cfg, &base),
        baseline
    );
    let low_mem_cfg = BuildConfig {
        opt_level: Some("2".into()),
        lto: Some("off".into()),
        debug: Some("0".into()),
        codegen_units: Some(4),
        ..BuildConfig::default()
    };
    let low_mem_fp = build_environment_fingerprint_entries_from(&low_mem_cfg, &base);
    assert_ne!(low_mem_fp, baseline);
    let more_cgu_cfg = BuildConfig {
        codegen_units: Some(16),
        ..low_mem_cfg
    };
    assert_ne!(
        build_environment_fingerprint_entries_from(&more_cgu_cfg, &base),
        low_mem_fp
    );
    base.insert(
        OsString::from("RUSTFLAGS"),
        OsString::from("-C target-cpu=native"),
    );
    let with_flags = build_environment_fingerprint_entries_from(&default_cfg, &base);
    assert_ne!(with_flags, baseline);
    base.insert(OsString::from("RUSTC"), OsString::from("/custom/rustc"));
    assert_ne!(
        build_environment_fingerprint_entries_from(&default_cfg, &base),
        with_flags
    );
}

#[test]
fn build_profile_overrides_apply_from_nuono_toml_and_yield_to_explicit_env() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nuono.toml");
    std::fs::write(
        &path,
        "[build]\nincremental = false\ntimeout-mins = 0\njobs = 2\nopt-level = 2\nlto = false\ndebug = 0\ncodegen-units = 4\n",
    )
    .unwrap();
    let config = load_build_config(&path).unwrap();
    assert_eq!(config.timeout_mins, Some(0));
    assert_eq!(config.effective_timeout(), None);
    assert_eq!(config.jobs, Some(2));
    assert_eq!(config.opt_level.as_deref(), Some("2"));
    assert_eq!(config.lto.as_deref(), Some("off"));
    assert_eq!(config.debug.as_deref(), Some("0"));
    assert_eq!(config.codegen_units, Some(4));

    // 外部环境变量未设置时，从 nuono.toml 注入全部构建参数。
    let mut cmd = Command::new("cargo");
    apply_build_profile_overrides(&mut cmd, &config, |_| None);
    let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
    assert_eq!(
        envs.get(OsStr::new("CARGO_BUILD_JOBS")),
        Some(&Some(OsStr::new("2")))
    );
    assert_eq!(
        envs.get(OsStr::new("CARGO_PROFILE_RELEASE_OPT_LEVEL")),
        Some(&Some(OsStr::new("2")))
    );
    assert_eq!(
        envs.get(OsStr::new("CARGO_PROFILE_RELEASE_LTO")),
        Some(&Some(OsStr::new("off")))
    );
    assert_eq!(
        envs.get(OsStr::new("CARGO_PROFILE_RELEASE_DEBUG")),
        Some(&Some(OsStr::new("0")))
    );
    assert_eq!(
        envs.get(OsStr::new("CARGO_PROFILE_RELEASE_CODEGEN_UNITS")),
        Some(&Some(OsStr::new("4")))
    );

    // 显式外部环境变量优先于 nuono.toml。
    let mut cmd_override = Command::new("cargo");
    apply_build_profile_overrides(&mut cmd_override, &config, |key| match key {
        "CARGO_BUILD_JOBS" => Some(OsString::from("4")),
        "CARGO_PROFILE_RELEASE_OPT_LEVEL" => Some(OsString::from("3")),
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS" => Some(OsString::from("1")),
        _ => None,
    });
    let envs_override: std::collections::BTreeMap<_, _> = cmd_override.get_envs().collect();
    assert!(!envs_override.contains_key(OsStr::new("CARGO_BUILD_JOBS")));
    assert!(!envs_override.contains_key(OsStr::new("CARGO_PROFILE_RELEASE_OPT_LEVEL")));
    assert!(!envs_override.contains_key(OsStr::new("CARGO_PROFILE_RELEASE_CODEGEN_UNITS")));
    assert_eq!(
        envs_override.get(OsStr::new("CARGO_PROFILE_RELEASE_LTO")),
        Some(&Some(OsStr::new("off")))
    );

    // 非法取值必须拒绝加载。
    for bad in [
        "[build]\ntool = \"rustc\"\n",
        "[build]\ndatabase = \"mysql\"\n",
        "[build]\njobs = 0\n",
        "[build]\nopt_level = 9\n",
        "[build]\nlto = \"invalid\"\n",
        "[build]\ndebug = \"ultra\"\n",
        "[build]\ncodegen_units = 0\n",
    ] {
        std::fs::write(&path, bad).unwrap();
        assert!(load_build_config(&path).is_err(), "应拒绝非法配置: {bad}");
    }

    // 数据库驱动按需解析：auto 本地按 database.url 选单驱动，导出默认双驱动，显式配置优先。
    let auto = BuildConfig::default();
    assert_eq!(
        resolve_database_features(&auto, None, false),
        vec!["sqlite"]
    );
    assert_eq!(
        resolve_database_features(&auto, Some("sqlite://data/db/nuono.db?mode=rwc"), false),
        vec!["sqlite"]
    );
    assert_eq!(
        resolve_database_features(&auto, Some("postgres://u:p@127.0.0.1/nuono"), false),
        vec!["postgres"]
    );
    assert_eq!(
        resolve_database_features(&auto, Some("postgresql://u:p@127.0.0.1/nuono"), false),
        vec!["postgres"]
    );
    assert_eq!(
        resolve_database_features(&auto, Some("sqlite://data/db/nuono.db?mode=rwc"), true),
        vec!["postgres", "sqlite"]
    );
    let sqlite_only = BuildConfig {
        database: Some("sqlite".into()),
        ..BuildConfig::default()
    };
    assert_eq!(
        resolve_database_features(&sqlite_only, Some("postgres://u:p@127.0.0.1/nuono"), true),
        vec!["sqlite"]
    );
    let all_drivers = BuildConfig {
        database: Some("all".into()),
        ..BuildConfig::default()
    };
    assert_eq!(
        resolve_database_features(&all_drivers, None, false),
        vec!["postgres", "sqlite"]
    );
}

#[test]
fn build_tool_auto_detects_forge_from_runtime_or_compile_time_without_hijacking_cargo() {
    let root = tempfile::tempdir().unwrap();
    let forge_home = root.path().join("forge");
    let forge_bin = forge_home
        .join("bin")
        .join(format!("forge{}", std::env::consts::EXE_SUFFIX));
    let cargo_home = root.path().join("cargo");
    let rustup_home = root.path().join("rustup");
    let cargo_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let old_bin = rustup_home.join("toolchains/1.100.1-host/bin");
    let proxy = cargo_home.join("bin").join(&cargo_name);
    std::fs::create_dir_all(forge_bin.parent().unwrap()).unwrap();
    std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    std::fs::write(&forge_bin, "forge").unwrap();
    std::fs::write(&proxy, "proxy").unwrap();

    let default_cfg = BuildConfig::default();

    // 1. 仅安装了 Forge（PATH / FORGE_HOME 存在），但用户显式用普通 cargo 启动：保持 Cargo，不误切 Forge。
    let plain_cargo_env = std::collections::BTreeMap::from([
        ("FORGE_HOME", forge_home.clone().into_os_string()),
        (
            "PATH",
            std::env::join_paths([forge_bin.parent().unwrap(), Path::new("/usr/bin")]).unwrap(),
        ),
    ]);
    let (cmd, tool) = build_tool_command_for(&default_cfg, OsStr::new("cargo"), "cargo", |key| {
        plain_cargo_env.get(key).cloned()
    })
    .unwrap();
    assert_eq!(tool, BuildToolKind::Cargo);
    assert_eq!(cmd.get_program(), "cargo");

    // 2. 通过 `forge run` 启动（运行时携带 RUSTC_WRAPPER=.../forge）：自动识别 Forge，剥离自指包装器并解除旧 rustup 工具链锁定。
    let forge_run_env = std::collections::BTreeMap::from([
        ("CARGO_HOME", cargo_home.into_os_string()),
        ("RUSTUP_HOME", rustup_home.into_os_string()),
        ("RUSTUP_TOOLCHAIN", OsString::from("1.100.1")),
        ("CARGO", old_bin.join(&cargo_name).into_os_string()),
        ("RUSTC_WRAPPER", forge_bin.clone().into_os_string()),
        ("FORGE_HOME", forge_home.into_os_string()),
        (
            "PATH",
            std::env::join_paths([old_bin.as_path(), Path::new("/usr/bin")]).unwrap(),
        ),
    ]);
    let (cmd, tool) = build_tool_command_for(&default_cfg, OsStr::new("cargo"), "cargo", |key| {
        forge_run_env.get(key).cloned()
    })
    .unwrap();
    assert_eq!(tool, BuildToolKind::Forge);
    assert_eq!(cmd.get_program(), forge_bin.as_os_str());
    let changes: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
    assert_eq!(changes.get(OsStr::new("RUSTC_WRAPPER")), Some(&None));
    assert_eq!(changes.get(OsStr::new("CARGO")), Some(&None));
    assert_eq!(changes.get(OsStr::new("RUSTUP_TOOLCHAIN")), Some(&None));
    assert_eq!(
        changes.get(OsStr::new("PATH")),
        Some(&Some(OsStr::new("/usr/bin")))
    );

    // 3. 通过 `forge build && ./target/release/nuono` 直接启动（无运行时 RUSTC_WRAPPER，但编译期记录为 forge）：自动识别 Forge。
    let (cmd, tool) = build_tool_command_for(&default_cfg, OsStr::new("cargo"), "forge", |key| {
        plain_cargo_env.get(key).cloned()
    })
    .unwrap();
    assert_eq!(tool, BuildToolKind::Forge);
    assert_eq!(cmd.get_program(), forge_bin.as_os_str());

    // 4. 自动模式下若编译期为 forge 但机器上已卸载 forge，平滑回退到 Cargo 避免阻塞重启。
    let (cmd, tool) =
        build_tool_command_for(&default_cfg, OsStr::new("cargo"), "forge", |_| None).unwrap();
    assert_eq!(tool, BuildToolKind::Cargo);
    assert_eq!(cmd.get_program(), "cargo");

    // 5. 显式配置 tool = "cargo" 覆盖自动识别；显式配置 tool = "forge" 且未安装时明确报错。
    let force_cargo = BuildConfig {
        tool: Some("cargo".into()),
        ..BuildConfig::default()
    };
    let (_, tool) = build_tool_command_for(&force_cargo, OsStr::new("cargo"), "forge", |key| {
        forge_run_env.get(key).cloned()
    })
    .unwrap();
    assert_eq!(tool, BuildToolKind::Cargo);

    let force_forge = BuildConfig {
        tool: Some("forge".into()),
        ..BuildConfig::default()
    };
    assert!(build_tool_command_for(&force_forge, OsStr::new("cargo"), "cargo", |_| None).is_err());

    // 6. 环境变量 NUONO_BUILD_TOOL 优先级高于 nuono.toml [build].tool。
    let mut env_override = forge_run_env.clone();
    env_override.insert("NUONO_BUILD_TOOL", OsString::from("cargo"));
    let (_, tool) = build_tool_command_for(&force_forge, OsStr::new("cargo"), "forge", |key| {
        env_override.get(key).cloned()
    })
    .unwrap();
    assert_eq!(tool, BuildToolKind::Cargo);
}

#[test]
fn fingerprint_distinguishes_cargo_vs_forge_and_matches_across_forge_launch_modes() {
    let root = tempfile::tempdir().unwrap();
    let forge_home = root.path().join("forge");
    let forge_bin = forge_home
        .join("bin")
        .join(format!("forge{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(forge_bin.parent().unwrap()).unwrap();
    std::fs::write(&forge_bin, "forge").unwrap();

    let default_cfg = BuildConfig::default();
    let forge_run_env = std::collections::BTreeMap::from([
        (
            OsString::from("FORGE_HOME"),
            forge_home.clone().into_os_string(),
        ),
        (OsString::from("RUSTC_WRAPPER"), forge_bin.into_os_string()),
    ]);
    let direct_binary_env = std::collections::BTreeMap::from([(
        OsString::from("FORGE_HOME"),
        forge_home.into_os_string(),
    )]);

    let fp_forge_run =
        build_environment_fingerprint_entries_with_tool(&default_cfg, &forge_run_env, "forge");
    let fp_forge_direct =
        build_environment_fingerprint_entries_with_tool(&default_cfg, &direct_binary_env, "forge");
    let fp_cargo =
        build_environment_fingerprint_entries_with_tool(&default_cfg, &direct_binary_env, "cargo");

    // `forge run` 与 `forge build && ./target/release/nuono` 的构建指纹完全一致，避免误触发重建；
    // 与普通 Cargo 构建指纹不同，切换工具时会自动触发重建。
    assert_eq!(fp_forge_run, fp_forge_direct);
    assert_ne!(fp_forge_direct, fp_cargo);
}
