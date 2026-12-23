//! 前端静态产物（WebUI）自动检测、SHA-256 校验解压与免重启热切换。
//!
//! 优先级顺序：
//! 1. 环境变量 `NUONO_WEB_DIST`（供本地前端开发覆盖，禁用自动拉取）；
//! 2. 独立发行包随附目录（`crate::release::static_dir()`，离线模式禁用自动拉取）；
//! 3. 受管产物目录 `data/web/current.json` 指向的版本目录；
//! 4. 直接放置于 `data/web/index.html` 的静态目录；
//! 5. 尚未就绪时返回极简内置提示页，不阻塞机器人主程序启动。

use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use flate2::read::GzDecoder;
use nuono_runtime::config::ConfigManager;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const DEFAULT_BASE_URL: &str = "https://dist.nuono.win/dashboard";
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXTRACTED_FILES: usize = 500;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Deserialize)]
struct RemoteManifest {
    version: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    archive: String,
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CurrentState {
    dir: String,
    version: String,
    channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    sha256: String,
    updated_at: String,
}

/// 当前生效的前端静态资源状态快照。
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[schema(as = api::system::WebDistStatus)]
pub struct WebDistStatus {
    /// 来源类型：`env` / `release` / `remote` / `workspace` / `unavailable`。
    pub source: String,
    pub channel: String,
    pub base_url: String,
    pub auto_update: bool,
    pub ready: bool,
    pub updating: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// 前端静态产物同步结果。
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[schema(as = api::system::WebDistSyncResult)]
pub struct WebDistSyncResult {
    /// 结果状态：`updated` / `up_to_date` / `skipped`。
    pub outcome: String,
    pub message: String,
    pub status: WebDistStatus,
}

pub(crate) struct WebDistManager {
    data_root: PathBuf,
    base_url: String,
    channel: String,
    explicit_channel: bool,
    auto_update: bool,
    config: Arc<ConfigManager>,
    active_dir: RwLock<Option<PathBuf>>,
    status: RwLock<WebDistStatus>,
    sync_lock: Mutex<()>,
}

impl WebDistManager {
    pub(crate) fn new(
        data_dir: PathBuf,
        workspace_dist: PathBuf,
        config: Arc<ConfigManager>,
    ) -> Arc<Self> {
        let base_url = std::env::var("NUONO_WEB_DIST_URL")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let explicit_channel_value = std::env::var("NUONO_WEB_DIST_CHANNEL")
            .ok()
            .map(|value| value.trim().trim_matches('/').to_string())
            .filter(|value| !value.is_empty());
        let explicit_channel = explicit_channel_value.is_some();
        let channel =
            explicit_channel_value.unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
        let auto_env = std::env::var("NUONO_WEB_DIST_AUTO_UPDATE")
            .ok()
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off"
                )
            })
            .unwrap_or(true);

        let data_root = data_dir.join("web");
        let env_override = std::env::var_os("NUONO_WEB_DIST")
            .map(PathBuf::from)
            .filter(|path| path.join("index.html").is_file());
        let release_dir = crate::release::static_dir()
            .map(Path::to_path_buf)
            .filter(|path| path.join("index.html").is_file());

        let (initial_dir, source, auto_update, version, commit, sha256) =
            if let Some(dir) = env_override {
                (Some(dir), "env", false, None, None, None)
            } else if let Some(dir) = release_dir {
                (Some(dir), "release", false, None, None, None)
            } else if let Some((dir, state)) = read_current_managed(&data_root) {
                (
                    Some(dir),
                    "remote",
                    auto_env,
                    Some(state.version),
                    state.commit,
                    Some(state.sha256),
                )
            } else if workspace_dist.join("index.html").is_file() {
                (
                    Some(workspace_dist),
                    "workspace",
                    auto_env,
                    None,
                    None,
                    None,
                )
            } else {
                (None, "unavailable", auto_env, None, None, None)
            };

        let ready = initial_dir.is_some();
        let status = WebDistStatus {
            source: source.to_string(),
            channel: channel.clone(),
            base_url: base_url.clone(),
            auto_update,
            ready,
            updating: false,
            version,
            commit,
            sha256,
            last_checked_at: None,
            last_error: None,
        };

        Arc::new(Self {
            data_root,
            base_url,
            channel,
            explicit_channel,
            auto_update,
            config,
            active_dir: RwLock::new(initial_dir),
            status: RwLock::new(status),
            sync_lock: Mutex::new(()),
        })
    }

    pub(crate) fn needs_initial_fetch(&self) -> bool {
        self.auto_update && self.active_dir().is_none()
    }

    pub(crate) fn active_dir(&self) -> Option<PathBuf> {
        self.active_dir
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub(crate) fn status(&self) -> WebDistStatus {
        self.status
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// 后台同步前端产物：
    /// - 已有本地缓存时立即检查一次是否有新版本并免重启热切换；
    /// - 若启动前首次拉取失败（仍无本地前端），短间隔重试一次，网络恢复后自动就绪。
    pub(crate) async fn run_startup_sync(
        self: Arc<Self>,
        delayed_retry: bool,
        shutdown: CancellationToken,
    ) {
        if !self.auto_update {
            return;
        }
        if delayed_retry {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
        match tokio::select! {
            () = shutdown.cancelled() => return,
            result = self.sync_once() => result,
        } {
            Ok(result) => {
                if result.outcome == "updated" {
                    tracing::info!(
                        channel = %result.status.channel,
                        version = ?result.status.version,
                        sha256 = ?result.status.sha256,
                        "前端静态产物已更新并热切换生效"
                    );
                } else {
                    tracing::debug!(outcome = %result.outcome, "前端静态产物检查完成");
                }
            }
            Err(error) => {
                tracing::warn!(%error, channel = %self.channel, "后台检查前端静态产物失败，服务继续运行");
            }
        }
    }

    /// 检查远端 manifest.json，如有更新则下载、校验 SHA-256、安全解压并原子热切换。
    pub(crate) async fn sync_once(&self) -> Result<WebDistSyncResult, String> {
        let _guard = self.sync_lock.lock().await;
        if !self.auto_update {
            let status = self.status();
            return Ok(WebDistSyncResult {
                outcome: "skipped".into(),
                message: "当前使用本地指定或离线发行版前端目录，已跳过远端同步".into(),
                status,
            });
        }
        self.set_updating(true);
        let outcome = self.sync_locked().await;
        self.set_updating(false);
        let now = chrono::Utc::now().to_rfc3339();
        match outcome {
            Ok(result) => {
                let mut status = self
                    .status
                    .write()
                    .unwrap_or_else(|poison| poison.into_inner());
                status.last_checked_at = Some(now);
                status.last_error = None;
                let snapshot = status.clone();
                drop(status);
                Ok(WebDistSyncResult {
                    status: snapshot,
                    ..result
                })
            }
            Err(error) => {
                let mut status = self
                    .status
                    .write()
                    .unwrap_or_else(|poison| poison.into_inner());
                status.last_checked_at = Some(now);
                status.last_error = Some(error.clone());
                Err(error)
            }
        }
    }

    async fn sync_locked(&self) -> Result<WebDistSyncResult, String> {
        let proxy = self
            .config
            .snapshot()
            .await
            .plugin_store
            .effective_proxy_url()
            .map(str::to_string);
        let client = build_http_client(proxy.as_deref())?;

        let candidates = candidate_channels(&self.channel, self.explicit_channel);
        let (resolved_channel, manifest) =
            fetch_manifest_with_fallback(&client, &self.base_url, &candidates).await?;

        let current_sha = self.status().sha256;
        let has_ready_local = self
            .active_dir()
            .is_some_and(|dir| dir.join("index.html").is_file());
        if has_ready_local
            && current_sha
                .as_deref()
                .is_some_and(|sha| sha.eq_ignore_ascii_case(&manifest.sha256))
        {
            return Ok(WebDistSyncResult {
                outcome: "up_to_date".into(),
                message: "前端静态产物已是最新版本".into(),
                status: self.status(),
            });
        }

        let archive_url = format!(
            "{}/{}/{}",
            self.base_url, resolved_channel, manifest.archive
        );
        validate_fetch_url(&archive_url)?;
        let archive_bytes =
            fetch_bounded(&client, &archive_url, MAX_ARCHIVE_BYTES, ARCHIVE_TIMEOUT).await?;

        if let Some(expected_size) = manifest.size
            && archive_bytes.len() as u64 != expected_size
        {
            return Err(format!(
                "前端产物包体积校验失败（期望 {expected_size} 字节，实际 {} 字节）",
                archive_bytes.len()
            ));
        }
        let actual_sha = hex::encode(Sha256::digest(&archive_bytes));
        if !actual_sha.eq_ignore_ascii_case(&manifest.sha256) {
            return Err(format!(
                "前端产物包 SHA-256 校验失败（期望 {}，实际 {}）",
                &manifest.sha256[..12],
                &actual_sha[..12]
            ));
        }

        let data_root = self.data_root.clone();
        let manifest_clone = manifest.clone();
        let channel_for_install = resolved_channel.clone();
        let previous_active = read_current_managed(&self.data_root).map(|(_, state)| state.dir);
        let (target_dir, next_state) = tokio::task::spawn_blocking(move || {
            install_archive_atomically(
                &data_root,
                &channel_for_install,
                &manifest_clone,
                &archive_bytes,
                previous_active.as_deref(),
            )
        })
        .await
        .map_err(|error| format!("解压前端产物任务异常: {error}"))??;

        {
            let mut dir_guard = self
                .active_dir
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            *dir_guard = Some(target_dir);
        }
        {
            let mut status = self
                .status
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            status.source = "remote".into();
            status.channel = resolved_channel;
            status.ready = true;
            status.version = Some(next_state.version.clone());
            status.commit = next_state.commit.clone();
            status.sha256 = Some(next_state.sha256.clone());
        }

        Ok(WebDistSyncResult {
            outcome: "updated".into(),
            message: format!(
                "前端静态产物已更新至 v{}（{}）并热切换生效",
                next_state.version,
                &next_state.sha256[..12]
            ),
            status: self.status(),
        })
    }

    fn set_updating(&self, updating: bool) {
        let mut status = self
            .status
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        status.updating = updating;
    }

    /// 当本地尚无可用前端静态文件时展示的内置降级页面。
    pub(crate) fn unavailable_html(&self) -> String {
        let status = self.status();
        let detail = if status.updating {
            "后台正在从远端拉取前端静态资源，请稍候刷新页面。".to_string()
        } else if let Some(err) = status.last_error {
            format!("最近一次拉取失败：{}", escape_html(&err))
        } else {
            "本地尚未就绪前端静态产物，请检查网络或代理设置后重启服务。".to_string()
        };
        format!(
            "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <title>Nuono WebUI 正在准备</title>\
             <style>body{{font-family:system-ui,-apple-system,sans-serif;background:#f8fafc;color:#1e293b;\
             display:grid;place-items:center;min-height:100vh;margin:0;padding:24px}}\
             .card{{max-width:520px;background:#fff;border:1px solid #e2e8f0;border-radius:16px;\
             padding:28px;box-shadow:0 10px 30px rgba(15,23,42,.06)}}h1{{margin:0 0 12px;font-size:20px}}\
             p{{margin:8px 0;line-height:1.6;color:#475569;font-size:14px}}\
             code{{background:#f1f5f9;padding:2px 6px;border-radius:6px;font-size:12px}}</style></head>\
             <body><main class=\"card\"><h1>Nuono 前端资源正在准备</h1>\
             <p>{detail}</p>\
             <p>目标通道：<code>{}</code>（<code>{}</code>）</p>\
             <p>机器人核心服务正常运行中；也可通过环境变量 <code>NUONO_WEB_DIST</code> 指定本地前端目录。</p>\
             </main></body></html>",
            escape_html(&status.channel),
            escape_html(&status.base_url),
        )
    }
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn validate_fetch_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "前端产物下载地址无效".to_string())?;
    let is_local_http =
        url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
    if url.scheme() != "https" && !is_local_http {
        return Err("前端产物地址必须使用 HTTPS".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("前端产物地址不能包含内嵌凭据".into());
    }
    Ok(())
}

fn validate_manifest(manifest: &RemoteManifest) -> Result<(), String> {
    if manifest.version.trim().is_empty() {
        return Err("前端清单缺少 version 字段".into());
    }
    if manifest.sha256.len() != 64 || !manifest.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("前端清单中的 sha256 无效".into());
    }
    if manifest.archive.is_empty()
        || manifest.archive.len() > 128
        || manifest.archive.contains('/')
        || manifest.archive.contains('\\')
        || manifest.archive.contains("..")
        || !manifest.archive.ends_with(".tar.gz")
    {
        return Err("前端清单中的 archive 文件名无效".into());
    }
    Ok(())
}

fn candidate_channels(primary: &str, explicit: bool) -> Vec<String> {
    if explicit || primary == "latest" {
        vec![primary.to_string()]
    } else {
        vec![primary.to_string(), "latest".to_string()]
    }
}

/// 按候选通道顺序拉取并校验 `manifest.json`；当版本通道尚未发布（返回 404 或静态站点回退页）时自动回退到 `latest`。
async fn fetch_manifest_with_fallback(
    client: &reqwest::Client,
    base_url: &str,
    candidates: &[String],
) -> Result<(String, RemoteManifest), String> {
    let mut last_error = String::from("未找到可用的前端静态产物通道");
    for (index, channel) in candidates.iter().enumerate() {
        let manifest_url = format!("{base_url}/{channel}/manifest.json");
        validate_fetch_url(&manifest_url)?;
        match fetch_bounded(client, &manifest_url, MAX_MANIFEST_BYTES, MANIFEST_TIMEOUT).await {
            Ok(bytes) => match serde_json::from_slice::<RemoteManifest>(&bytes) {
                Ok(manifest) => {
                    validate_manifest(&manifest)?;
                    if index > 0 {
                        tracing::info!(
                            requested = %candidates[0],
                            resolved = %channel,
                            version = %manifest.version,
                            "当前版本专属前端通道尚未发布，已自动切换至 latest 通道"
                        );
                    }
                    return Ok((channel.clone(), manifest));
                }
                Err(error) => {
                    last_error = format!("解析前端清单 manifest.json 失败: {error}");
                    if index + 1 < candidates.len() {
                        tracing::debug!(
                            channel = %channel,
                            fallback = %candidates[index + 1],
                            "通道未返回有效 manifest.json，尝试回退"
                        );
                        continue;
                    }
                }
            },
            Err(error) => {
                last_error = error;
                if index + 1 < candidates.len() {
                    tracing::debug!(
                        channel = %channel,
                        fallback = %candidates[index + 1],
                        "拉取版本通道失败，尝试回退"
                    );
                    continue;
                }
            }
        }
    }
    Err(last_error)
}

fn build_http_client(proxy_url: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("Nuono/{}", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::limited(3));
    if let Some(proxy_url) = proxy_url {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|error| format!("前端同步代理地址无效: {error}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|error| format!("创建前端同步 HTTP 客户端失败: {error}"))
}

async fn fetch_bounded(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| format!("请求 {url} 失败: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("请求 {url} 返回 HTTP {status}"));
    }
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(format!("远端响应体积超出限制（最大 {max_bytes} 字节）"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("读取 {url} 响应体失败: {error}"))?
    {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(format!("远端响应体积超出限制（最大 {max_bytes} 字节）"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn read_current_managed(data_root: &Path) -> Option<(PathBuf, CurrentState)> {
    let content = fs::read_to_string(data_root.join("current.json")).ok()?;
    let state: CurrentState = serde_json::from_str(&content).ok()?;
    let rel = Path::new(&state.dir);
    if !is_safe_relative_path(rel) {
        return None;
    }
    let full = data_root.join(rel);
    if full.join("index.html").is_file() {
        Some((full, state))
    } else {
        None
    }
}

fn is_safe_relative_path(path: &Path) -> bool {
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

fn install_archive_atomically(
    data_root: &Path,
    channel: &str,
    manifest: &RemoteManifest,
    archive_bytes: &[u8],
    previous_dir: Option<&str>,
) -> Result<(PathBuf, CurrentState), String> {
    let releases_dir = data_root.join("releases");
    fs::create_dir_all(&releases_dir).map_err(|error| format!("创建前端缓存目录失败: {error}"))?;

    let staging = releases_dir.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&staging).map_err(|error| format!("创建前端临时解压目录失败: {error}"))?;

    if let Err(error) = extract_targz_safely(archive_bytes, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if !staging.join("index.html").is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err("前端产物包缺少 index.html，已拒绝应用".into());
    }

    let folder_name = manifest.sha256[..16].to_ascii_lowercase();
    let final_dir = releases_dir.join(&folder_name);
    if final_dir.exists() {
        fs::remove_dir_all(&final_dir).map_err(|error| format!("清理旧缓存目录失败: {error}"))?;
    }
    fs::rename(&staging, &final_dir).map_err(|error| {
        let _ = fs::remove_dir_all(&staging);
        format!("原子切换前端目录失败: {error}")
    })?;

    let state = CurrentState {
        dir: format!("releases/{folder_name}"),
        version: manifest.version.clone(),
        channel: manifest
            .channel
            .clone()
            .unwrap_or_else(|| channel.to_string()),
        commit: manifest.commit.clone(),
        sha256: manifest.sha256.to_ascii_lowercase(),
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    let current_path = data_root.join("current.json");
    let temp_current = data_root.join(format!(".current-{}.json", uuid::Uuid::new_v4()));
    let encoded = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
    fs::write(&temp_current, encoded)
        .and_then(|()| fs::rename(&temp_current, &current_path))
        .map_err(|error| {
            let _ = fs::remove_file(&temp_current);
            format!("写入前端当前版本索引失败: {error}")
        })?;

    prune_old_releases(&releases_dir, &folder_name, previous_dir);
    Ok((final_dir, state))
}

fn extract_targz_safely(archive_bytes: &[u8], dest: &Path) -> Result<(), String> {
    let decoder = GzDecoder::new(archive_bytes);
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("读取前端压缩包目录失败: {error}"))?;

    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;

    for entry in entries {
        let mut entry = entry.map_err(|error| format!("读取前端压缩包条目失败: {error}"))?;
        let entry_type = entry.header().entry_type();
        let rel = entry
            .path()
            .map_err(|error| format!("解析前端压缩包路径失败: {error}"))?
            .into_owned();
        if !is_safe_relative_path(&rel) {
            return Err(format!("前端压缩包包含非法路径: {}", rel.display()));
        }
        match entry_type {
            EntryType::Directory => {
                fs::create_dir_all(dest.join(&rel))
                    .map_err(|error| format!("创建目录失败: {error}"))?;
            }
            EntryType::Regular => {
                file_count += 1;
                if file_count > MAX_EXTRACTED_FILES {
                    return Err("前端压缩包文件数量超出安全上限".into());
                }
                let out_path = dest.join(&rel);
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| format!("创建父目录失败: {error}"))?;
                }
                let mut file = fs::File::create(&out_path)
                    .map_err(|error| format!("写入前端文件失败: {error}"))?;
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let read = entry
                        .read(&mut buf)
                        .map_err(|error| format!("解压前端文件失败: {error}"))?;
                    if read == 0 {
                        break;
                    }
                    total_bytes += read as u64;
                    if total_bytes > MAX_EXTRACTED_BYTES {
                        return Err("前端压缩包解压总大小超出安全上限".into());
                    }
                    std::io::Write::write_all(&mut file, &buf[..read])
                        .map_err(|error| format!("写入前端文件失败: {error}"))?;
                }
            }
            _ => {
                return Err(format!(
                    "前端压缩包包含不被允许的条目类型: {}",
                    rel.display()
                ));
            }
        }
    }
    Ok(())
}

fn prune_old_releases(releases_dir: &Path, keep_current: &str, previous_dir: Option<&str>) {
    let keep_prev = previous_dir
        .and_then(|dir| Path::new(dir).file_name())
        .and_then(|name| name.to_str());
    let Ok(entries) = fs::read_dir(releases_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == keep_current || keep_prev == Some(name) {
            continue;
        }
        let _ = fs::remove_dir_all(entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn make_targz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for (name, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, *name, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        std::io::Write::write_all(&mut gz, &tar_buf).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn install_archive_extracts_verifies_and_prunes_old_releases() {
        let temp = tempfile::tempdir().unwrap();
        let data_root = temp.path().join("web");

        let archive_v1 = make_targz(&[
            ("index.html", b"<html>v1</html>"),
            ("app-1111.js", b"console.log(1)"),
        ]);
        let sha_v1 = hex::encode(Sha256::digest(&archive_v1));
        let manifest_v1 = RemoteManifest {
            version: "0.0.15".into(),
            channel: Some("v0.0.15".into()),
            commit: Some("aaaa".into()),
            archive: "nuono-dashboard-v1.tar.gz".into(),
            sha256: sha_v1.clone(),
            size: Some(archive_v1.len() as u64),
        };
        let (dir1, state1) =
            install_archive_atomically(&data_root, "v0.0.15", &manifest_v1, &archive_v1, None)
                .unwrap();
        assert_eq!(
            fs::read_to_string(dir1.join("index.html")).unwrap(),
            "<html>v1</html>"
        );
        let (loaded_dir, loaded_state) = read_current_managed(&data_root).unwrap();
        assert_eq!(loaded_dir, dir1);
        assert_eq!(loaded_state.sha256, sha_v1);

        // 连续安装 v2 与 v3，应保留 v3（当前）与 v2（上一版），自动清理 v1。
        let archive_v2 = make_targz(&[("index.html", b"<html>v2</html>")]);
        let sha_v2 = hex::encode(Sha256::digest(&archive_v2));
        let manifest_v2 = RemoteManifest {
            sha256: sha_v2,
            size: Some(archive_v2.len() as u64),
            ..manifest_v1.clone()
        };
        let (dir2, state2) = install_archive_atomically(
            &data_root,
            "v0.0.15",
            &manifest_v2,
            &archive_v2,
            Some(&state1.dir),
        )
        .unwrap();

        let archive_v3 = make_targz(&[("index.html", b"<html>v3</html>")]);
        let sha_v3 = hex::encode(Sha256::digest(&archive_v3));
        let manifest_v3 = RemoteManifest {
            sha256: sha_v3,
            size: Some(archive_v3.len() as u64),
            ..manifest_v1
        };
        let (dir3, _) = install_archive_atomically(
            &data_root,
            "v0.0.15",
            &manifest_v3,
            &archive_v3,
            Some(&state2.dir),
        )
        .unwrap();
        assert!(dir3.exists());
        assert!(dir2.exists());
        assert!(!dir1.exists());
    }

    #[test]
    fn safe_extract_rejects_symlinks_and_missing_index() {
        let temp = tempfile::tempdir().unwrap();
        let no_index = make_targz(&[("app.js", b"hello")]);
        let sha = hex::encode(Sha256::digest(&no_index));
        let manifest = RemoteManifest {
            version: "0.0.15".into(),
            channel: None,
            commit: None,
            archive: "a.tar.gz".into(),
            sha256: sha,
            size: Some(no_index.len() as u64),
        };
        let err = install_archive_atomically(temp.path(), "v0.0.15", &manifest, &no_index, None)
            .unwrap_err();
        assert!(err.contains("index.html"));

        // 构造含符号链接的恶意压缩包，必须被拒绝。
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(&mut header, "evil", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        std::io::Write::write_all(&mut gz, &tar_buf).unwrap();
        let evil = gz.finish().unwrap();
        let dest = temp.path().join("evil-out");
        fs::create_dir_all(&dest).unwrap();
        let err = extract_targz_safely(&evil, &dest).unwrap_err();
        assert!(err.contains("不被允许"));
    }

    #[test]
    fn candidate_channels_falls_back_to_latest_only_when_not_explicit() {
        assert_eq!(
            candidate_channels("v0.0.16", false),
            vec!["v0.0.16".to_string(), "latest".to_string()]
        );
        assert_eq!(
            candidate_channels("v0.0.16", true),
            vec!["v0.0.16".to_string()]
        );
        assert_eq!(
            candidate_channels("latest", false),
            vec!["latest".to_string()]
        );
    }
}
