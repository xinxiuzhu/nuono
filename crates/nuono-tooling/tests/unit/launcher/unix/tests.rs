use super::*;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Child, Stdio},
    time::{Duration, Instant},
};

const FIXTURE: &str = "launcher::unix::tests::fixture_entry";
const MODE: &str = "NUONO_TEST_LAUNCHER_MODE";
const ROOT: &str = "NUONO_TEST_LAUNCHER_ROOT";

struct Running(Child);

impl Running {
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "fixture did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let pid = Pid::from_raw(self.0.id() as i32).unwrap();
            let _ = rustix::process::kill_process(pid, Signal::TERM);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if matches!(self.0.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = kill_process_group(pid, Signal::KILL);
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn fixture_command(root: &std::path::Path, mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", FIXTURE, "--nocapture"])
        .env(MODE, mode)
        .env(ROOT, root)
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn spawn(root: &std::path::Path, mode: &str) -> Running {
    use std::os::unix::process::CommandExt;
    let mut command = fixture_command(root, mode);
    command.process_group(0);
    Running(command.spawn().unwrap())
}

fn wait_file(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "missing {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn fixture_entry() {
    let Some(mode) = std::env::var_os(MODE) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let mode = mode.to_str().unwrap();
    if mode == "toolchain-upgrade" {
        let recipe = Recipe {
            executable: std::env::current_exe().unwrap(),
            directory: root.clone(),
            config_path: root.join("nuono.toml"),
            arguments: vec!["--exact".into(), FIXTURE.into(), "--nocapture".into()],
            restart: RestartCommand::Cargo {
                program: std::env::var_os("CARGO").unwrap(),
                manifest: root.join("Cargo.toml"),
                profile: "dev".into(),
                target: None,
                workspace_fingerprint: None,
            },
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = runtime
            .block_on(supervise(
                |first| {
                    let mut command = recipe.command(first)?;
                    command.env(MODE, "upgrade-worker");
                    Ok(command)
                },
                75,
            ))
            .unwrap();
        std::process::exit(code);
    }
    if mode == "upgrade-worker" {
        assert!(std::env::var_os("RUSTUP_TOOLCHAIN").is_some());
        fs::rename(
            root.join("next-toolchain.toml"),
            root.join("rust-toolchain.toml"),
        )
        .unwrap();
        std::process::exit(75);
    }
    if mode.starts_with("supervisor-") {
        let child_mode = mode.trim_start_matches("supervisor-").to_owned();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = runtime
            .block_on(supervise(
                |first| {
                    let mut command = fixture_command(&root, &child_mode);
                    command.env(
                        "NUONO_TEST_LAUNCHER_FIRST",
                        if first { "yes" } else { "no" },
                    );
                    Ok(command)
                },
                75,
            ))
            .unwrap();
        std::process::exit(code);
    }
    let mut runs = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("runs"))
        .unwrap();
    writeln!(
        runs,
        "{}",
        std::env::var("NUONO_TEST_LAUNCHER_FIRST").unwrap()
    )
    .unwrap();
    drop(runs);
    match mode {
        "restart" => {
            // 模拟业务服务持有的数据文件锁和监听端口：新一代子进程必须等旧工作进程彻底退出释放资源后才能成功获取。
            let lease = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(root.join("lease"))
                .unwrap();
            lease.try_lock().unwrap();
            if std::env::var("NUONO_TEST_LAUNCHER_FIRST").unwrap() == "yes" {
                let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                fs::write(root.join("port"), socket.local_addr().unwrap().to_string()).unwrap();
                std::process::exit(75);
            }
            let _socket =
                std::net::TcpListener::bind(fs::read_to_string(root.join("port")).unwrap())
                    .unwrap();
            fs::write(root.join("restarted"), b"ok").unwrap();
        }
        "failure" => std::process::exit(101),
        "restart-failure" => std::process::exit(
            if std::env::var("NUONO_TEST_LAUNCHER_FIRST").unwrap() == "yes" {
                75
            } else {
                101
            },
        ),
        "repeat" => {
            if fs::read_to_string(root.join("runs"))
                .unwrap()
                .lines()
                .count()
                < 4
            {
                std::process::exit(75);
            }
        }
        "normal" => {}
        "interrupt" => {
            let _signals = StartupSignals::install().unwrap();
            fs::write(root.join("ready"), b"yes").unwrap();
            while !super::super::shutdown_requested() {
                std::thread::sleep(Duration::from_millis(5));
            }
            // 即便子进程在收到停机信号的同时恰好以重启码退出，守护父进程也绝不能再次拉起新进程。
            std::process::exit(75);
        }
        "build" => {
            let _signals = StartupSignals::install().unwrap();
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    "echo $$ > compiler; sleep 120 & echo $! > rustc; touch ready; wait",
                ])
                .current_dir(&root);
            let output: crate::source_build::BuildOutput = std::sync::Arc::new(|_| {});
            assert!(crate::source_build::run_logged(&mut command, output).is_err());
        }
        "stdin-null" => {
            use std::io::{IsTerminal, Read};
            // 工作子进程不应继承父进程的终端或管道输入，读取标准输入应立即收到 EOF。
            assert!(!std::io::stdin().is_terminal());
            let mut buffer = [0u8; 1];
            assert_eq!(std::io::stdin().read(&mut buffer).unwrap(), 0);
        }
        other => panic!("unknown fixture {other}"),
    }
}

#[test]
fn restart_waits_for_old_process_socket_and_lease_and_selects_restart_invocation() {
    let root = tempfile::tempdir().unwrap();
    let mut process = spawn(root.path(), "supervisor-restart");
    assert!(process.wait().success());
    assert!(root.path().join("restarted").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("runs")).unwrap(),
        "yes\nno\n"
    );
}

#[test]
fn normal_exit_and_compiler_failure_are_not_restarted() {
    for (mode, code) in [("normal", 0), ("failure", 101)] {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            spawn(root.path(), &format!("supervisor-{mode}"))
                .wait()
                .code(),
            Some(code)
        );
        assert_eq!(
            fs::read_to_string(root.path().join("runs")).unwrap(),
            "yes\n"
        );
    }
}

#[test]
fn successive_restarts_and_failure_during_relaunch_have_bounded_invocations() {
    for (mode, code, expected) in [
        ("repeat", 0, "yes\nno\nno\nno\n"),
        ("restart-failure", 101, "yes\nno\n"),
    ] {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            spawn(root.path(), &format!("supervisor-{mode}"))
                .wait()
                .code(),
            Some(code)
        );
        assert_eq!(
            fs::read_to_string(root.path().join("runs")).unwrap(),
            expected
        );
    }
}

#[test]
fn stopping_parent_takes_priority_over_child_restart_code() {
    let root = tempfile::tempdir().unwrap();
    let mut process = spawn(root.path(), "supervisor-interrupt");
    wait_file(&root.path().join("ready"));
    rustix::process::kill_process(Pid::from_raw(process.0.id() as i32).unwrap(), Signal::INT)
        .unwrap();
    assert!(process.wait().success());
    assert_eq!(
        fs::read_to_string(root.path().join("runs")).unwrap(),
        "yes\n"
    );
}

#[test]
fn stop_during_source_build_reaps_separate_compiler_process_group() {
    let root = tempfile::tempdir().unwrap();
    let mut process = spawn(root.path(), "supervisor-build");
    wait_file(&root.path().join("ready"));
    let pid = |name| {
        Pid::from_raw(
            fs::read_to_string(root.path().join(name))
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        )
        .unwrap()
    };
    let compiler = pid("compiler");
    let rustc = pid("rustc");
    rustix::process::kill_process(Pid::from_raw(process.0.id() as i32).unwrap(), Signal::TERM)
        .unwrap();
    assert!(process.wait().success());
    assert!(rustix::process::test_kill_process(compiler).is_err());
    // 在 Linux 容器中，被强杀的孙进程可能会由 1 号进程（init）接管并暂时处于僵尸进程（Z）状态；
    // 僵尸进程已不再执行代码，其最终 wait 清理由 init 负责，而非 Nuono。
    let still_running = |pid: Pid| {
        #[cfg(target_os = "linux")]
        {
            if rustix::process::test_kill_process(pid).is_err() {
                return false;
            }
            let stat =
                fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_pid())).unwrap_or_default();
            !stat.is_empty()
                && !stat
                    .rsplit_once(')')
                    .is_some_and(|(_, fields)| fields.trim_start().starts_with('Z'))
        }
        #[cfg(not(target_os = "linux"))]
        {
            rustix::process::test_kill_process(pid).is_ok()
        }
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while still_running(rustc) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!still_running(rustc));
}

#[test]
fn cargo_recipe_keeps_paths_arguments_profile_and_target_without_shell_parsing() {
    let recipe = Recipe {
        executable: "/tmp/root with space/nuono".into(),
        directory: "/tmp/root with space".into(),
        config_path: "/tmp/root with space/nuono.toml".into(),
        arguments: vec![
            "--config".into(),
            "file with spaces.toml".into(),
            "--port".into(),
            "9934".into(),
        ],
        restart: RestartCommand::Cargo {
            program: "/toolchain/cargo".into(),
            manifest: "/repo/Cargo.toml".into(),
            profile: "release".into(),
            target: Some("x86_64-unknown-linux-gnu".into()),
            workspace_fingerprint: None,
        },
    };
    let initial = recipe.command(true).unwrap();
    assert_eq!(initial.get_program(), recipe.executable.as_os_str());
    let restart = recipe.command(false).unwrap();
    assert_eq!(restart.get_program(), "/toolchain/cargo");
    let args: Vec<_> = restart
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "run",
            "--manifest-path",
            "/repo/Cargo.toml",
            "--bin",
            "nuono",
            "--profile",
            "release",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--",
            "--config",
            "file with spaces.toml",
            "--port",
            "9934"
        ]
    );
    assert_eq!(restart.get_current_dir(), Some(recipe.directory.as_path()));
}

#[test]
fn restart_reuses_launcher_when_workspace_is_unchanged_and_falls_back_on_change() {
    let root = tempfile::tempdir().unwrap();
    let crate_src = root.path().join("crates/nuono-tooling/src");
    fs::create_dir_all(&crate_src).unwrap();
    fs::write(
        root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/nuono-tooling\"]\n",
    )
    .unwrap();
    fs::write(
        root.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .unwrap();
    fs::write(
        root.path().join("crates/nuono-tooling/Cargo.toml"),
        "[package]\nname = \"nuono-tooling\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(crate_src.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    let executable = root.path().join("nuono");
    fs::write(&executable, b"launcher-binary").unwrap();

    let fingerprint = crate::source_build::workspace_source_fingerprint(root.path())
        .unwrap()
        .expect("closed workspace fingerprint");
    let recipe = Recipe {
        executable: executable.clone(),
        directory: root.path().to_path_buf(),
        config_path: root.path().join("nuono.toml"),
        arguments: vec!["--port".into(), "9934".into()],
        restart: RestartCommand::Cargo {
            program: "/toolchain/cargo".into(),
            manifest: root.path().join("Cargo.toml"),
            profile: "release".into(),
            target: None,
            workspace_fingerprint: Some(fingerprint),
        },
    };

    // 仅新增或修改插件目录时，工作区框架指纹不变，重启直接复用当前启动器。
    fs::create_dir_all(root.path().join("plugins/demo/src")).unwrap();
    fs::write(root.path().join("plugins/demo/src/lib.rs"), "// plugin").unwrap();
    let fast_restart = recipe.command(false).unwrap();
    assert_eq!(fast_restart.get_program(), executable.as_os_str());
    let fast_args: Vec<_> = fast_restart
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(fast_args, ["--port", "9934"]);

    // 框架源码变更后，必须回退到 `cargo run` 重建启动器。
    fs::write(crate_src.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    let rebuilt_after_code = recipe.command(false).unwrap();
    assert_eq!(rebuilt_after_code.get_program(), "/toolchain/cargo");

    // 恢复框架源码但切换工具链配置时，也必须回退到 `cargo run`。
    fs::write(crate_src.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    fs::write(
        root.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.101.0\"\n",
    )
    .unwrap();
    let rebuilt_after_toolchain = recipe.command(false).unwrap();
    assert_eq!(rebuilt_after_toolchain.get_program(), "/toolchain/cargo");
}

#[test]
fn source_restart_uses_updated_toolchain_after_old_worker_exits() {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    let root = tempfile::Builder::new()
        .prefix("nuono toolchain upgrade ")
        .tempdir()
        .unwrap();
    let cargo_home = root.path().join("cargo home");
    let rustup_home = root.path().join("rustup home");
    let old_bin = rustup_home.join("toolchains/old/bin");
    let proxy = cargo_home.join("bin/cargo");
    fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    fs::create_dir_all(&old_bin).unwrap();
    let old_cargo = old_bin.join("cargo");
    fs::write(&old_cargo, "#!/bin/sh\nexit 101\n").unwrap();
    fs::write(
        &proxy,
        r#"#!/bin/sh
set -eu
test -z "${CARGO+x}"
test -z "${RUSTUP_TOOLCHAIN+x}"
test -z "${RUSTC+x}"
test -z "${RUSTDOC+x}"
test "$CARGO_BUILD_JOBS" = 3
test "$RUSTC_WRAPPER" = /custom/sccache
test "$1" = run
cat rust-toolchain.toml > selected-toolchain
"#,
    )
    .unwrap();
    for program in [&old_cargo, &proxy] {
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        root.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = 'old'\n",
    )
    .unwrap();
    let updated = "[toolchain]\nchannel = 'new'\n";
    fs::write(root.path().join("next-toolchain.toml"), updated).unwrap();
    let mut command = fixture_command(root.path(), "toolchain-upgrade");
    command
        .env("CARGO", old_cargo)
        .env("CARGO_HOME", cargo_home)
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_TOOLCHAIN", "old")
        .env("RUSTC", old_bin.join("rustc"))
        .env("RUSTDOC", old_bin.join("rustdoc"))
        .env("CARGO_BUILD_JOBS", "3")
        .env("RUSTC_WRAPPER", "/custom/sccache")
        .env(
            "PATH",
            std::env::join_paths([old_bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .process_group(0);
    assert!(Running(command.spawn().unwrap()).wait().success());
    assert_eq!(
        fs::read_to_string(root.path().join("selected-toolchain")).unwrap(),
        updated
    );
}

#[test]
fn supervised_worker_detaches_stdin_from_parent() {
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let mut command = fixture_command(root.path(), "supervisor-stdin-null");
    // 父进程保持打开的管道作为 stdin；若工作子进程误继承 stdin，读操作会一直阻塞直到超时。
    command.stdin(Stdio::piped()).process_group(0);
    let mut child = command.spawn().unwrap();
    let _keep_stdin_open = child.stdin.take().unwrap();
    let mut running = Running(child);
    assert!(running.wait().success());
}

#[test]
fn restart_recipe_uses_forge_run_when_configured_or_detected() {
    let root = tempfile::tempdir().unwrap();
    let forge_bin = root
        .path()
        .join("forge-home/bin")
        .join(format!("forge{}", std::env::consts::EXE_SUFFIX));
    fs::create_dir_all(forge_bin.parent().unwrap()).unwrap();
    fs::write(&forge_bin, "#!/bin/sh\n").unwrap();
    let config_path = root.path().join("nuono.toml");
    fs::write(&config_path, "[build]\ntool = \"forge\"\n").unwrap();

    let (mut command, tool) = crate::build_config::build_tool_command_for(
        &crate::build_config::load_build_config(&config_path).unwrap(),
        std::ffi::OsStr::new("/toolchain/cargo"),
        "cargo",
        |key| match key {
            "FORGE_HOME" => Some(root.path().join("forge-home").into_os_string()),
            _ => None,
        },
    )
    .unwrap();
    command
        .arg("run")
        .arg("--manifest-path")
        .arg(root.path().join("Cargo.toml"))
        .args([
            "--bin",
            "nuono",
            "--profile",
            "release",
            "--",
            "--port",
            "9934",
        ]);
    assert_eq!(tool, crate::build_config::BuildToolKind::Forge);
    assert_eq!(command.get_program(), forge_bin.as_os_str());
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "run",
            "--manifest-path",
            &root.path().join("Cargo.toml").to_string_lossy(),
            "--bin",
            "nuono",
            "--profile",
            "release",
            "--",
            "--port",
            "9934",
        ]
    );
}
