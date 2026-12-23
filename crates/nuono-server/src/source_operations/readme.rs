//! 插件商店扩展 README 说明文档与更新时间读取（优先本地源码，未安装时代理拉取远端并落盘缓存）。
use super::{find_store_plugin, git, store_root};
use crate::operation_error::{OperationError as OpError, Result as OpResult};
use crate::plugin_catalog::validate_https_url;
use nuono_runtime::config::PluginStoreConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

const MAX_README_BYTES: usize = 512 * 1024;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(6);
const PINNED_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const FLOATING_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const README_CANDIDATES: &[&str] = &["README.md", "readme.md", "README.MD", "Readme.md"];

#[derive(Debug, Serialize, Deserialize, Clone, utoipa::ToSchema)]
#[schema(as = api::plugin_store::StorePluginReadme)]
pub struct StorePluginReadme {
    pub content: String,
    /// Markdown 相对图片路径的解析基准地址（如 GitHub raw 根目录）。
    pub raw_base_url: Option<String>,
    /// Markdown 相对文档链接的解析基准地址（如 GitHub blob 根目录）。
    pub web_base_url: Option<String>,
    /// 对应发布版本的 ISO-8601 更新时间（如果可得）。
    pub updated_at: Option<String>,
    /// 来源：`local`（本机源码）、`cache`（本地缓存）或 `remote`（远端仓库）。
    pub source: String,
    /// 扩展使用的官方 SDK 层级、依赖 crate 与触达能力画像。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<crate::source_schemas::ExtensionSdkProfileSchema>)]
    pub sdk_profile: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedReadme {
    content: String,
    updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sdk_profile: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
}

/// 提取公开 GitHub 仓库的 `(owner, repo)`，仅接受合法 HTTPS 地址。
pub(crate) fn parse_github_repo(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim().trim_end_matches('/');
    validate_https_url(trimmed).ok()?;
    let parsed = url::Url::parse(trimmed).ok()?;
    if !parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
    {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.len() != 2 {
        return None;
    }
    let owner = segments[0];
    let repo = segments[1].strip_suffix(".git").unwrap_or(segments[1]);
    if owner.is_empty()
        || repo.is_empty()
        || owner.len() > 80
        || repo.len() > 120
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || matches!(repo, "." | "..")
    {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn cache_path(root: &Path, repo_url: &str, reference: &str) -> PathBuf {
    let key = hex::encode(Sha256::digest(
        format!("{repo_url}\n{reference}").as_bytes(),
    ));
    root.join("target")
        .join("nuono-plugin-store")
        .join("readmes")
        .join(format!("{key}.json"))
}

fn safe_relative_readme_path(target: &Path, raw: &str) -> Option<PathBuf> {
    let candidate = Path::new(raw.trim());
    if candidate.as_os_str().is_empty() || candidate.is_absolute() {
        return None;
    }
    if candidate
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let resolved = target.join(candidate);
    let canonical_root = std::fs::canonicalize(target).ok()?;
    let canonical_file = std::fs::canonicalize(&resolved).ok()?;
    canonical_file
        .starts_with(&canonical_root)
        .then_some(canonical_file)
}

fn read_local_readme(target: &Path) -> Option<String> {
    let declared = std::fs::read_to_string(target.join("Cargo.toml"))
        .ok()
        .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("package")?
                .get("readme")?
                .as_str()
                .map(str::to_string)
        });
    let mut candidates = Vec::new();
    if let Some(path) = declared.as_deref()
        && let Some(resolved) = safe_relative_readme_path(target, path)
    {
        candidates.push(resolved);
    }
    for name in README_CANDIDATES {
        if let Some(resolved) = safe_relative_readme_path(target, name) {
            candidates.push(resolved);
        }
    }
    for path in candidates {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > MAX_README_BYTES as u64 {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            return Some(text);
        }
    }
    None
}

/// 读取本地 Git 仓库 HEAD 的 ISO-8601 提交时间。
pub(crate) fn local_commit_time(target: &Path) -> Option<String> {
    if !target.join(".git").exists() {
        return None;
    }
    let mut command = std::process::Command::new("git");
    git::configure_command(&mut command);
    let output = command
        .args([
            "-C",
            &target.to_string_lossy(),
            "show",
            "-s",
            "--format=%cI",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let timestamp = String::from_utf8_lossy(&output.stdout).trim().to_string();
    chrono::DateTime::parse_from_rfc3339(&timestamp)
        .ok()
        .map(|_| timestamp)
}

fn build_https_client(
    timeout: Duration,
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, String> {
    crate::plugin_catalog::build_store_http_client(timeout, "README 重定向次数过多", proxy_url)
}

async fn download_text_bounded(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "text/plain, text/markdown")
        .send()
        .await
        .map_err(|error| format!("获取远端文件失败: {error}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    response = response
        .error_for_status()
        .map_err(|error| format!("获取远端文件失败: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("远端文件体积超过 {} KiB 限制", max_bytes / 1024));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("读取远端文件响应失败: {error}"))?
    {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return Err(format!("远端文件体积超过 {} KiB 限制", max_bytes / 1024));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn merge_remote_sdk_profile(
    catalog: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
    manifest: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
) -> Option<nuono_tooling::sdk_profile::ExtensionSdkProfile> {
    match (catalog, manifest) {
        (Some(mut catalog), Some(manifest)) => {
            // 远端固定提交的 `Cargo.toml` 属于客观依赖事实，用于校验并覆盖层级与 SDK crate 列表；
            // 若索引附带预扫能力集合则保留并合并 manifest 识别出的特性（如 `mcp`）。
            catalog.sdk_tier = manifest.sdk_tier;
            if !manifest.sdk_crates.is_empty() {
                catalog.sdk_crates = manifest.sdk_crates;
            }
            for cap in manifest.capabilities {
                if !catalog.capabilities.contains(&cap) {
                    catalog.capabilities.push(cap);
                }
            }
            Some(catalog)
        }
        (Some(catalog), None) => Some(catalog),
        (None, Some(manifest)) => Some(manifest),
        (None, None) => None,
    }
}

async fn fetch_remote_manifest_profile(
    client: &reqwest::Client,
    kind: nuono_tooling::source_build::SourceKind,
    owner: &str,
    repo: &str,
    reference: &str,
    github_mirror: Option<&str>,
) -> Option<nuono_tooling::sdk_profile::ExtensionSdkProfile> {
    let raw_url =
        format!("https://raw.githubusercontent.com/{owner}/{repo}/{reference}/Cargo.toml");
    let url = crate::plugin_catalog::rewrite_github_url(&raw_url, github_mirror);
    let raw_toml = download_text_bounded(client, &url, MAX_MANIFEST_BYTES)
        .await
        .ok()
        .flatten()?;
    nuono_tooling::sdk_profile::inspect_manifest_toml(
        kind,
        &raw_toml,
        nuono_tooling::sdk_profile::SdkProfileSource::RemoteManifest,
    )
}

async fn fetch_github_commit_time(
    owner: &str,
    repo: &str,
    commit: &str,
    proxy_url: Option<&str>,
) -> Option<String> {
    let client = build_https_client(METADATA_TIMEOUT, proxy_url).ok()?;
    let url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{commit}");
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: serde_json::Value = response.json().await.ok()?;
    let raw = body["commit"]["committer"]["date"]
        .as_str()
        .or_else(|| body["commit"]["author"]["date"].as_str())?
        .trim();
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|_| raw.to_string())
}

async fn read_cached(path: &Path, ttl: Duration) -> Option<CachedReadme> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if metadata.len() > (MAX_README_BYTES + 4096) as u64 {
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
    serde_json::from_slice(&raw).ok()
}

async fn write_cached(path: &Path, cached: &CachedReadme) {
    let Some(dir) = path.parent() else {
        return;
    };
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cached) else {
        return;
    };
    let tmp = dir.join(format!("readme-{}.tmp", uuid::Uuid::new_v4()));
    if tokio::fs::write(&tmp, bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, path).await;
    } else {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}

/// 加载商店扩展的 README 说明与更新时间。
pub(crate) async fn load_readme(id: &str, cfg: &PluginStoreConfig) -> OpResult<StorePluginReadme> {
    let Some(plugin) = find_store_plugin(id, cfg).await.map_err(OpError::from)? else {
        return Err(OpError::missing("未在插件商店中找到该扩展"));
    };
    let root = store_root().map_err(OpError::from)?;
    let reference = plugin
        .pinned_commit
        .as_deref()
        .unwrap_or("HEAD")
        .to_string();
    let github = parse_github_repo(&plugin.repo_url);
    let github_mirror = cfg.effective_github_mirror();
    let proxy_url = cfg.effective_proxy_url();
    let raw_base_url = github.as_ref().map(|(owner, repo)| {
        let raw = format!("https://raw.githubusercontent.com/{owner}/{repo}/{reference}/");
        crate::plugin_catalog::rewrite_github_url(&raw, github_mirror)
    });
    let web_base_url = github
        .as_ref()
        .map(|(owner, repo)| format!("https://github.com/{owner}/{repo}/blob/{reference}/"));

    // 若本地已安装且源码提交与商店版本一致（或商店未固定提交），优先直接读取本地 README，响应最快且离线可用。
    let commit_matches = match (&plugin.installed_commit, &plugin.pinned_commit) {
        (Some(local), Some(pinned)) => local.eq_ignore_ascii_case(pinned),
        (_, None) => true,
        (None, Some(_)) => false,
    };
    if plugin.installed && commit_matches {
        let target = root.join(plugin.kind.directory()).join(&plugin.id);
        let kind = plugin.kind;
        let known_updated = plugin.updated_at.clone();
        let fallback_profile = plugin.sdk_profile.clone();
        let local_result = tokio::task::spawn_blocking(move || {
            let content = read_local_readme(&target);
            let updated_at = known_updated.or_else(|| local_commit_time(&target));
            let sdk_profile =
                nuono_tooling::sdk_profile::inspect_source_dir(kind, &target).or(fallback_profile);
            (content, updated_at, sdk_profile)
        })
        .await
        .map_err(|error| OpError::from(error.to_string()))?;
        if let (Some(content), updated_at, sdk_profile) = local_result {
            return Ok(StorePluginReadme {
                content,
                raw_base_url,
                web_base_url,
                updated_at,
                source: "local".into(),
                sdk_profile,
            });
        }
    }

    let cache = cache_path(&root, &plugin.repo_url, &reference);
    let ttl = if plugin.pinned_commit.is_some() {
        PINNED_CACHE_TTL
    } else {
        FLOATING_CACHE_TTL
    };
    if let Some(mut cached) = read_cached(&cache, ttl).await {
        if cached.sdk_profile.is_none()
            && let Some((owner, repo)) = github.as_ref()
            && let Ok(client) = build_https_client(METADATA_TIMEOUT, proxy_url)
            && let Some(manifest_profile) = fetch_remote_manifest_profile(
                &client,
                plugin.kind,
                owner,
                repo,
                &reference,
                github_mirror,
            )
            .await
        {
            cached.sdk_profile = Some(manifest_profile);
            write_cached(&cache, &cached).await;
        }
        return Ok(StorePluginReadme {
            content: cached.content,
            raw_base_url,
            web_base_url,
            updated_at: plugin.updated_at.or(cached.updated_at),
            source: "cache".into(),
            sdk_profile: merge_remote_sdk_profile(plugin.sdk_profile, cached.sdk_profile),
        });
    }

    let Some((owner, repo)) = github else {
        return Ok(StorePluginReadme {
            content: String::new(),
            raw_base_url,
            web_base_url,
            updated_at: plugin.updated_at,
            source: "remote".into(),
            sdk_profile: plugin.sdk_profile,
        });
    };

    let client = build_https_client(REQUEST_TIMEOUT, proxy_url).map_err(OpError::from)?;
    let mut fetched = None;
    for filename in ["README.md", "readme.md"] {
        let raw_url =
            format!("https://raw.githubusercontent.com/{owner}/{repo}/{reference}/{filename}");
        let url = crate::plugin_catalog::rewrite_github_url(&raw_url, github_mirror);
        if let Some(text) = download_text_bounded(&client, &url, MAX_README_BYTES)
            .await
            .map_err(OpError::upstream)?
        {
            fetched = Some(text);
            break;
        }
    }
    let manifest_profile = fetch_remote_manifest_profile(
        &client,
        plugin.kind,
        &owner,
        &repo,
        &reference,
        github_mirror,
    )
    .await;
    let updated_at = match plugin.updated_at {
        Some(time) => Some(time),
        None if plugin.pinned_commit.is_some() => {
            fetch_github_commit_time(&owner, &repo, &reference, proxy_url).await
        }
        None => None,
    };
    let content = fetched.unwrap_or_default();
    write_cached(
        &cache,
        &CachedReadme {
            content: content.clone(),
            updated_at: updated_at.clone(),
            sdk_profile: manifest_profile.clone(),
        },
    )
    .await;

    Ok(StorePluginReadme {
        content,
        raw_base_url,
        web_base_url,
        updated_at,
        source: "remote".into(),
        sdk_profile: merge_remote_sdk_profile(plugin.sdk_profile, manifest_profile),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_github_repo_accepts_https_variants_and_rejects_other_hosts() {
        assert_eq!(
            parse_github_repo("https://github.com/MoonShadow1976/nuono-plugin-memes-api.git"),
            Some(("MoonShadow1976".into(), "nuono-plugin-memes-api".into()))
        );
        assert_eq!(
            parse_github_repo("https://github.com/xinxiuzhu/LinkShowNN/"),
            Some(("xinxiuzhu".into(), "LinkShowNN".into()))
        );
        assert_eq!(
            parse_github_repo("http://github.com/xinxiuzhu/LinkShowNN"),
            None
        );
        assert_eq!(
            parse_github_repo("https://gitlab.com/xinxiuzhu/LinkShowNN.git"),
            None
        );
        assert_eq!(
            parse_github_repo("https://github.com/xinxiuzhu/LinkShowNN/tree/main"),
            None
        );
    }

    #[test]
    fn local_readme_reads_declared_or_default_and_blocks_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("secret.md");
        std::fs::write(&outer, "do not leak").unwrap();
        let plugin_dir = temp.path().join("plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nreadme = \"../secret.md\"\n",
        )
        .unwrap();
        assert_eq!(read_local_readme(&plugin_dir), None);

        std::fs::write(plugin_dir.join("README.md"), "# Demo Plugin\n\nHello").unwrap();
        assert_eq!(
            read_local_readme(&plugin_dir).as_deref(),
            Some("# Demo Plugin\n\nHello")
        );
    }
}
