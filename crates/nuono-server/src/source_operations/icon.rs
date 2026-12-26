//! 插件商店扩展图标读取与缓存（优先本机源码，未安装时经商店网络配置代理拉取并落盘缓存）。
use super::{find_store_plugin, readme::parse_github_repo, store_root};
use crate::operation_error::{OperationError as OpError, Result as OpResult};
use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use nuono_runtime::config::PluginStoreConfig;
use nuono_tooling::source_build::{ICON_FILES, MAX_ICON_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const PINNED_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const FLOATING_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_CACHE_FILE_BYTES: u64 = (MAX_ICON_BYTES as u64) * 2 + 4096;

/// 已校验的商店图标资源，可直接生成带安全响应头与缓存校验的 HTTP 响应。
#[derive(Debug, Clone)]
pub(crate) struct StoreIconAsset {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    pub hash: String,
}

impl StoreIconAsset {
    fn from_bytes(content_type: &'static str, bytes: Vec<u8>) -> Option<Self> {
        if !is_valid_icon_bytes(content_type, &bytes) {
            return None;
        }
        let hash = hex::encode(Sha256::digest(&bytes));
        Some(Self {
            content_type,
            bytes,
            hash,
        })
    }

    pub(crate) fn response(&self, request: &HeaderMap) -> Response {
        let etag = format!("\"{}\"", self.hash);
        let unchanged = request.get_all(header::IF_NONE_MATCH).iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value.split(',').any(|candidate| {
                    let candidate = candidate.trim();
                    candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
                })
            })
        });
        let mut response = Response::new(if unchanged {
            Body::empty()
        } else {
            Body::from(self.bytes.clone())
        });
        if unchanged {
            *response.status_mut() = StatusCode::NOT_MODIFIED;
        }
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(self.content_type),
        );
        headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=3600"),
        );
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if self.content_type == "image/svg+xml" {
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"),
            );
        }
        response
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedStoreIcon {
    /// 命中时记录 MIME 与 Base64 内容；已确认远端不存在图标时两者均为 `None`（负缓存）。
    content_type: Option<String>,
    data_base64: Option<String>,
}

fn known_content_type(raw: &str) -> Option<&'static str> {
    ICON_FILES
        .iter()
        .find_map(|(_, mime)| (*mime == raw).then_some(*mime))
}

/// 校验图标字节格式，避免把镜像站返回的 HTML 错误页误当成图标缓存。
pub(crate) fn is_valid_icon_bytes(content_type: &'static str, bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return false;
    }
    match content_type {
        "image/svg+xml" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return false;
            };
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            let lower = trimmed.to_ascii_lowercase();
            !lower.starts_with("<html")
                && !lower.starts_with("<!doctype html")
                && lower.contains("<svg")
        }
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

fn cache_path(root: &Path, repo_url: &str, reference: &str) -> PathBuf {
    let key = hex::encode(Sha256::digest(
        format!("{repo_url}\n{reference}").as_bytes(),
    ));
    root.join("target")
        .join("nuono-plugin-store")
        .join("icons")
        .join(format!("{key}.json"))
}

fn cache_ttl(pinned: bool) -> Duration {
    if pinned {
        PINNED_CACHE_TTL
    } else {
        FLOATING_CACHE_TTL
    }
}

/// 从扩展根目录读取 `icon.svg` / `icon.png` / `icon.webp`（拒绝符号链接越界与超大文件）。
pub(crate) fn read_local_icon(target: &Path) -> Option<StoreIconAsset> {
    let canonical_root = target.canonicalize().ok()?;
    for (filename, content_type) in ICON_FILES {
        let path = target.join(filename);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() == 0
            || metadata.len() > MAX_ICON_BYTES as u64
        {
            continue;
        }
        let Ok(canonical_path) = path.canonicalize() else {
            continue;
        };
        if canonical_path.parent() != Some(canonical_root.as_path()) {
            continue;
        }
        let Ok(file) = fs::File::open(&canonical_path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        if file
            .take((MAX_ICON_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
        {
            continue;
        }
        if let Some(asset) = StoreIconAsset::from_bytes(content_type, bytes) {
            return Some(asset);
        }
    }
    None
}

/// 快速判断扩展根目录是否存在合法图标文件，用于目录列表决定是否下发 `icon_url`。
pub(crate) fn local_icon_exists(target: &Path) -> bool {
    let Ok(canonical_root) = target.canonicalize() else {
        return false;
    };
    for (filename, _) in ICON_FILES {
        let path = target.join(filename);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_file()
            && !metadata.file_type().is_symlink()
            && metadata.len() > 0
            && metadata.len() <= MAX_ICON_BYTES as u64
            && path
                .canonicalize()
                .is_ok_and(|p| p.parent() == Some(canonical_root.as_path()))
        {
            return true;
        }
    }
    false
}

/// 同步检查磁盘负缓存：若已确认该仓库该提交没有图标且未过期，则列表直接省略 `icon_url` 避免无谓 404。
pub(crate) fn is_cached_miss(root: &Path, repo_url: &str, reference: &str, pinned: bool) -> bool {
    let path = cache_path(root, repo_url, reference);
    let Ok(metadata) = fs::metadata(&path) else {
        return false;
    };
    if metadata.len() > MAX_CACHE_FILE_BYTES {
        return false;
    }
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    if !SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age < cache_ttl(pinned))
    {
        return false;
    }
    let Ok(raw) = fs::read(&path) else {
        return false;
    };
    let Ok(cached) = serde_json::from_slice::<CachedStoreIcon>(&raw) else {
        return false;
    };
    cached.content_type.is_none() && cached.data_base64.is_none()
}

async fn read_cached(path: &Path, ttl: Duration) -> Option<Option<StoreIconAsset>> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if metadata.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let modified = metadata.modified().ok()?;
    if !SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age < ttl)
    {
        return None;
    }
    let raw = tokio::fs::read(path).await.ok()?;
    let cached: CachedStoreIcon = serde_json::from_slice(&raw).ok()?;
    match (
        cached.content_type.as_deref(),
        cached.data_base64.as_deref(),
    ) {
        (None, None) => Some(None),
        (Some(raw_mime), Some(encoded)) => {
            let content_type = known_content_type(raw_mime)?;
            let bytes = BASE64.decode(encoded).ok()?;
            let asset = StoreIconAsset::from_bytes(content_type, bytes)?;
            Some(Some(asset))
        }
        _ => None,
    }
}

async fn write_cached(path: &Path, asset: Option<&StoreIconAsset>) {
    let Some(dir) = path.parent() else {
        return;
    };
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    let cached = match asset {
        Some(icon) => CachedStoreIcon {
            content_type: Some(icon.content_type.to_string()),
            data_base64: Some(BASE64.encode(&icon.bytes)),
        },
        None => CachedStoreIcon {
            content_type: None,
            data_base64: None,
        },
    };
    let Ok(bytes) = serde_json::to_vec(&cached) else {
        return;
    };
    let tmp = dir.join(format!("icon-{}.tmp", uuid::Uuid::new_v4()));
    if tokio::fs::write(&tmp, bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, path).await;
    } else {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}

enum DownloadOutcome {
    Found(Vec<u8>),
    NotFound,
    Unavailable,
}

async fn download_icon_bounded(client: &reqwest::Client, url: &str) -> DownloadOutcome {
    let Ok(mut response) = client.get(url).send().await else {
        return DownloadOutcome::Unavailable;
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return DownloadOutcome::NotFound;
    }
    if !response.status().is_success() {
        return DownloadOutcome::Unavailable;
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ICON_BYTES as u64)
    {
        return DownloadOutcome::NotFound;
    }
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > MAX_ICON_BYTES.saturating_sub(bytes.len()) {
            return DownloadOutcome::NotFound;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        DownloadOutcome::NotFound
    } else {
        DownloadOutcome::Found(bytes)
    }
}

/// 加载商店扩展的图标资源（支持本机源码、磁盘缓存与远端 GitHub 代理拉取）。
pub(crate) async fn load_icon(
    id: &str,
    cfg: &PluginStoreConfig,
) -> OpResult<Option<StoreIconAsset>> {
    let Some(plugin) = find_store_plugin(id, cfg).await.map_err(OpError::from)? else {
        return Ok(None);
    };
    let root = store_root().map_err(OpError::from)?;
    let reference = plugin
        .pinned_commit
        .as_deref()
        .unwrap_or("HEAD")
        .to_string();

    let commit_matches = match (&plugin.installed_commit, &plugin.pinned_commit) {
        (Some(local), Some(pinned)) => local.eq_ignore_ascii_case(pinned),
        (_, None) => true,
        (None, Some(_)) => false,
    };
    if plugin.installed && commit_matches {
        let target = root.join(plugin.kind.directory()).join(&plugin.id);
        let local_icon = tokio::task::spawn_blocking(move || read_local_icon(&target))
            .await
            .map_err(|error| OpError::from(error.to_string()))?;
        return Ok(local_icon);
    }

    let cache = cache_path(&root, &plugin.repo_url, &reference);
    let ttl = cache_ttl(plugin.pinned_commit.is_some());
    if let Some(cached) = read_cached(&cache, ttl).await {
        return Ok(cached);
    }

    let Some((owner, repo)) = parse_github_repo(&plugin.repo_url) else {
        return Ok(None);
    };
    let Ok(client) = crate::plugin_catalog::build_store_http_client(
        REQUEST_TIMEOUT,
        "商店图标重定向次数过多",
        cfg.effective_proxy_url(),
    ) else {
        return Ok(None);
    };
    let github_mirror = cfg.effective_github_mirror();
    let mut saw_network_error = false;
    for (filename, content_type) in ICON_FILES {
        let raw_url =
            format!("https://raw.githubusercontent.com/{owner}/{repo}/{reference}/{filename}");
        let url = crate::plugin_catalog::rewrite_github_url(&raw_url, github_mirror);
        match download_icon_bounded(&client, &url).await {
            DownloadOutcome::Found(bytes) => {
                if let Some(asset) = StoreIconAsset::from_bytes(content_type, bytes) {
                    write_cached(&cache, Some(&asset)).await;
                    return Ok(Some(asset));
                }
            }
            DownloadOutcome::NotFound => {}
            DownloadOutcome::Unavailable => {
                saw_network_error = true;
            }
        }
    }

    // 仅在远端明确返回 404 且未发生网络故障时写入负缓存，避免临时波动导致图标长时间缺失。
    if !saw_network_error {
        write_cached(&cache, None).await;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn icon_validation_accepts_real_formats_and_rejects_html_error_pages() {
        assert!(is_valid_icon_bytes(
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"
        ));
        assert!(!is_valid_icon_bytes(
            "image/svg+xml",
            b"<!DOCTYPE html><html><body>404 Not Found <svg></svg></body></html>"
        ));
        assert!(is_valid_icon_bytes("image/png", b"\x89PNG\r\n\x1a\nrest"));
        assert!(!is_valid_icon_bytes("image/png", b"not-a-png"));
        assert!(is_valid_icon_bytes("image/webp", b"RIFF1234WEBPdata"));
        assert!(!is_valid_icon_bytes("image/webp", b"RIFF1234AVI data"));
    }

    #[test]
    fn local_icon_reads_by_priority_and_blocks_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let plugin_dir = temp.path().join("demo");
        fs::create_dir_all(&plugin_dir).unwrap();
        assert!(!local_icon_exists(&plugin_dir));
        assert!(read_local_icon(&plugin_dir).is_none());

        fs::write(plugin_dir.join("icon.png"), b"\x89PNG\r\n\x1a\npayload").unwrap();
        assert!(local_icon_exists(&plugin_dir));
        assert_eq!(
            read_local_icon(&plugin_dir).unwrap().content_type,
            "image/png"
        );

        fs::write(
            plugin_dir.join("icon.svg"),
            b"<svg viewBox=\"0 0 128 128\"></svg>",
        )
        .unwrap();
        assert_eq!(
            read_local_icon(&plugin_dir).unwrap().content_type,
            "image/svg+xml"
        );

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside.svg");
            fs::write(&outside, b"<svg></svg>").unwrap();
            let linked_dir = temp.path().join("linked");
            fs::create_dir_all(&linked_dir).unwrap();
            std::os::unix::fs::symlink(&outside, linked_dir.join("icon.svg")).unwrap();
            assert!(!local_icon_exists(&linked_dir));
            assert!(read_local_icon(&linked_dir).is_none());
        }
    }

    #[tokio::test]
    async fn icon_cache_persists_hits_and_negative_misses() {
        let temp = tempfile::tempdir().unwrap();
        let repo = "https://github.com/xinxiuzhu/TodayFunNN.git";
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let path = cache_path(temp.path(), repo, commit);

        assert!(!is_cached_miss(temp.path(), repo, commit, true));
        write_cached(&path, None).await;
        assert!(is_cached_miss(temp.path(), repo, commit, true));
        assert!(matches!(
            read_cached(&path, PINNED_CACHE_TTL).await,
            Some(None)
        ));

        let asset = StoreIconAsset::from_bytes(
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
        )
        .unwrap();
        write_cached(&path, Some(&asset)).await;
        assert!(!is_cached_miss(temp.path(), repo, commit, true));
        let loaded = read_cached(&path, PINNED_CACHE_TTL).await.unwrap().unwrap();
        assert_eq!(loaded.content_type, "image/svg+xml");
        assert_eq!(loaded.bytes, asset.bytes);
    }

    #[tokio::test]
    async fn svg_icon_response_sets_sandbox_csp_and_supports_etag_304() {
        let asset = StoreIconAsset::from_bytes(
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
        )
        .unwrap();
        let response = asset.response(&HeaderMap::new());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert!(
            response.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
        let etag = response.headers()[header::ETAG].clone();
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), asset.bytes.as_slice());

        let mut req_headers = HeaderMap::new();
        req_headers.insert(header::IF_NONE_MATCH, etag);
        let not_modified = asset.response(&req_headers);
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    }
}
