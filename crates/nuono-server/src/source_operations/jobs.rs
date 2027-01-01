//! 持久化源码插件操作任务（安装、更新、版本切换、卸载）与中断恢复；后台构建任务独立运行，不绑定 HTTP 请求生命周期。

mod executor;
mod submit;
#[cfg(test)]
mod tests;

#[cfg(test)]
use executor::recover_source;
use executor::recover_source_locked;
pub(crate) use submit::{
    submit, submit_checkout, submit_enable, submit_framework_checkout,
    submit_framework_checkout_with_isolations, submit_link_install, submit_uninstall,
    submit_update,
};

use super::{OperationContext, git};
use nuono_backup::operation_error::{OperationError as OpError, Result as OpResult};
#[cfg(test)]
use nuono_tooling::recovery::persist;
use nuono_tooling::recovery::{
    job_path, phase, process_alive, publication_authorized, read_jobs, staging,
};
use nuono_tooling::source_build::{self, SourceKind, SourcePlugin};
use serde::Serialize;
use std::{
    fs,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

const MAX_LOG_BYTES: usize = 256 * 1024;

pub(crate) use nuono_tooling::recovery::StoreJob;
#[derive(Serialize)]
pub(crate) struct StoreJobs {
    jobs: Vec<StoreJob>,
    source_available: bool,
    tools_available: bool,
    restart_supported: bool,
    limitation: String,
    running: Vec<SourcePlugin>,
}

pub(crate) fn directory_from_data(data: &FsPath) -> PathBuf {
    data.join("runtime/plugin-jobs")
}

pub(super) fn directory(state: &OperationContext) -> PathBuf {
    directory_from_data(&state.data)
}

/// 读取任务日志文件的尾部，提取最新一条非空输出供总览与状态横幅实时预览。
pub(super) fn read_last_log_line(directory: &FsPath, id: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let path = directory.join(format!("{id}.log"));
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    const TAIL_WINDOW: u64 = 4096;
    if len > TAIL_WINDOW {
        let _ = file.seek(SeekFrom::End(-(TAIL_WINDOW as i64)));
    }
    let mut bytes = Vec::new();
    file.take(TAIL_WINDOW).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn requested_job(directory: &FsPath, id: &str) -> OpResult<StoreJob> {
    let path = job_path(directory, id).map_err(OpError::invalid)?;
    let bytes = fs::read(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            OpError::missing("任务不存在")
        } else {
            OpError::from(error)
        }
    })?;
    if bytes.len() > 1024 * 1024 {
        return Err(OpError::from("任务记录过大"));
    }
    serde_json::from_slice(&bytes).map_err(|e| OpError::from(format!("任务记录损坏: {e}")))
}

pub(super) fn sanitize_build_line(line: &str, secrets: &[String]) -> String {
    let mut line = line.to_string();
    for secret in secrets {
        line = line.replace(secret, "[REDACTED]");
    }
    nuono_telemetry::sanitize_file_line(&line).0
}

pub(crate) fn log_output(directory: PathBuf, id: String) -> source_build::BuildOutput {
    let secrets: Vec<String> = std::env::vars()
        .filter(|(key, value)| {
            let key = key.to_ascii_uppercase();
            value.len() >= 4
                && [
                    "TOKEN",
                    "PASSWORD",
                    "SECRET",
                    "KEY",
                    "CREDENTIAL",
                    "AUTH",
                    "COOKIE",
                    "DATABASE_URL",
                ]
                .iter()
                .any(|word| key.contains(word))
        })
        .map(|(_, value)| value)
        .collect();
    let lock = std::sync::Mutex::new(());
    Arc::new(move |line| {
        let Ok(_guard) = lock.lock() else {
            return;
        };
        // 复用日志查看器的脱敏规则：抹除 URL 凭据、环境变量中的敏感密钥/Token 以及 ANSI 终端控制序列。
        let mut line = sanitize_build_line(line, &secrets);
        if line.len() > 4096 {
            let mut end = 4096;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
        }
        line.push('\n');
        let path = directory.join(format!("{id}.log"));
        let mut bytes = fs::read(&path).unwrap_or_default();
        if bytes.len() + line.len() > MAX_LOG_BYTES {
            let start = bytes.len().saturating_sub(MAX_LOG_BYTES / 2);
            let start = bytes[start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |i| start + i + 1);
            bytes.drain(..start);
        }
        bytes.extend_from_slice(line.as_bytes());
        let _ = fs::write(path, bytes);
    })
}
pub(crate) fn tool_exists(tool: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|path| {
            path.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX))
                .is_file()
        })
    })
}
pub(super) fn supervised() -> bool {
    std::env::var("NUONO_SUPERVISED").is_ok_and(|v| v == "1")
}
pub(crate) fn source_root() -> OpResult<PathBuf> {
    let current = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = crate::find_nuono_repository_root(&current)
        .ok_or_else(|| OpError::conflict("当前是预编译部署，请在构建机器调整插件并重新部署"))?;
    let executable = source_build::running_executable()
        .map(Ok)
        .unwrap_or_else(std::env::current_exe)
        .map_err(|e| e.to_string())?;
    // Windows 上 `current_exe` 返回普通盘符路径，`canonicalize` 却会加 `\\?\` 逐字前缀；统一形态后再比较。
    let executable = executable.canonicalize().unwrap_or(executable);
    let target = source_build::target_dir(&root).map_err(|e| e.to_string())?;
    let target = target.canonicalize().unwrap_or(target);
    // 优先使用启动时缓存的可执行文件路径：在 Linux 上，若运行中的二进制被新构建产物原子替换，`/proc/self/exe` 会追加 ` (deleted)` 后缀。
    let expected_names = [
        format!("nuono{}", std::env::consts::EXE_SUFFIX),
        format!("nuono-application{}", std::env::consts::EXE_SUFFIX),
    ];
    if !executable.starts_with(&target)
        || !executable.file_name().is_some_and(|name| {
            expected_names
                .iter()
                .any(|expected| name == expected.as_str())
        })
    {
        return Err(OpError::conflict(
            "当前运行的是导出程序；在线构建不会替换它。请在构建机器调整插件并重新导出，再替换部署程序。",
        ));
    }
    Ok(root)
}

/// 在受理新任务前先核对并恢复上次中断的遗留任务（必须严格核对二进制哈希与运行清单，绝不盲目假定构建已生效）。
pub(super) async fn reconcile(state: &OperationContext) -> Result<(), String> {
    let Ok(_guard) = source_build::operation_lock().try_lock_owned() else {
        return Ok(());
    };
    reconcile_locked(state).await
}
pub(super) fn job_is_applied(job: &StoreJob, running: &[SourcePlugin]) -> bool {
    if matches!(
        job.operation.as_str(),
        "framework_checkout" | "update_all" | "restart_prebuild"
    ) {
        return true;
    }
    let actual = running
        .iter()
        .find(|p| p.kind == job.kind && p.id == job.plugin_id);
    if job.operation == "uninstall" {
        actual.is_none()
    } else if job.operation == "enable" {
        actual.is_some()
    } else {
        actual
            .zip(job.expected.as_ref())
            .is_some_and(|(actual, expected)| {
                actual.kind == expected.kind
                    && actual.kind == job.kind
                    && actual.source_hash == expected.source_hash
                    && (expected.commit.is_none() || actual.commit == expected.commit)
            })
    }
}

pub(super) fn artifact_is_applied(
    job: &StoreJob,
    running: &[SourcePlugin],
    publication: Option<&source_build::Publication>,
) -> bool {
    artifact_is_applied_by_binary(
        job,
        running,
        publication,
        source_build::running_binary_sha256(),
    )
}
fn artifact_is_applied_by_binary(
    job: &StoreJob,
    running: &[SourcePlugin],
    publication: Option<&source_build::Publication>,
    running_sha256: Option<&str>,
) -> bool {
    if job.artifact.is_none() {
        return job_is_applied(job, running);
    }
    publication.is_some_and(|publication| {
        !publication.deferred_binary
            && running_sha256 == Some(publication.artifact.sha256.as_str())
            && source_build::same_sources(running, &publication.artifact.sources)
            && job_is_applied(job, running)
    })
}

/// 判断一条历史失败任务是否已被当前运行中的程序版本自然覆盖（例如用户手工 `git checkout` 并成功重启）。
pub(super) fn failed_job_is_obsolete(
    job: &StoreJob,
    running: &[SourcePlugin],
    current_framework_commit: Option<&str>,
    current_pid: u32,
) -> bool {
    if job.phase != "failed" {
        return false;
    }
    if matches!(
        job.operation.as_str(),
        "framework_checkout" | "update_all" | "restart_prebuild"
    ) {
        // 仅在服务已重启进入新进程后，才将框架提交推进视为人工升级成功，避免覆盖当前进程刚失败的任务。
        if job.owner_pid == current_pid {
            return false;
        }
        let Some(head) = current_framework_commit else {
            return false;
        };
        if let Some(previous) = job.previous_commit.as_deref()
            && !head.eq_ignore_ascii_case(previous)
        {
            return true;
        }
        if let Some(target) = job.target_commit.as_deref()
            && head.eq_ignore_ascii_case(target)
        {
            return true;
        }
        return false;
    }
    let actual = running
        .iter()
        .find(|plugin| plugin.kind == job.kind && plugin.id == job.plugin_id);
    match job.operation.as_str() {
        "install" | "enable" => actual.is_some(),
        "uninstall" => actual.is_none(),
        "update" => actual.is_some_and(|plugin| {
            job_is_applied(job, running)
                || job
                    .previous_commit
                    .as_deref()
                    .zip(plugin.commit.as_deref())
                    .is_some_and(|(prev, curr)| !curr.eq_ignore_ascii_case(prev))
                || job
                    .target_commit
                    .as_deref()
                    .zip(plugin.commit.as_deref())
                    .is_some_and(|(target, curr)| curr.eq_ignore_ascii_case(target))
        }),
        _ => false,
    }
}

pub(crate) async fn reconcile_on_startup(state: &OperationContext) {
    if let Err(error) = reconcile(state).await {
        tracing::warn!(%error, "启动核对插件任务记录失败，保留现有记录");
    }
}

pub(super) async fn reconcile_locked(state: &OperationContext) -> Result<(), String> {
    let directory = directory(state);
    let root = source_root().ok();
    let lock_root = root.clone();
    let build_lock = tokio::task::spawn_blocking(move || {
        lock_root
            .as_deref()
            .map(source_build::try_application_lock)
            .transpose()
            .map(|lock| lock.flatten())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    if root.is_some() && build_lock.is_none() {
        return Ok(());
    }
    let running = source_build::running_manifest();
    let records = read_jobs(&directory)?;
    let has_failed_framework_job = records.iter().any(|job| {
        job.phase == "failed"
            && matches!(
                job.operation.as_str(),
                "framework_checkout" | "update_all" | "restart_prebuild"
            )
    });
    let current_framework_commit = if has_failed_framework_job {
        if let Some(root) = root.as_deref() {
            git::current_commit(root).await.ok()
        } else {
            None
        }
    } else {
        None
    };
    let current_pid = std::process::id();
    for mut job in read_jobs(&directory)? {
        if job.active() {
            if job.owner_pid != current_pid && process_alive(job.owner_pid) {
                continue;
            }
            if let (Some(root), Some(lock)) = (root.as_deref(), build_lock.as_ref()) {
                if let Err(error) = recover_source_locked(root, &job, lock).await {
                    job.error = Some(format!(
                        "上次运行意外中断；恢复源码失败: {error}。请保留源码目录并联系管理员。"
                    ));
                } else {
                    job.error = Some("上次运行意外中断，已恢复可用源码；请查看日志并重试。".into());
                }
            } else {
                job.error = Some("上次操作中断；请在原构建机器检查源码后重试。".into());
            }
            phase(&directory, &mut job, "failed", "操作中断，未自动继续")?;
        } else if job.phase == "awaiting_restart" {
            let publication = build_lock
                .as_ref()
                .and_then(|lock| {
                    source_build::read_publication(&lock.target, nuono_build_meta::build_profile())
                        .ok()
                        .flatten()
                })
                .filter(|publication| publication_authorized(publication, &records));
            let applied = artifact_is_applied(&job, &running, publication.as_ref());
            if applied {
                let applied_message = apply_post_uninstall_cleanup(state, &job).await;
                phase(&directory, &mut job, "applied", &applied_message)?;
            }
        } else if failed_job_is_obsolete(
            &job,
            &running,
            current_framework_commit.as_deref(),
            current_pid,
        ) {
            job.error = None;
            phase(
                &directory,
                &mut job,
                "superseded",
                "当前运行版本已更新，旧失败记录已自动归档",
            )?;
        }
    }
    let records = read_jobs(&directory)?;
    let maintain_directory = directory.clone();
    tokio::task::spawn_blocking(move || {
        let protected = root
            .as_deref()
            .map(|root| {
                source_build::target_dir(root)
                    .and_then(|target| source_build::protected_job_ids(&target))
            })
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        staging::maintain(root.as_deref(), &maintain_directory, &records, &protected)?;
        if let Some(root) = root.as_deref()
            && let Ok(target) = source_build::target_dir(root)
            && let Err(error) = source_build::maintain_artifacts(root, &target)
        {
            tracing::warn!(%error, "保留无法校验的历史构建产物");
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(())
}

pub(crate) async fn list_jobs(
    state: &OperationContext,
    log_id: Option<&str>,
) -> OpResult<StoreJobs> {
    reconcile(state).await?;
    let mut jobs = match read_jobs(&directory(state)) {
        Ok(jobs) => jobs,
        Err(e) => return Err(e.into()),
    };
    if let Some(id) = log_id {
        if uuid::Uuid::parse_str(id).is_err() {
            return Err(OpError::invalid("任务编号无效"));
        }
        if !jobs.iter().any(|job| job.id == id) {
            return Err(OpError::missing("任务不存在"));
        }
        if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
            use std::io::Read;
            let path = directory(state).join(format!("{id}.log"));
            if let Ok(file) = fs::File::open(path) {
                let mut bytes = Vec::new();
                if file
                    .take(MAX_LOG_BYTES as u64)
                    .read_to_end(&mut bytes)
                    .is_ok()
                {
                    job.log = String::from_utf8_lossy(&bytes).into();
                }
            }
        }
    }
    let source_available = source_root().is_ok();
    let tools_available = tool_exists("cargo") && tool_exists("git");
    let limitation = if !source_available {
        "当前是预编译部署：请在构建机器安装或移除插件，再导出并替换程序。"
    } else if !tools_available {
        "安装和更新需要 Git、Cargo。请先在服务器安装缺少的工具。"
    } else if !supervised() {
        "安装完成后，可继续拉取其他插件，全部部署完成后再手动重启 Nuono（开发模式运行 cargo run，发布模式运行 cargo run --release）。"
    } else {
        "部署完成后等待重启生效，可继续拉取其他插件后统一重启。卸载后将清理插件注册和群设置，配置文件、密钥及业务数据保留。"
    };
    let dir = directory(state);
    Ok(StoreJobs {
        jobs: jobs
            .into_iter()
            .map(|mut job| {
                job.artifact = None;
                if job.active() {
                    job.last_log_line = read_last_log_line(&dir, &job.id);
                }
                job
            })
            .collect(),
        source_available,
        tools_available,
        restart_supported: supervised(),
        limitation: limitation.into(),
        running: source_build::running_manifest(),
    })
}

pub(crate) async fn retry(
    state: OperationContext,
    id: String,
    isolate_failed: bool,
) -> OpResult<StoreJob> {
    let job = requested_job(&directory(&state), &id)?;
    if job.phase != "failed" {
        return Err(OpError::conflict("只有失败的任务可以重试"));
    }
    let isolate_extensions: Vec<super::update_all::IsolateExtension> = if isolate_failed {
        if job.failed_extensions.is_empty() {
            return Err(OpError::conflict(
                "该失败任务未检测到可隔离的不兼容扩展，请直接查看错误日志",
            ));
        }
        job.failed_extensions
            .iter()
            .map(|item| super::update_all::IsolateExtension {
                kind: item.kind,
                id: item.id.clone(),
                reason: if item.summary.is_empty() {
                    "升级时因与当前框架不兼容被暂时跳过编译".to_string()
                } else {
                    format!("升级时编译不兼容：{}", item.summary)
                },
            })
            .collect()
    } else {
        Vec::new()
    };
    let operation = job.operation.clone();
    match operation.as_str() {
        "update_all" => {
            super::update_all::submit_update_all(state, isolate_extensions, job.follow_upstream)
                .await
        }
        "framework_checkout" => {
            let commit = job
                .target_commit
                .ok_or_else(|| OpError::conflict("缺少目标框架提交，无法重试"))?;
            let expected = job
                .expected_source_commit
                .or(job.previous_commit)
                .ok_or_else(|| OpError::conflict("缺少原始框架提交，请刷新版本页后重新切换"))?;
            submit_framework_checkout_with_isolations(state, commit, expected, isolate_extensions)
                .await
        }
        "enable" => submit_enable(state, super::source_key(job.kind, &job.plugin_id)).await,
        "restart_prebuild" => Err(OpError::conflict(
            "重启预编译任务不支持直接重试，请在修复源码后再次触发重启",
        )),
        "update" if job.target_commit.is_none() && job.follow_upstream => {
            if isolate_failed {
                return Err(OpError::conflict(
                    "仅联合更新或框架版本切换任务支持暂禁不兼容扩展并继续",
                ));
            }
            submit_update(state, super::source_key(job.kind, &job.plugin_id), true).await
        }
        _ => {
            if isolate_failed {
                return Err(OpError::conflict(
                    "仅联合更新或框架版本切换任务支持暂禁不兼容扩展并继续",
                ));
            }
            submit(
                state,
                super::source_key(job.kind, &job.plugin_id),
                &operation,
                job.repo_url,
                job.target_commit,
                job.expected_source_commit,
            )
            .await
        }
    }
}
/// 由管理员手动忽略一条失败任务告警，归档为 `dismissed` 并消除待处理提示。
pub(crate) async fn dismiss(state: OperationContext, id: String) -> OpResult<StoreJob> {
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(OpError::invalid("任务编号无效"));
    }
    let Ok(_guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "已有构建或缓存维护正在运行，请完成后再操作",
        ));
    };
    let dir = directory(&state);
    let mut job = requested_job(&dir, &id)?;
    if job.phase != "failed" {
        return Err(OpError::conflict("仅失败状态的任务支持忽略"));
    }
    job.error = None;
    phase(&dir, &mut job, "dismissed", "已由管理员忽略")?;
    Ok(job)
}

pub(crate) async fn restart(state: OperationContext, id: String) -> OpResult<String> {
    if nuono_backup::transfer::is_pending(&state.data)
        || state.data.join(nuono_backup::RESTORE_MARKER).exists()
    {
        return Err(OpError::conflict("已有数据恢复安排，请按恢复流程重启"));
    }
    if !supervised() {
        return Err(OpError::conflict(
            "当前没有声明进程托管，请在终端手动重启 Nuono",
        ));
    }
    let Ok(_guard) = source_build::operation_lock().try_lock_owned() else {
        return Err(OpError::conflict(
            "还有源码操作或缓存维护正在运行，请稍后重启",
        ));
    };
    let root = match source_root() {
        Ok(root) => root,
        Err(error) => return Err(error),
    };
    let jobs_directory = directory(&state);
    let validation = tokio::task::spawn_blocking(move || {
        let lock = source_build::try_application_lock(&root)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| OpError::conflict("还有源码构建正在运行，请稍后重启"))?;
        let job = requested_job(&jobs_directory, &id)?;
        if job.phase != "awaiting_restart" {
            return Err(OpError::conflict("该任务尚未构建完成，暂时不能重启"));
        }
        let publication =
            source_build::read_publication(&lock.target, nuono_build_meta::build_profile())
                .map_err(|e| e.to_string())?
                .ok_or_else(|| OpError::conflict("该任务缺少已提交构建凭据，请重新构建"))?;
        if job.artifact.is_none()
            || !publication_authorized(&publication, &read_jobs(&jobs_directory)?)
            || !job_is_applied(&job, &publication.artifact.sources)
        {
            return Err(OpError::conflict(
                "任务版本不在当前有效构建中，请刷新任务并重新构建",
            ));
        }
        source_build::verify_publication(
            &lock.target,
            &publication,
            &source_build::current_sources(&root).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, OpError>(lock)
    })
    .await
    .map_err(|e| OpError::from(e.to_string()))
    .and_then(|result| result);
    let build_lock = match validation {
        Ok(lock) => lock,
        Err(error) => return Err(error),
    };
    let control = state.framework_control.clone();
    tokio::spawn(async move {
        let _guard = _guard;
        let _build_lock = build_lock;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        control.request_restart("plugin source changes");
    });
    Ok("已安排重启，页面恢复连接后会核对生效版本。".into())
}

pub(crate) fn health_attention(data: &FsPath) -> Result<Vec<(String, String, String)>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    let jobs = read_jobs(&data.join("runtime/plugin-jobs"))?;
    let publication = source_root()
        .ok()
        .and_then(|root| source_build::target_dir(&root).ok())
        .and_then(|target| {
            source_build::read_publication(&target, nuono_build_meta::build_profile())
                .ok()
                .flatten()
        })
        .filter(|publication| publication_authorized(publication, &jobs));
    for job in jobs {
        if !seen.insert((job.kind, job.plugin_id.clone())) {
            continue;
        }
        if job.phase == "failed" {
            let title = match job.operation.as_str() {
                "update_all" => "Nuono 联合更新失败".to_string(),
                "framework_checkout" => "Nuono 框架版本切换失败".to_string(),
                "restart_prebuild" => "Nuono 重启预编译失败".to_string(),
                "enable" => format!("{} 恢复编译失败", job.plugin_id),
                _ => format!("{} 的插件操作失败", job.plugin_id),
            };
            result.push((
                format!("plugin-job-failed:{}", job.id),
                title,
                "原有程序继续运行，请打开框架变更事件查看任务日志，修复后重试；若已人工处理可直接忽略。".into(),
            ));
        } else if job.phase == "awaiting_restart"
            && !artifact_is_applied(
                &job,
                &source_build::running_manifest(),
                publication.as_ref(),
            )
        {
            let title = match job.operation.as_str() {
                "update_all" => "Nuono 联合更新等待重启生效".to_string(),
                "framework_checkout" => "Nuono 框架等待重启生效".to_string(),
                "restart_prebuild" => "Nuono 重启预编译等待重启生效".to_string(),
                _ => format!("{} 等待重启生效", job.plugin_id),
            };
            result.push((
                format!("plugin-job:{}", job.id),
                title,
                "源码已部署完成，等待重启服务后生效；可继续调整后统一重启。".into(),
            ));
        }
    }
    Ok(result)
}

/// 当卸载任务在新进程启动核对中确认已生效时，按用户勾选项清理该插件的配置/密钥和/或业务数据。
/// 仅在确认插件已不在当前运行宿主中加载后执行，避免误删仍在运行或构建失败的插件数据。
async fn apply_post_uninstall_cleanup(state: &OperationContext, job: &StoreJob) -> String {
    if job.operation != "uninstall"
        || job.kind != SourceKind::Plugin
        || (!job.purge_config && !job.purge_data)
    {
        return "当前程序已应用这次变更".into();
    }
    let target_name = job
        .runtime_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(job.plugin_id.as_str());
    if state.plugin_host.is_plugin_installed(target_name).await {
        tracing::warn!(
            plugin = %target_name,
            job_id = %job.id,
            "卸载对账发现插件仍处于已加载状态，跳过数据与配置清理"
        );
        return "当前程序已应用这次变更（检测到插件仍在运行，已跳过数据清理）".into();
    }
    let db_result = state
        .db
        .purge_uninstalled_plugin(
            target_name,
            job.purge_config,
            job.purge_data,
            "system:plugin_uninstall",
        )
        .await;
    let dir_error = if job.purge_data {
        remove_plugin_data_dir(&state.data, target_name).err()
    } else {
        None
    };
    match (db_result, dir_error) {
        (Ok(_), None) => match (job.purge_config, job.purge_data) {
            (true, true) => "当前程序已应用此次卸载，并已清理插件配置、密钥与业务数据".into(),
            (true, false) => {
                "当前程序已应用此次卸载，并已清理插件配置与密钥（业务数据保留）".into()
            }
            (false, true) => {
                "当前程序已应用此次卸载，并已清理插件业务数据（配置与密钥保留）".into()
            }
            (false, false) => "当前程序已应用这次变更".into(),
        },
        (Err(error), _) => {
            tracing::warn!(
                plugin = %target_name,
                job_id = %job.id,
                error = %error,
                "卸载后清理插件数据库记录失败"
            );
            format!("当前程序已应用此次卸载，但清理残留数据时出错：{error}")
        }
        (Ok(_), Some(error)) => {
            tracing::warn!(
                plugin = %target_name,
                job_id = %job.id,
                error = %error,
                "卸载后清理插件本地数据目录失败"
            );
            format!("当前程序已应用此次卸载，数据库已清理，但删除本地数据目录失败：{error}")
        }
    }
}

fn remove_plugin_data_dir(data: &FsPath, plugin_name: &str) -> Result<(), String> {
    if plugin_name.is_empty()
        || plugin_name == "."
        || plugin_name == ".."
        || plugin_name.contains(['/', '\\', '\0'])
    {
        return Err("插件目录名无效".into());
    }
    let dir = data.join("plugins").join(plugin_name);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}
