//! 源码构建子进程调度、日志流采集与跨平台路径规整。

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

static STOP_COMMANDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn shutdown_operations() {
    STOP_COMMANDS.store(true, std::sync::atomic::Ordering::Release);
}
pub(super) fn stop_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Some(group) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) enum CommandLifecycle {
    /// 前台交互式命令：保留在当前终端进程组，不施加超时。
    Foreground,
    /// 后台托管命令：使用独立进程组，响应停机信号，并按给定上限控制超时（`None` 表示不限时）。
    Managed { timeout: Option<Duration> },
}

impl CommandLifecycle {
    fn is_managed(&self) -> bool {
        matches!(self, Self::Managed { .. })
    }

    fn timeout(&self) -> Option<Duration> {
        match self {
            Self::Foreground => None,
            Self::Managed { timeout } => *timeout,
        }
    }
}

pub type BuildOutput = Arc<dyn Fn(&str) + Send + Sync>;
/// 使用受限的单行缓冲区读取子进程 stdout 和 stderr，避免在内存中积压完整的 Cargo 输出。
pub fn run_logged(command: &mut Command, output: BuildOutput) -> Result<()> {
    run_logged_with_outputs(
        command,
        output.clone(),
        output,
        4096,
        CommandLifecycle::Managed {
            timeout: Some(nuono_domain::deployment::DEFAULT_BUILD_TIMEOUT),
        },
    )
}

fn format_timeout_label(limit: Duration) -> String {
    let secs = limit.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} 分钟", secs / 60)
    } else if secs > 0 {
        format!("{secs} 秒")
    } else {
        format!("{} 毫秒", limit.as_millis())
    }
}

pub(super) fn run_logged_with_outputs(
    command: &mut Command,
    stdout_output: BuildOutput,
    stderr_output: BuildOutput,
    stdout_line_limit: usize,
    lifecycle: CommandLifecycle,
) -> Result<()> {
    let manage_lifecycle = lifecycle.is_managed();
    let timeout = lifecycle.timeout();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if manage_lifecycle {
            command.process_group(0);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .context("无法启动外部命令，请检查 Git / Cargo 是否已安装")?;
    fn drain(
        reader: impl Read + Send + 'static,
        output: BuildOutput,
        line_limit: usize,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut line = Vec::new();
            let mut truncated = false;
            loop {
                let available = match reader.fill_buf() {
                    Ok(v) if !v.is_empty() => v,
                    _ => break,
                };
                let end = available
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(available.len(), |i| i + 1);
                let remaining = line_limit.saturating_sub(line.len());
                if end > remaining {
                    truncated = true;
                }
                line.extend_from_slice(&available[..end.min(remaining)]);
                let newline = available[end - 1] == b'\n';
                reader.consume(end);
                if newline {
                    if truncated {
                        output(&format!("[输出行超过 {line_limit} 字节，已隐藏]"));
                    } else {
                        output(String::from_utf8_lossy(&line).trim_end());
                    }
                    line.clear();
                    truncated = false;
                }
            }
            if !line.is_empty() {
                if truncated {
                    output(&format!("[输出行超过 {line_limit} 字节，已隐藏]"));
                } else {
                    output(&String::from_utf8_lossy(&line));
                }
            }
        })
    }
    let stdout = drain(
        child.stdout.take().context("missing stdout")?,
        stdout_output,
        stdout_line_limit,
    );
    let stderr = drain(
        child.stderr.take().context("missing stderr")?,
        stderr_output,
        4096,
    );
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if manage_lifecycle && STOP_COMMANDS.load(std::sync::atomic::Ordering::Acquire) {
            stop_child(&mut child);
            let _ = stdout.join();
            let _ = stderr.join();
            return Err(anyhow::anyhow!(
                "服务正在停止，已结束构建；下次启动会检查并恢复中断任务"
            ));
        }
        if let Some(limit) = timeout
            && started.elapsed() > limit
        {
            stop_child(&mut child);
            let _ = stdout.join();
            let _ = stderr.join();
            return Err(anyhow::anyhow!(
                "操作超过 {}，已停止；请检查网络和机器资源后重试（可在 nuono.toml [build] 中调整 timeout_mins）",
                format_timeout_label(limit)
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = stdout.join();
    let _ = stderr.join();
    ensure!(
        status.success(),
        "命令执行失败（{}），请查看任务日志",
        status
    );
    Ok(())
}

pub(super) fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    if fs::read(path).ok().as_deref() != Some(bytes) {
        fs::write(path, bytes)?;
    }
    Ok(())
}

pub fn target_dir(root: &Path) -> Result<PathBuf> {
    let path = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

/// 仅剥离盘符（`\\?\C:\...`）与 UNC（`\\?\UNC\...`）形式的逐字前缀，
/// 保留 `\\?\Volume{...}\...` 等设备/卷 GUID 路径以免破坏为相对路径。
#[cfg(any(windows, test))]
pub(super) fn strip_verbatim_wide(wide: &[u16]) -> Option<Vec<u16>> {
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

    let remainder = wide.strip_prefix(&VERBATIM)?;
    let is_drive = remainder.len() >= 3
        && u8::try_from(remainder[0]).is_ok_and(|b| b.is_ascii_alphabetic())
        && remainder[1] == b':' as u16
        && remainder[2] == b'\\' as u16;
    if is_drive {
        return Some(remainder.to_vec());
    }
    let is_unc = remainder.len() >= 4
        && remainder[0..4]
            .iter()
            .zip(b"UNC\\")
            .all(|(&unit, &expected)| {
                u8::try_from(unit).is_ok_and(|b| b.eq_ignore_ascii_case(&expected))
            });
    if is_unc {
        let mut units = Vec::with_capacity(remainder.len() - 2);
        units.extend_from_slice(&[b'\\' as u16, b'\\' as u16]);
        units.extend_from_slice(&remainder[4..]);
        return Some(units);
    }
    None
}

/// 把路径转换成可以安全传给外部工具链与生成的 `Cargo.toml` 的形态。
///
/// Windows 上 `fs::canonicalize` 返回 `\\?\` 逐字前缀，MinGW `ld` 与部分外部命令无法解析该形式。
/// 仅在构造子进程参数与外部清单路径时去掉盘符/UNC 逐字前缀，内部比较与身份校验继续使用原路径。
#[cfg(windows)]
pub fn external_path(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    // 逐字比较 UTF-16 单元，避免经过有损的 UTF-8 转换破坏无法解码的文件名。
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    match strip_verbatim_wide(&wide) {
        Some(rebuilt) => PathBuf::from(OsString::from_wide(&rebuilt)),
        None => path.to_path_buf(),
    }
}

/// 非 Windows 平台没有逐字前缀，原样返回。
#[cfg(not(windows))]
pub fn external_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}
