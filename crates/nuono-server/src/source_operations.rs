//! HTTP 管理接口与启动流程共用的源码插件商店策略及安装/更新编排。
//!
//! 本模块单向依赖底层的 `source_build` 构建原语；`source_build` 不会反过来读取任务账本或回调本模块。
pub(crate) mod git;
pub(crate) mod jobs;
pub(crate) mod readme;
pub(crate) mod update_all;
use nuono_core::{
    config::ConfigManager,
    core::{FrameworkControl, plugin_host::PluginHost},
    db::Database,
};
use nuono_tooling::source_build::SourceKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
pub(crate) use update_all::ServerUpdateAllService;

/// 源码插件操作所需的宿主依赖上下文（与具体 HTTP 请求状态解耦）。
#[derive(Clone)]
pub(crate) struct OperationContext {
    pub data: PathBuf,
    pub config: Arc<ConfigManager>,
    pub db: Database,
    pub plugin_host: Arc<PluginHost>,
    pub framework_control: FrameworkControl,
    pub bot_instances: Arc<crate::bot_instances::BotInstanceRuntimeManager>,
}

use nuono_tooling::recovery::is_valid_plugin_id;

/// 解析扩展标识：普通插件保持原 ID，平台适配器带 `adapter:` 前缀以防命名冲突。
pub(crate) fn parse_source_key(key: &str) -> Result<(SourceKind, String), String> {
    let (kind, id) = key
        .strip_prefix("adapter:")
        .map_or((SourceKind::Plugin, key), |id| (SourceKind::Adapter, id));
    if !is_valid_plugin_id(id) {
        return Err("扩展 ID 无效".into());
    }
    Ok((kind, id.into()))
}
pub(crate) fn source_key(kind: SourceKind, id: &str) -> String {
    match kind {
        SourceKind::Plugin => id.into(),
        SourceKind::Adapter => format!("adapter:{id}"),
    }
}
pub(crate) fn plugin_target(key: &str) -> Result<std::path::PathBuf, String> {
    let (kind, id) = parse_source_key(key)?;
    Ok(store_root()?.join(kind.directory()).join(id))
}

fn store_root() -> Result<std::path::PathBuf, String> {
    let directory = std::env::current_dir().map_err(|error| error.to_string())?;
    Ok(crate::find_nuono_repository_root(&directory).unwrap_or(directory))
}

/// 只允许 http(s) 与 ssh 形式的 git 仓库地址。
///
/// 拒绝以 `-` 开头的值（会被 git 解释为命令行选项）以及 `ext::`/`file://` 等
/// 可导致执行任意命令或读取本地文件的 transport。
fn is_valid_repo_url(url: &str) -> bool {
    if url.is_empty()
        || url.len() > 2048
        || url.starts_with('-')
        || url
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return false;
    }
    if let Some(address) = url.strip_prefix("git@") {
        return address
            .split_once(':')
            .is_some_and(|(host, path)| !host.is_empty() && !path.is_empty());
    }
    url::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "https" | "http" | "ssh")
            && parsed.host_str().is_some()
            && parsed.password().is_none()
            && parsed.fragment().is_none()
            && (parsed.scheme() == "ssh" || parsed.username().is_empty())
    })
}

/// 将不同协议和书写形式的 Git 仓库地址归一化为 `host[:port]/owner/repo` 标识，用于识别同一仓库。
pub(crate) fn canonical_repo_key(url: &str) -> Option<String> {
    let url = url.trim();
    if !is_valid_repo_url(url) {
        return None;
    }
    let parsed;
    let (host, port, raw_path) = if let Some(address) = url.strip_prefix("git@") {
        let (host, path) = address.split_once(':')?;
        (host, None, path)
    } else {
        parsed = url::Url::parse(url).ok()?;
        (parsed.host_str()?, parsed.port(), parsed.path())
    };
    let host = host.trim();
    let trimmed = raw_path.trim_matches('/');
    let without_git =
        if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".git") {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        };
    let path = without_git.trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(match port {
        Some(port) => format!(
            "{}:{port}/{}",
            host.to_ascii_lowercase(),
            path.to_ascii_lowercase()
        ),
        None => format!(
            "{}/{}",
            host.to_ascii_lowercase(),
            path.to_ascii_lowercase()
        ),
    })
}

/// 判断两个 Git 仓库地址是否指向同一个远端仓库（忽略协议、大小写、末尾 `/` 与 `.git` 差异）。
pub(crate) fn same_repo_identity(left: &str, right: &str) -> bool {
    canonical_repo_key(left)
        .zip(canonical_repo_key(right))
        .is_some_and(|(a, b)| a == b)
}

/// 校验安装或更新使用的仓库地址是否与商店登记仓库一致，同时禁止降级为明文 HTTP。
pub(crate) fn same_store_repo(actual: &str, store_repo: &str) -> bool {
    let actual = actual.trim();
    if actual.len() >= 7 && actual[..7].eq_ignore_ascii_case("http://") {
        return false;
    }
    same_repo_identity(actual, store_repo)
}

/// 已安装源码扩展的本地身份摘要，用于安装查重与商店目录合并。
#[derive(Debug, Clone)]
pub(crate) struct InstalledSource {
    pub kind: SourceKind,
    pub id: String,
    pub path: PathBuf,
    pub package: String,
    pub declared_id: Option<String>,
    pub origin: Option<String>,
}

/// 待安装候选扩展的身份信息，用于在下载前和克隆后校验是否与现有安装冲突。
#[derive(Debug, Default)]
pub(crate) struct InstallCandidate<'a> {
    pub kind: Option<SourceKind>,
    pub id: Option<&'a str>,
    pub repo_url: Option<&'a str>,
    pub package: Option<&'a str>,
    pub declared_id: Option<&'a str>,
}

/// 扫描本地 `plugins/` 与 `adapters/` 中全部已安装源码扩展的身份信息。
pub(crate) fn scan_installed_sources(root: &std::path::Path) -> Vec<InstalledSource> {
    let mut result = Vec::new();
    for kind in [SourceKind::Plugin, SourceKind::Adapter] {
        let Ok(entries) = std::fs::read_dir(root.join(kind.directory())) else {
            continue;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if !is_valid_plugin_id(&id) || !path.join("Cargo.toml").is_file() {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(path.join("Cargo.toml")) else {
                continue;
            };
            let Ok(manifest) = toml::from_str::<toml::Value>(&content) else {
                continue;
            };
            let Some(package) = manifest
                .get("package")
                .and_then(|pkg| pkg.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let declared_id = nuono_tooling::source_build::manifest_declared_id(&manifest);
            let origin = installed_origin(&path);
            result.push(InstalledSource {
                kind,
                id,
                path,
                package,
                declared_id,
                origin,
            });
        }
    }
    result.sort_by(|left, right| (left.kind, &left.id).cmp(&(right.kind, &right.id)));
    result
}

/// 检查待安装扩展是否与本地已安装扩展冲突（按目录 ID、Git 仓库地址、Cargo 包名和声明 ID 查重）。
pub(crate) fn find_installed_conflict(
    installed: &[InstalledSource],
    candidate: &InstallCandidate<'_>,
) -> Option<String> {
    if let (Some(kind), Some(id)) = (candidate.kind, candidate.id)
        && let Some(existing) = installed
            .iter()
            .find(|item| item.kind == kind && item.id.eq_ignore_ascii_case(id))
    {
        return Some(format!(
            "扩展目录 {}/{} 已存在；已安装的扩展请使用更新",
            existing.kind.directory(),
            existing.id
        ));
    }
    if let Some(repo_url) = candidate.repo_url
        && let Some(existing) = installed.iter().find(|item| {
            item.origin
                .as_deref()
                .is_some_and(|origin| same_repo_identity(origin, repo_url))
        })
    {
        return Some(format!(
            "同一 Git 仓库的扩展已安装（目录：{}/{}），不能重复安装；如需更新或切换版本，请直接操作已安装条目",
            existing.kind.directory(),
            existing.id
        ));
    }
    if let Some(package) = candidate.package {
        let canonical = nuono_tooling::source_build::canonical_package_name(package);
        if let Some(existing) = installed.iter().find(|item| {
            nuono_tooling::source_build::canonical_package_name(&item.package) == canonical
        }) {
            return Some(format!(
                "同包名扩展 `{package}` 已安装（目录：{}/{}），同一软件不能重复安装；如需更换来源，请先卸载已安装版本",
                existing.kind.directory(),
                existing.id
            ));
        }
    }
    if let (Some(kind), Some(declared_id)) = (candidate.kind, candidate.declared_id)
        && let Some(existing) = installed.iter().find(|item| {
            item.kind == kind
                && item
                    .declared_id
                    .as_deref()
                    .is_some_and(|existing_id| existing_id.eq_ignore_ascii_case(declared_id))
        })
    {
        return Some(format!(
            "同标识扩展 `{declared_id}` 已安装（目录：{}/{}），同一软件不能重复安装；如需更换来源，请先卸载已安装版本",
            existing.kind.directory(),
            existing.id
        ));
    }
    None
}

/// 从仓库地址推断扩展 ID，供不填写 ID 的链接安装使用。
///
/// 取地址最后一段路径，去掉 `.git` 后缀与 `nuono-plugin-` / `nuono-adapter-` 前缀，
/// 再把目录名不允许的字符替换为 `-`。推断不出合法 ID 时返回错误，由调用方提示用户显式提供。
pub(crate) fn link_install_id(repo_url: &str) -> Result<String, String> {
    let repo_url = repo_url.trim().trim_end_matches('/');
    if !is_valid_repo_url(repo_url) {
        return Err("仓库地址无效，请使用无密码的 HTTPS 或 SSH Git 地址".into());
    }
    let name = match url::Url::parse(repo_url) {
        Ok(parsed) => parsed.path_segments().and_then(|mut segments| {
            segments
                .rfind(|segment| !segment.is_empty())
                .map(str::to_string)
        }),
        // `git@host:owner/repo.git` 这类 scp 形式无法按 URL 解析，退回到末段分隔。
        Err(_) => repo_url
            .rsplit(['/', ':'])
            .find(|segment| !segment.is_empty())
            .map(str::to_string),
    }
    .ok_or("无法从仓库地址推断扩展 ID，请显式提供")?;
    let name = name.strip_suffix(".git").unwrap_or(&name);
    let name = name
        .strip_prefix("nuono-adapter-")
        .or_else(|| name.strip_prefix("nuono-plugin-"))
        .unwrap_or(name);
    let id: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let id = id
        .trim_matches(|character| matches!(character, '-' | '_'))
        .to_string();
    if !is_valid_plugin_id(&id) {
        return Err(if id.is_empty() {
            "无法从仓库地址推断扩展 ID，请显式提供".to_string()
        } else {
            format!("从仓库地址推断的扩展 ID `{id}` 无效，请显式提供")
        });
    }
    Ok(id)
}

#[derive(Debug, Serialize, Deserialize, Clone, utoipa::ToSchema)]
#[schema(as = api::plugin_store::StorePlugin)]
pub struct StorePlugin {
    #[serde(default)]
    #[schema(value_type = crate::source_schemas::SourceKindSchema)]
    pub kind: SourceKind,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub repo_url: String,
    /// 商店清单固定要安装的 git commit（40 位十六进制）。None = 清单未固定。
    pub pinned_commit: Option<String>,
    pub license: Option<String>,
    /// 对应发布版本的 ISO-8601 更新时间（如果商店索引或本地源码已知）。
    #[serde(default)]
    pub updated_at: Option<String>,
    pub installed: bool,
    pub installed_version: Option<String>,
    /// 当前安装目录 HEAD 的 commit。
    pub installed_commit: Option<String>,
    pub update_available: bool,
    #[serde(default)]
    pub running_version: Option<String>,
    #[serde(default)]
    pub running_commit: Option<String>,
    #[serde(default)]
    pub pending_restart: bool,
    /// 扩展使用的官方 SDK 层级、依赖 crate 与触达能力画像（本机源码优先，否则取索引预扫结果）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<crate::source_schemas::ExtensionSdkProfileSchema>)]
    pub sdk_profile: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = api::plugin_store::StoreCatalog)]
pub struct StoreCatalog {
    pub plugins: Vec<StorePlugin>,
    pub index_url: Option<String>,
    pub stale: bool,
    pub warning: Option<String>,
}

/// 本机已安装源码或当前运行中扩展的统一视图（含未上架商店的本地与私有仓库扩展）。
#[derive(Debug, Serialize, Clone, utoipa::ToSchema)]
#[schema(as = api::plugin_store::InstalledExtension)]
pub struct InstalledExtension {
    #[serde(default)]
    #[schema(value_type = crate::source_schemas::SourceKindSchema)]
    pub kind: SourceKind,
    /// 源码目录名（供卸载与 Git 版本接口定位扩展）。
    pub id: String,
    /// 运行时注册名称（业务插件对应 `Plugin::describe().id`，用于关联 `/plugins` 列表）。
    pub runtime_name: Option<String>,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub license: Option<String>,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub installed_commit: Option<String>,
    pub running_version: Option<String>,
    pub running_commit: Option<String>,
    pub pending_restart: bool,
    /// 扩展是否因与当前框架不兼容而被暂时跳过编译（保留源码与业务数据）。
    #[serde(default)]
    pub build_disabled: bool,
    /// 暂时跳过编译的原因说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_disabled_reason: Option<String>,
    /// 本机已安装源码的 SDK 层级、依赖 crate 与触达能力画像。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<crate::source_schemas::ExtensionSdkProfileSchema>)]
    pub sdk_profile: Option<nuono_tooling::sdk_profile::ExtensionSdkProfile>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = api::plugin_store::StoreSettingsBody)]
pub struct StoreSettingsBody {
    #[serde(default)]
    pub index_url: String,
    #[serde(default)]
    pub github_mirror: String,
    #[serde(default)]
    pub proxy_url: String,
}

/// 将商店配置转换为源码拉取与构建子进程的独立网络配置。
pub(crate) fn source_network(
    cfg: &nuono_core::config::PluginStoreConfig,
) -> nuono_tooling::source_build::SourceNetwork {
    nuono_tooling::source_build::SourceNetwork {
        github_mirror: cfg.effective_github_mirror().map(str::to_string),
        proxy_url: cfg.effective_proxy_url().map(str::to_string),
    }
}

/// 校验并保存插件商店设置补丁（交由 `ConfigManager` 持久化）。
pub(crate) async fn save_settings(
    config: &ConfigManager,
    body: StoreSettingsBody,
) -> nuono_core::error::Result<()> {
    let index_url = body.index_url.trim().to_string();
    let index_url = (!index_url.is_empty()
        && index_url != nuono_core::config::OFFICIAL_PLUGIN_STORE_INDEX_URL)
        .then_some(index_url);
    let github_mirror = body.github_mirror.trim().trim_end_matches('/').to_string();
    let github_mirror = (!github_mirror.is_empty()).then_some(github_mirror);
    let proxy_url = body.proxy_url.trim().to_string();
    let proxy_url = (!proxy_url.is_empty()).then_some(proxy_url);
    let patch = nuono_core::db::RuntimeConfigPatch {
        settings: serde_json::json!({"plugin_store": {
            "index_url": index_url,
            "github_mirror": github_mirror,
            "proxy_url": proxy_url,
        }}),
        secrets: Vec::new(),
    };
    config.update_patch(patch).await
}

impl From<crate::plugin_catalog::CatalogPlugin> for StorePlugin {
    fn from(plugin: crate::plugin_catalog::CatalogPlugin) -> Self {
        let sdk_profile = plugin.sdk_profile();
        Self {
            kind: plugin.kind,
            id: plugin.id,
            name: plugin.name,
            version: plugin.version,
            description: plugin.description,
            author: plugin.author,
            repo_url: plugin.repo,
            pinned_commit: Some(plugin.commit),
            license: plugin.license,
            updated_at: plugin.updated_at,
            installed: false,
            installed_version: None,
            installed_commit: None,
            update_available: false,
            running_version: None,
            running_commit: None,
            pending_restart: false,
            sdk_profile,
        }
    }
}

/// 合法 commit：40 位十六进制。manifest 只接受完整 SHA，避免短 SHA 歧义。
use nuono_tooling::recovery::is_valid_commit;

/// 读取插件安装目录当前的 HEAD commit。
fn installed_commit(target: &std::path::Path) -> Option<String> {
    let mut command = std::process::Command::new("git");
    git::configure_command(&mut command);
    let out = command
        .args(["-C", &target.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
    is_valid_commit(&commit).then_some(commit)
}

/// 读取已安装源码目录的 `origin` 远端地址（仅在独立 `.git` 存在且地址合法时返回）。
fn installed_origin(target: &std::path::Path) -> Option<String> {
    if !target.join(".git").exists() {
        return None;
    }
    let mut command = std::process::Command::new("git");
    git::configure_command(&mut command);
    let out = command
        .args([
            "-C",
            &target.to_string_lossy(),
            "remote",
            "get-url",
            "origin",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    is_valid_repo_url(&url).then_some(url)
}

fn append_local_store_plugins(
    root: &std::path::Path,
    plugins: &mut Vec<StorePlugin>,
) -> crate::operation_error::Result<()> {
    let directory = root.join("plugins_store");
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if !entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if !is_valid_plugin_id(&id) {
            return Err(crate::operation_error::OperationError::conflict(format!(
                "商店插件 ID 无效: {id}"
            )));
        }
        if let Some(plugin) = read_store_plugin(&entry.path(), &id)? {
            if plugins.iter().any(|existing| {
                existing.kind == plugin.kind && existing.id.eq_ignore_ascii_case(&id)
            }) {
                return Err(crate::operation_error::OperationError::conflict(format!(
                    "本地与远端商店插件 ID 冲突: {id}"
                )));
            }
            plugins.push(plugin);
        }
    }
    Ok(())
}

/// 加载远端与本地 `plugins_store/` 中的原始已发布商店条目（不按本地安装目录改写 ID）。
pub(crate) async fn published_store_plugins(
    cfg: &nuono_core::config::PluginStoreConfig,
    force: bool,
) -> crate::operation_error::Result<(Vec<StorePlugin>, bool, Option<String>)> {
    let root = store_root()?;
    let snapshot = crate::plugin_catalog::load_remote(
        &root,
        cfg.effective_index_url(),
        cfg.effective_github_mirror(),
        cfg.effective_proxy_url(),
        force,
    )
    .await?;
    let mut plugins: Vec<StorePlugin> = snapshot
        .plugins
        .into_iter()
        .map(StorePlugin::from)
        .collect();
    let stale = snapshot.stale;
    let warning = snapshot.warning;
    let plugins = tokio::task::spawn_blocking(move || {
        append_local_store_plugins(&root, &mut plugins)?;
        Ok::<_, crate::operation_error::OperationError>(plugins)
    })
    .await
    .map_err(|error| error.to_string())??;
    Ok((plugins, stale, warning))
}

/// 将本地已安装源码状态与运行中清单叠加到商店发布条目上。
///
/// 商店目录仅保留远端索引与本地 `plugins_store/` 中真正上架的条目，不把未上架的本地源码目录塞进商店。
/// 本地目录优先按 `(kind, id)` 绑定；若通过链接或自定义目录名安装了同一仓库，则按归一化仓库地址合并到对应商店卡片，
/// 避免同一软件在商店中同时出现“源码已安装”与“未安装”两条记录。
fn merge_installed_into_catalog(
    root: &std::path::Path,
    mut plugins: Vec<StorePlugin>,
    installed: &[InstalledSource],
    running: &[nuono_tooling::source_build::SourcePlugin],
    source_available: bool,
) -> Vec<StorePlugin> {
    use std::collections::HashSet;

    let published_ids: HashSet<(SourceKind, String)> = plugins
        .iter()
        .map(|plugin| (plugin.kind, plugin.id.to_ascii_lowercase()))
        .collect();
    let mut matched_dirs = HashSet::<(SourceKind, String)>::new();
    let mut bound_indices = vec![false; plugins.len()];

    // 第一轮：优先按目录 ID（忽略大小写）精确绑定，保证规范目录名始终优先对应商店卡片。
    for (index, plugin) in plugins.iter_mut().enumerate() {
        if let Some(local) = installed.iter().find(|item| {
            item.kind == plugin.kind
                && item.id.eq_ignore_ascii_case(&plugin.id)
                && !matched_dirs.contains(&(item.kind, item.id.to_ascii_lowercase()))
        }) {
            matched_dirs.insert((local.kind, local.id.to_ascii_lowercase()));
            plugin.id = local.id.clone();
            bound_indices[index] = true;
        }
    }

    // 第二轮：将尚未绑定的商店条目与同仓库的本地安装目录合并，避免同一软件在商店重复出现。
    for (index, plugin) in plugins.iter_mut().enumerate() {
        if bound_indices[index] || plugin.repo_url.is_empty() {
            continue;
        }
        if let Some(local) = installed.iter().find(|item| {
            let key = (item.kind, item.id.to_ascii_lowercase());
            item.kind == plugin.kind
                && !matched_dirs.contains(&key)
                && !published_ids.contains(&key)
                && item
                    .origin
                    .as_deref()
                    .is_some_and(|origin| same_repo_identity(origin, &plugin.repo_url))
        }) {
            matched_dirs.insert((local.kind, local.id.to_ascii_lowercase()));
            plugin.id = local.id.clone();
        }
    }

    plugins.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    for plugin in &mut plugins {
        let target = root.join(plugin.kind.directory()).join(&plugin.id);
        let compiled = running
            .iter()
            .find(|p| p.kind == plugin.kind && p.id == plugin.id);
        mark_catalog_state(plugin, &target, compiled, source_available);
    }
    plugins
}

/// 汇总本机已安装源码目录与当前运行中清单，供「已安装插件」页面管理与卸载（不访问远端商店）。
fn collect_installed_extensions(
    root: &std::path::Path,
    installed: &[InstalledSource],
    running: &[nuono_tooling::source_build::SourcePlugin],
    source_available: bool,
) -> Vec<InstalledExtension> {
    let mut items = Vec::new();
    for local in installed {
        let Some(mut item) = read_installed_extension(&local.path, local.kind, &local.id) else {
            continue;
        };
        let compiled = running
            .iter()
            .find(|p| p.kind == local.kind && p.id.eq_ignore_ascii_case(&local.id));
        mark_installed_extension_state(&mut item, &local.path, compiled, source_available);
        items.push(item);
    }

    for compiled in running {
        if items
            .iter()
            .any(|item| item.kind == compiled.kind && item.id.eq_ignore_ascii_case(&compiled.id))
        {
            continue;
        }
        let target = root.join(compiled.kind.directory()).join(&compiled.id);
        let mut item = InstalledExtension {
            kind: compiled.kind,
            id: compiled.id.clone(),
            runtime_name: compiled.runtime_name.clone(),
            name: compiled
                .runtime_name
                .clone()
                .unwrap_or_else(|| compiled.package.clone()),
            version: compiled.version.clone(),
            description: String::new(),
            author: String::new(),
            license: None,
            installed: false,
            installed_version: None,
            installed_commit: None,
            running_version: None,
            running_commit: None,
            pending_restart: false,
            build_disabled: false,
            build_disabled_reason: None,
            sdk_profile: None,
        };
        mark_installed_extension_state(&mut item, &target, Some(compiled), source_available);
        items.push(item);
    }

    items.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    items
}

/// 读取本机已安装源码与运行中扩展列表（离线可用，不依赖远端商店索引）。
pub(crate) async fn installed_extensions() -> crate::operation_error::Result<Vec<InstalledExtension>>
{
    let root = store_root()?;
    let source_available = jobs::source_root().is_ok();
    tokio::task::spawn_blocking(move || {
        let installed = scan_installed_sources(&root);
        let running = nuono_tooling::source_build::running_manifest();
        collect_installed_extensions(&root, &installed, &running, source_available)
    })
    .await
    .map_err(|error| error.to_string().into())
}

/// 合并已发布商店条目与本地安装/运行状态（不包含未上架的本地源码扩展）。
pub(crate) async fn store_catalog(
    cfg: &nuono_core::config::PluginStoreConfig,
    force: bool,
) -> crate::operation_error::Result<StoreCatalog> {
    let root = store_root()?;
    let source_available = jobs::source_root().is_ok();
    let (published, stale, warning) = published_store_plugins(cfg, force).await?;
    let plugins = tokio::task::spawn_blocking(move || {
        let installed = scan_installed_sources(&root);
        let running = nuono_tooling::source_build::running_manifest();
        merge_installed_into_catalog(&root, published, &installed, &running, source_available)
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(StoreCatalog {
        plugins,
        index_url: cfg.index_url.clone(),
        stale,
        warning,
    })
}

fn pending_restart_state(
    target: &std::path::Path,
    installed: bool,
    running: Option<&nuono_tooling::source_build::SourcePlugin>,
    source_available: bool,
) -> bool {
    // 独立导出的预编译程序已静态包含所有插件，无需依赖本地源码目录；
    // 而在源码工作区部署模式下，若运行中插件的源码目录被删除或版本不一致，则标记为需要重启。
    let active_on_disk = installed && !nuono_tooling::source_build::is_source_disabled(target);
    source_available
        && match running {
            Some(running) => {
                !active_on_disk
                    || nuono_tooling::source_build::source_identity(target)
                        .map(|source| {
                            source.source_hash != running.source_hash
                                || source.commit != running.commit
                        })
                        .unwrap_or(true)
            }
            None => active_on_disk,
        }
}

fn mark_catalog_state(
    plugin: &mut StorePlugin,
    target: &std::path::Path,
    running: Option<&nuono_tooling::source_build::SourcePlugin>,
    source_available: bool,
) {
    mark_installed(plugin, target);
    if let Some(running) = running {
        plugin.running_version = Some(running.version.clone());
        plugin.running_commit = running.commit.clone();
    }
    plugin.pending_restart =
        pending_restart_state(target, plugin.installed, running, source_available);
}

fn mark_installed_extension_state(
    item: &mut InstalledExtension,
    target: &std::path::Path,
    running: Option<&nuono_tooling::source_build::SourcePlugin>,
    source_available: bool,
) {
    item.installed = target.join("Cargo.toml").is_file();
    if item.installed {
        item.installed_commit = installed_commit(target);
        item.installed_version = read_manifest_version(target);
        item.build_disabled = nuono_tooling::source_build::is_source_disabled(target);
        item.build_disabled_reason = nuono_tooling::source_build::disabled_source_reason(target);
    }
    if let Some(running) = running {
        item.runtime_name = running.runtime_name.clone();
        item.running_version = Some(running.version.clone());
        item.running_commit = running.commit.clone();
    }
    item.pending_restart = pending_restart_state(target, item.installed, running, source_available);
}

fn read_manifest_version(target: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(target.join("Cargo.toml"))
        .ok()
        .and_then(|content| toml::from_str::<toml::Value>(&content).ok())
        .and_then(|value| {
            value
                .get("package")?
                .get("version")?
                .as_str()
                .map(str::to_string)
        })
}

fn read_installed_extension(
    path: &std::path::Path,
    kind: SourceKind,
    id: &str,
) -> Option<InstalledExtension> {
    let value: toml::Value =
        toml::from_str(&std::fs::read_to_string(path.join("Cargo.toml")).ok()?).ok()?;
    let package = value.get("package")?;
    let package_name = package.get("name")?.as_str()?;
    let version = package.get("version")?.as_str()?.to_string();
    let display_name = package
        .get("metadata")
        .and_then(|meta| meta.get("nuono"))
        .and_then(|nuono| nuono.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(package_name)
        .to_string();
    let description = package
        .get("description")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(match kind {
            SourceKind::Plugin => "本机已安装的源码插件",
            SourceKind::Adapter => "本机已安装的源码适配器",
        })
        .to_string();
    let author = package
        .get("authors")
        .and_then(toml::Value::as_array)
        .and_then(|items| items.first())
        .and_then(toml::Value::as_str)
        .map(|raw| raw.split('<').next().unwrap_or(raw).trim())
        .filter(|author| !author.is_empty())
        .unwrap_or_default()
        .to_string();
    let license = package
        .get("license")
        .and_then(toml::Value::as_str)
        .map(str::to_string);
    let sdk_profile = nuono_tooling::sdk_profile::inspect_source_dir(kind, path);
    Some(InstalledExtension {
        kind,
        id: id.to_string(),
        runtime_name: None,
        name: display_name,
        version,
        description,
        author,
        license,
        installed: false,
        installed_version: None,
        installed_commit: None,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        build_disabled: false,
        build_disabled_reason: None,
        sdk_profile,
    })
}

#[cfg(test)]
fn empty_catalog_item(id: &str) -> StorePlugin {
    StorePlugin {
        kind: SourceKind::Plugin,
        id: id.into(),
        name: id.into(),
        version: String::new(),
        description: String::new(),
        author: String::new(),
        repo_url: String::new(),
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
        sdk_profile: None,
    }
}

/// 比较两个 `major.minor.patch[-pre]` 语义化版本号（自动忽略前缀 `v` 与 `+build` 元数据）。
fn compare_semver(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    fn parse(raw: &str) -> Option<([u64; 3], Option<&str>)> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let without_build = trimmed.split('+').next()?;
        let (core, pre) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(([major, minor, patch], pre))
    }

    let (l_core, l_pre) = parse(left)?;
    let (r_core, r_pre) = parse(right)?;
    match l_core.cmp(&r_core) {
        std::cmp::Ordering::Equal => match (l_pre, r_pre) {
            (None, None) => Some(std::cmp::Ordering::Equal),
            (None, Some(_)) => Some(std::cmp::Ordering::Greater),
            (Some(_), None) => Some(std::cmp::Ordering::Less),
            (Some(a), Some(b)) => Some(a.cmp(b)),
        },
        other => Some(other),
    }
}

/// 通过本地 Git 历史同步查询 `local` 相对 `remote` 的领先/落后提交数。
fn ahead_behind_sync(
    target: &std::path::Path,
    local: &str,
    remote: &str,
) -> Option<(usize, usize)> {
    let output = nuono_tooling::git::run_with_network(
        target,
        &[
            "rev-list".into(),
            "--left-right".into(),
            "--count".into(),
            format!("{local}...{remote}"),
        ],
        std::time::Duration::from_secs(5),
        &nuono_tooling::source_build::SourceNetwork::default(),
    )
    .ok()?;
    let mut parts = output.split_whitespace();
    let ahead = parts.next()?.parse::<usize>().ok()?;
    let behind = parts.next()?.parse::<usize>().ok()?;
    Some((ahead, behind))
}

/// 判断已安装扩展相对商店固定版本是否真的存在可前向更新的新版本，避免把领先于商店的本地版本误判为「可更新」。
fn has_store_update(
    target: &std::path::Path,
    installed_commit: Option<&str>,
    pinned_commit: Option<&str>,
    installed_version: Option<&str>,
    store_version: &str,
) -> bool {
    let (Some(actual), Some(expected)) = (installed_commit, pinned_commit) else {
        return false;
    };
    if actual.eq_ignore_ascii_case(expected) {
        return false;
    }
    if let Some((ahead, behind)) = ahead_behind_sync(target, actual, expected) {
        if ahead == 0 && behind > 0 {
            return true;
        }
        if behind == 0 {
            return false;
        }
        // 分叉提交时按语义化版本号判断是否严格落后，避免误导回退。
        return installed_version
            .and_then(|local_ver| compare_semver(local_ver, store_version))
            .is_some_and(|ord| ord == std::cmp::Ordering::Less);
    }
    // 商店新提交尚未拉取到本地时，若本地版本号高于或等于商店版本号则不提示更新，避免版本号倒退。
    match installed_version.and_then(|local_ver| compare_semver(local_ver, store_version)) {
        Some(std::cmp::Ordering::Greater) => false,
        Some(std::cmp::Ordering::Less) => true,
        Some(std::cmp::Ordering::Equal) | None => true,
    }
}

fn mark_installed(plugin: &mut StorePlugin, target: &std::path::Path) {
    plugin.installed = target.join("Cargo.toml").is_file();
    if !plugin.installed {
        return;
    }
    plugin.installed_commit = installed_commit(target);
    plugin.installed_version = read_manifest_version(target);
    plugin.update_available = has_store_update(
        target,
        plugin.installed_commit.as_deref(),
        plugin.pinned_commit.as_deref(),
        plugin.installed_version.as_deref(),
        &plugin.version,
    );
    if plugin.updated_at.is_none() && !plugin.update_available {
        plugin.updated_at = readme::local_commit_time(target);
    }
    if let Some(local_profile) = nuono_tooling::sdk_profile::inspect_source_dir(plugin.kind, target)
    {
        plugin.sdk_profile = Some(local_profile);
    }
}

fn read_store_plugin(dir: &std::path::Path, id: &str) -> Result<Option<StorePlugin>, String> {
    let json_file = dir.join("plugin.json");
    let toml_file = dir.join("plugin.toml");
    let p: Value = if json_file.is_file() {
        serde_json::from_str(&std::fs::read_to_string(json_file).map_err(|e| e.to_string())?)
            .map_err(|e| format!("插件 {id} 的 JSON 清单无效: {e}"))?
    } else if toml_file.is_file() {
        let value: toml::Value =
            toml::from_str(&std::fs::read_to_string(toml_file).map_err(|e| e.to_string())?)
                .map_err(|e| format!("插件 {id} 的 TOML 清单无效: {e}"))?;
        serde_json::to_value(value).map_err(|e| e.to_string())?
    } else {
        return Ok(None);
    };
    let p = p.get("plugin").unwrap_or(&p);
    if p.get("id").is_some_and(|value| value.as_str() != Some(id)) {
        return Err(format!("插件清单 ID 与目录不一致: {id}"));
    }
    let text = |key: &str| p.get(key).and_then(Value::as_str).map(str::to_string);
    let repo_url = text("repo").ok_or_else(|| format!("插件 {id} 清单缺少 repo"))?;
    if !is_valid_repo_url(&repo_url) {
        return Err(format!("插件 {id} 清单 repo 无效"));
    }
    let commit = text("commit");
    if commit
        .as_deref()
        .is_some_and(|value| !is_valid_commit(value))
    {
        return Err(format!("插件 {id} 清单需要完整的 40 位 commit"));
    }
    Ok(Some(StorePlugin {
        kind: p
            .get("kind")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| "扩展 kind 无效")?
            .unwrap_or_default(),
        id: id.to_string(),
        name: text("name").unwrap_or_else(|| id.to_string()),
        version: text("version").unwrap_or_else(|| "0.1.0".into()),
        description: text("description").unwrap_or_default(),
        author: text("author").unwrap_or_else(|| "unknown".into()),
        repo_url,
        pinned_commit: commit,
        license: text("license"),
        updated_at: text("updated_at"),
        installed: false,
        installed_version: None,
        installed_commit: None,
        update_available: false,
        running_version: None,
        running_commit: None,
        pending_restart: false,
        sdk_profile: None,
    }))
}

fn select_repo(body_repo: Option<&str>, plugin: Option<&StorePlugin>) -> Result<String, String> {
    match (body_repo, plugin) {
        (Some(requested), Some(plugin)) if !same_store_repo(requested, &plugin.repo_url) => {
            Err("商店安装不允许覆盖清单中的仓库地址".into())
        }
        (_, Some(plugin)) => Ok(plugin.repo_url.clone()),
        (Some(requested), None) => Ok(requested.to_string()),
        (None, None) => Err("插件未在商店中找到，请提供 repo_url".into()),
    }
}

#[cfg(test)]
async fn git_command(args: Vec<String>) -> Result<std::process::Output, String> {
    tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        git::configure_command(&mut command);
        command
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
async fn git_at(target: &std::path::Path, args: &[&str]) -> Result<std::process::Output, String> {
    let mut arguments = vec!["-C".into(), target.to_string_lossy().into_owned()];
    arguments.extend(args.iter().map(|value| value.to_string()));
    git_command(arguments).await
}

#[cfg(test)]
fn successful_git(result: Result<std::process::Output, String>) -> Result<String, String> {
    let output = result?;
    if !output.status.success() {
        return Err(nuono_core::telemetry::sanitize_file_line(
            String::from_utf8_lossy(&output.stderr).trim(),
        )
        .0);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
async fn checkout_and_build<F, Fut>(
    target: &std::path::Path,
    commit: &str,
    build: F,
) -> Result<(), String>
where
    F: FnOnce(std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let previous = successful_git(git_at(target, &["rev-parse", "HEAD"]).await)?
        .trim()
        .to_string();
    if !is_valid_commit(&previous) {
        return Err("当前插件 HEAD 无效".into());
    }
    successful_git(
        git_at(
            target,
            &["checkout", "--detach", &commit.to_ascii_lowercase()],
        )
        .await,
    )?;
    let actual = successful_git(git_at(target, &["rev-parse", "HEAD"]).await);
    let result = match actual {
        Ok(actual) if actual.trim().eq_ignore_ascii_case(commit) => {
            build(target.to_path_buf()).await
        }
        _ => Err("更新后 HEAD 与固定 commit 不一致".into()),
    };
    if let Err(error) = result {
        return match successful_git(git_at(target, &["checkout", "--detach", &previous]).await) {
            Ok(_) => Err(format!("{error}；已恢复旧源码版本")),
            Err(rollback) => Err(format!("{error}；恢复旧源码失败: {rollback}")),
        };
    }
    if let Err(error) = std::fs::write(target.join(".nuono-pin"), format!("{commit}\n")) {
        tracing::warn!(%error, "写入 .nuono-pin 失败");
    }
    Ok(())
}

/// 按扩展标识在商店目录中查找对应条目（含已按仓库合并到商店卡片的本地安装）。
async fn find_store_plugin(
    id: &str,
    cfg: &nuono_core::config::PluginStoreConfig,
) -> Result<Option<StorePlugin>, String> {
    let (kind, id) = parse_source_key(id)?;
    Ok(store_catalog(cfg, false)
        .await?
        .plugins
        .into_iter()
        .find(|plugin| plugin.kind == kind && plugin.id == id))
}

/// 在原始已发布商店目录中查找对应条目：先按 `(kind, id)` 精确匹配，若提供了仓库地址则回退按归一化仓库地址匹配。
pub(crate) async fn find_published_store_plugin(
    kind: SourceKind,
    id: &str,
    repo_url: Option<&str>,
    cfg: &nuono_core::config::PluginStoreConfig,
) -> Result<Option<StorePlugin>, String> {
    let (plugins, _, _) = published_store_plugins(cfg, false)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(found) = plugins
        .iter()
        .find(|plugin| plugin.kind == kind && plugin.id.eq_ignore_ascii_case(id))
    {
        return Ok(Some(found.clone()));
    }
    if let Some(repo_url) = repo_url {
        return Ok(plugins
            .into_iter()
            .find(|plugin| plugin.kind == kind && same_repo_identity(&plugin.repo_url, repo_url)));
    }
    Ok(None)
}

/// 尽力在已发布商店目录中按归一化仓库地址反查规范条目（目录不可用时不阻断离线/私有仓库链接安装）。
pub(crate) async fn find_published_store_plugin_by_repo(
    repo_url: &str,
    cfg: &nuono_core::config::PluginStoreConfig,
) -> Option<StorePlugin> {
    let (plugins, _, _) = published_store_plugins(cfg, false).await.ok()?;
    plugins
        .into_iter()
        .find(|plugin| same_repo_identity(&plugin.repo_url, repo_url))
}

/// 提取近期需要管理员关注的源码插件操作异常摘要（刻意省略冗长的编译器原始输出）。
pub(crate) fn health_attention(
    data: &std::path::Path,
) -> Result<Vec<(String, String, String)>, String> {
    jobs::health_attention(data)
}

/// 服务启动时主动核对历史插件/框架任务记录，自动归档已被新版本覆盖的过期失败告警。
pub(crate) async fn reconcile_on_startup(state: &OperationContext) {
    jobs::reconcile_on_startup(state).await;
}

/// 在源码启动器调用 Cargo 编译前执行，回滚或清理上次中断遗留的半截插件源码变更。
pub(crate) fn recover_before_build(root: &std::path::Path) -> Result<(), String> {
    nuono_tooling::recovery::recover_before_build(root)
}

#[cfg(test)]
mod tests {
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
        mark_catalog_state(&mut plugin, &target, Some(&running), false);
        assert!(!plugin.installed);
        assert_eq!(plugin.running_version.as_deref(), Some("1.2.3"));
        assert_eq!(plugin.running_commit.as_deref(), Some("compiled-commit"));
        assert!(!plugin.pending_restart);

        mark_catalog_state(&mut plugin, &target, Some(&running), true);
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
        mark_catalog_state(&mut plugin, &target, Some(&running), true);
        assert!(!plugin.pending_restart);

        std::fs::write(&source, "pub const VALUE: u8 = 2;\n").unwrap();
        mark_catalog_state(&mut plugin, &target, Some(&running), true);
        assert!(
            plugin.pending_restart,
            "same-version source edits must be detected"
        );
        mark_catalog_state(&mut plugin, &target, Some(&running), false);
        assert!(
            !plugin.pending_restart,
            "exported programs cannot apply local source edits"
        );

        mark_catalog_state(&mut plugin, &target, None, true);
        assert!(
            plugin.pending_restart,
            "new source plugins need to be loaded"
        );
        mark_catalog_state(&mut plugin, &target, None, false);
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

        let merged =
            merge_installed_into_catalog(root.path(), vec![published], &installed, &[], true);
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
        let root =
            std::env::temp_dir().join(format!("nuono-local-catalog-{}", uuid::Uuid::new_v4()));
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
        let root =
            std::env::temp_dir().join(format!("nuono-store-update-{}", uuid::Uuid::new_v4()));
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
}
