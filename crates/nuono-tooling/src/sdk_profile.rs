//! 源码扩展的 SDK 层级、依赖 crate 与触达能力静态分析。
//!
//! 本模块不编译或执行插件代码，仅从 `Cargo.toml` 与 `src/` 源码提取客观的接口使用画像，
//! 供插件商店详情审阅、本机已安装扩展展示及商店索引构建脚本复用。
use crate::source_build::SourceKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

const MAX_SOURCE_FILES: usize = 512;
const MAX_SOURCE_FILE_BYTES: u64 = 512 * 1024;
const MAX_TOTAL_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// 识别为官方 SDK 或宿主接口层的 crate 名称集合（按展示优先级排序）。
const OFFICIAL_SDK_CRATES: &[&str] = &[
    "nuono-plugin",
    "nuono-plugin-orm",
    "nuono-canvas",
    "nuono-host-ext",
    "nuono-adapter",
    "nuono-ai",
    "nuono-rag",
    "nuono-domain",
    "nuono-app",
];

/// 允许出现在索引或画像中的规范能力标识白名单。
pub const KNOWN_CAPABILITIES: &[&str] = &[
    // L3 宿主扩展能力
    "service_entitlement",
    "capabilities_provider",
    "account_merge",
    "database_management",
    "storage_manifest",
    "framework_control",
    "service_role",
    // L2 专项业务能力
    "database",
    "web_pages",
    "web_routes",
    "ai_tools",
    "auto_listen",
    "secrets",
    "schedule",
    "subscriptions",
    "http",
    "browser",
    "mcp",
    // 代码安全提示
    "unsafe_code",
];

/// 扩展所属的 SDK 层级分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkTier {
    /// 普通业务插件（仅依赖 `nuono-plugin` L1/L2）。
    Standard,
    /// 宿主级扩展（依赖 `nuono-host-ext` L3 扩展切点）。
    HostExt,
    /// 平台协议适配器（依赖 `nuono-adapter` 或类型为 `adapter`）。
    Adapter,
}

/// SDK 画像的数据来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkProfileSource {
    /// 基于本机已安装源码目录的 `Cargo.toml` 与 `src/` 完整分析。
    LocalSource,
    /// 来自商店目录索引预扫描字段。
    Catalog,
    /// 基于远端固定提交的 `Cargo.toml` 依赖解析。
    RemoteManifest,
}

/// 源码扩展的 SDK 与触达能力画像。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionSdkProfile {
    pub sdk_tier: SdkTier,
    #[serde(default)]
    pub sdk_crates: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub source: SdkProfileSource,
}

/// 校验能力标识是否属于框架定义的受控枚举集合。
#[must_use]
pub fn is_known_capability(code: &str) -> bool {
    KNOWN_CAPABILITIES.contains(&code)
}

/// 校验 SDK crate 名称是否合法（ASCII 字母、数字、`-`、`_`，长度不超过 80）。
#[must_use]
pub fn is_valid_sdk_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// 仅根据 `Cargo.toml` 原文解析 SDK 层级、官方 SDK crate 列表与显式开启的敏感特性（如 `mcp`）。
#[must_use]
pub fn inspect_manifest_toml(
    kind: SourceKind,
    raw_toml: &str,
    source: SdkProfileSource,
) -> Option<ExtensionSdkProfile> {
    let manifest: toml::Value = toml::from_str(raw_toml).ok()?;
    let mut deps = BTreeSet::new();
    let mut capabilities = BTreeSet::new();

    collect_dependency_tables(&manifest, &mut deps, &mut capabilities);

    let sdk_crates: Vec<String> = OFFICIAL_SDK_CRATES
        .iter()
        .filter(|crate_name| deps.contains(**crate_name))
        .map(|crate_name| (*crate_name).to_string())
        .collect();

    let sdk_tier = if kind == SourceKind::Adapter || deps.contains("nuono-adapter") {
        SdkTier::Adapter
    } else if deps.contains("nuono-host-ext") {
        SdkTier::HostExt
    } else {
        SdkTier::Standard
    };

    Some(ExtensionSdkProfile {
        sdk_tier,
        sdk_crates,
        capabilities: ordered_capabilities(&capabilities),
        source,
    })
}

/// 分析本机已安装源码目录的 `Cargo.toml` 与 `src/**/*.rs`，产出完整 SDK 与触达能力画像。
#[must_use]
pub fn inspect_source_dir(kind: SourceKind, dir: &Path) -> Option<ExtensionSdkProfile> {
    let raw_toml = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let mut profile = inspect_manifest_toml(kind, &raw_toml, SdkProfileSource::LocalSource)?;
    let has_host_ext = profile
        .sdk_crates
        .iter()
        .any(|name| name == "nuono-host-ext");

    let mut caps: BTreeSet<String> = profile.capabilities.into_iter().collect();
    let src_dir = dir.join("src");
    if src_dir.is_dir() {
        let mut files_scanned = 0usize;
        let mut bytes_scanned = 0usize;
        scan_rust_dir(
            &src_dir,
            has_host_ext,
            &mut files_scanned,
            &mut bytes_scanned,
            &mut caps,
        );
    }

    profile.capabilities = ordered_capabilities(&caps);
    Some(profile)
}

fn ordered_capabilities(set: &BTreeSet<String>) -> Vec<String> {
    KNOWN_CAPABILITIES
        .iter()
        .filter(|code| set.contains(**code))
        .map(|code| (*code).to_string())
        .collect()
}

fn collect_dependency_tables(
    manifest: &toml::Value,
    deps: &mut BTreeSet<String>,
    capabilities: &mut BTreeSet<String>,
) {
    if let Some(table) = manifest.get("dependencies").and_then(toml::Value::as_table) {
        record_dependencies(table, deps, capabilities);
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target_cfg in targets.values() {
            if let Some(table) = target_cfg
                .get("dependencies")
                .and_then(toml::Value::as_table)
            {
                record_dependencies(table, deps, capabilities);
            }
        }
    }
}

fn record_dependencies(
    table: &toml::map::Map<String, toml::Value>,
    deps: &mut BTreeSet<String>,
    capabilities: &mut BTreeSet<String>,
) {
    for (key, value) in table {
        let package_name = value
            .as_table()
            .and_then(|dep| dep.get("package"))
            .and_then(toml::Value::as_str)
            .unwrap_or(key.as_str());
        deps.insert(package_name.to_string());

        if package_name == "nuono-plugin-orm" {
            capabilities.insert("database".to_string());
        }

        if package_name == "nuono-plugin"
            && let Some(features) = value
                .as_table()
                .and_then(|dep| dep.get("features"))
                .and_then(toml::Value::as_array)
        {
            if features
                .iter()
                .any(|feature| feature.as_str() == Some("mcp"))
            {
                capabilities.insert("mcp".to_string());
            }
            if features
                .iter()
                .any(|feature| feature.as_str() == Some("obscura"))
            {
                capabilities.insert("browser".to_string());
            }
        }
    }
}

fn scan_rust_dir(
    dir: &Path,
    has_host_ext: bool,
    files_scanned: &mut usize,
    bytes_scanned: &mut usize,
    caps: &mut BTreeSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();

    for path in paths {
        if *files_scanned >= MAX_SOURCE_FILES || *bytes_scanned >= MAX_TOTAL_SOURCE_BYTES {
            return;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if metadata.is_dir() {
            if matches!(file_name, "tests" | "benches" | "examples" | "target") {
                continue;
            }
            scan_rust_dir(&path, has_host_ext, files_scanned, bytes_scanned, caps);
            continue;
        }
        if !metadata.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        if file_name == "tests.rs"
            || file_name.ends_with("_tests.rs")
            || file_name.ends_with("_test.rs")
        {
            continue;
        }
        if metadata.len() > MAX_SOURCE_FILE_BYTES {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        *files_scanned += 1;
        *bytes_scanned = bytes_scanned.saturating_add(content.len());
        let cleaned = strip_comments_strings_and_cfg_tests(&content);
        detect_capabilities_in_code(&cleaned, has_host_ext, caps);
    }
}

/// 去除 Rust 源码中的注释、字符串/字符字面量与 `#[cfg(test)]` 测试模块，避免误报。
fn strip_comments_strings_and_cfg_tests(source: &str) -> String {
    let stripped = strip_comments_and_strings(source);
    remove_cfg_test_items(&stripped)
}

fn strip_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        // 单行注释 `// ...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            if i < len {
                out.push('\n');
                i += 1;
            }
            continue;
        }
        // 可嵌套块注释 `/* ... */`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // 原始字符串 `r"..."`、`r#"..."#`、`br#"..."#`、`cr#"..."#`
        if let Some(next_i) = skip_raw_string(bytes, i) {
            out.push(' ');
            i = next_i;
            continue;
        }
        // 普通字符串 `"..."`
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // 字符字面量 `'a'`、`'\n'`（避开生命周期 `'a`）
        if bytes[i] == b'\''
            && let Some(next_i) = skip_char_literal(bytes, i)
        {
            out.push(' ');
            i = next_i;
            continue;
        }

        // 复制 UTF-8 字符
        let ch = source[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let prev_is_ident =
        start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
    if prev_is_ident {
        return None;
    }
    let mut pos = start;
    if matches!(bytes[pos], b'b' | b'c') && pos + 1 < len && bytes[pos + 1] == b'r' {
        pos += 2;
    } else if bytes[pos] == b'r' {
        pos += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while pos < len && bytes[pos] == b'#' {
        hashes += 1;
        pos += 1;
    }
    if pos >= len || bytes[pos] != b'"' {
        return None;
    }
    pos += 1;
    while pos < len {
        if bytes[pos] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && pos + 1 + matched < len && bytes[pos + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some(pos + 1 + hashes);
            }
        }
        pos += 1;
    }
    Some(len)
}

fn skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut pos = start + 2;
        while pos < len && pos <= start + 12 {
            if bytes[pos] == b'\'' {
                return Some(pos + 1);
            }
            pos += 1;
        }
        return None;
    }
    // 单字符 `'x'`（支持多字节 UTF-8）
    if let Ok(rest) = std::str::from_utf8(&bytes[start + 1..])
        && let Some(ch) = rest.chars().next()
    {
        let close = start + 1 + ch.len_utf8();
        if close < len && bytes[close] == b'\'' {
            return Some(close + 1);
        }
    }
    None
}

/// 移除 `#[cfg(test)]` 修饰的 `mod tests { ... }` / `fn ... { ... }` 块或 `;` 声明。
fn remove_cfg_test_items(code: &str) -> String {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'#'
            && let Some(after_attr) = match_cfg_test_attr(code, i)
        {
            i = skip_attributed_item(bytes, after_attr);
            out.push(' ');
            continue;
        }
        let ch = code[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_cfg_test_attr(code: &str, start: usize) -> Option<usize> {
    let rest = &code[start..];
    if !rest.starts_with("#[") {
        return None;
    }
    let close = rest.find(']')?;
    let inner: String = rest[2..close]
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    (inner == "cfg(test)").then_some(start + close + 1)
}

fn skip_attributed_item(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    // 跳过紧随其后的其他 `#[...]` 属性
    loop {
        while pos < len && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos + 1 < len && bytes[pos] == b'#' && bytes[pos + 1] == b'[' {
            let mut bracket_depth = 1usize;
            pos += 2;
            while pos < len && bracket_depth > 0 {
                if bytes[pos] == b'[' {
                    bracket_depth += 1;
                } else if bytes[pos] == b']' {
                    bracket_depth -= 1;
                }
                pos += 1;
            }
            continue;
        }
        break;
    }
    // 扫到该项的 `{ ... }` 主体结束或 `;` 结束
    while pos < len {
        match bytes[pos] {
            b';' => return pos + 1,
            b'{' => {
                let mut depth = 1usize;
                pos += 1;
                while pos < len && depth > 0 {
                    if bytes[pos] == b'{' {
                        depth += 1;
                    } else if bytes[pos] == b'}' {
                        depth -= 1;
                    }
                    pos += 1;
                }
                return pos;
            }
            _ => pos += 1,
        }
    }
    len
}

fn detect_capabilities_in_code(code: &str, has_host_ext: bool, caps: &mut BTreeSet<String>) {
    let rules: &[(&str, &[&str])] = &[
        // L2 业务能力
        (
            "database",
            &[
                ".migrations(",
                ".database_tables(",
                ".db()",
                "ctx.db",
                "nuono_plugin::db",
                "nuono_plugin_orm",
                "PluginMigrationForBackend",
            ],
        ),
        ("web_pages", &[".web_pages(", "PluginWebPage"]),
        (
            "web_routes",
            &[
                ".web_routes(",
                ".with_web(",
                ".with_web_router(",
                "PluginWebRouter",
            ],
        ),
        (
            "ai_tools",
            &[
                ".with_tool(",
                ".with_tools(",
                ".with_agent_skills(",
                "TypedTool",
                "AgentTool",
                "nuono_plugin::agent",
            ],
        ),
        (
            "auto_listen",
            &[
                ".message_listener(",
                "PluginMessageListener",
                "fn on_message_listen(",
            ],
        ),
        ("secrets", &[".secret_fields(", ".secrets()"]),
        ("schedule", &["Schedule::", "nuono_plugin::schedule"]),
        (
            "subscriptions",
            &[".subscriptions()", "nuono_plugin::subscriptions"],
        ),
        ("http", &[".http()", "PluginHttpClient"]),
        (
            "browser",
            &[
                "nuono_plugin::browser",
                ".browser()",
                "PluginBrowser",
                "BrowserRequest",
                "Obscura",
            ],
        ),
        ("mcp", &["nuono_plugin::mcp"]),
    ];

    for (capability, patterns) in rules {
        if patterns.iter().any(|pattern| code.contains(pattern)) {
            caps.insert((*capability).to_string());
        }
    }

    // L3 宿主扩展能力：仅在依赖 `nuono-host-ext` 或显式调用宿主扩展方法时标记。
    if has_host_ext {
        let host_rules: &[(&str, &[&str])] = &[
            (
                "service_entitlement",
                &[
                    ".with_service_entitlement(",
                    ".protects_services(",
                    "ServiceEntitlement",
                ],
            ),
            (
                "capabilities_provider",
                &[
                    ".with_capabilities(",
                    ".capabilities(",
                    "CapabilityProvider",
                ],
            ),
            (
                "account_merge",
                &[".account_merge(", "AccountMergeParticipant"],
            ),
            (
                "database_management",
                &[".database_management(", "DatabaseTablePolicy"],
            ),
            (
                "storage_manifest",
                &[".storage_declaration(", "PluginStorageDeclaration"],
            ),
            ("framework_control", &[".framework_control("]),
            ("service_role", &["PluginRole::Service"]),
        ];
        for (capability, patterns) in host_rules {
            if patterns.iter().any(|pattern| code.contains(pattern)) {
                caps.insert((*capability).to_string());
            }
        }
    }

    if contains_unsafe_keyword_construct(code) {
        caps.insert("unsafe_code".to_string());
    }
}

/// 仅匹配真正的 `unsafe {`、`unsafe fn`、`unsafe impl`、`unsafe trait`、`unsafe extern` 语法，
/// 避免把 `#![forbid(unsafe_code)]` 等安全声明误判为包含 unsafe 代码。
fn contains_unsafe_keyword_construct(code: &str) -> bool {
    let bytes = code.as_bytes();
    let keyword = b"unsafe";
    let mut offset = 0usize;
    while let Some(rel) = code[offset..].find("unsafe") {
        let pos = offset + rel;
        let before_ok =
            pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
        let after = pos + keyword.len();
        let after_ok =
            after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if before_ok && after_ok {
            let tail = code[after..].trim_start();
            if tail.starts_with('{')
                || starts_with_keyword(tail, "fn")
                || starts_with_keyword(tail, "impl")
                || starts_with_keyword(tail, "trait")
                || starts_with_keyword(tail, "extern")
                || starts_with_keyword(tail, "async")
            {
                return true;
            }
        }
        offset = after;
    }
    false
}

fn starts_with_keyword(text: &str, keyword: &str) -> bool {
    if !text.starts_with(keyword) {
        return false;
    }
    let rest = &text.as_bytes()[keyword.len()..];
    rest.first()
        .is_none_or(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_inspection_classifies_standard_host_ext_and_adapter() {
        let standard = inspect_manifest_toml(
            SourceKind::Plugin,
            r#"
[package]
name = "demo-plugin"
version = "0.1.0"

[dependencies]
nuono-plugin = { path = "../../crates/nuono-plugin", features = ["mcp"] }
"#,
            SdkProfileSource::RemoteManifest,
        )
        .unwrap();
        assert_eq!(standard.sdk_tier, SdkTier::Standard);
        assert_eq!(standard.sdk_crates, vec!["nuono-plugin"]);
        assert_eq!(standard.capabilities, vec!["mcp"]);
        assert_eq!(standard.source, SdkProfileSource::RemoteManifest);

        let host_ext = inspect_manifest_toml(
            SourceKind::Plugin,
            r#"
[package]
name = "policy-plugin"
version = "0.1.0"

[dependencies]
nuono-plugin = { path = "../../crates/nuono-plugin" }
nuono-host-ext = { path = "../../crates/nuono-host-ext" }
"#,
            SdkProfileSource::RemoteManifest,
        )
        .unwrap();
        assert_eq!(host_ext.sdk_tier, SdkTier::HostExt);
        assert_eq!(host_ext.sdk_crates, vec!["nuono-plugin", "nuono-host-ext"]);

        let adapter = inspect_manifest_toml(
            SourceKind::Adapter,
            r#"
[package]
name = "demo-adapter"
version = "0.1.0"

[dependencies]
nuono-adapter = { path = "../../crates/nuono-adapter" }
"#,
            SdkProfileSource::RemoteManifest,
        )
        .unwrap();
        assert_eq!(adapter.sdk_tier, SdkTier::Adapter);
        assert_eq!(adapter.sdk_crates, vec!["nuono-adapter"]);
    }

    #[test]
    fn source_dir_inspection_detects_capabilities_and_ignores_comments_strings_and_tests() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            r#"
[package]
name = "sample"
version = "0.1.0"

[dependencies]
nuono-plugin = { path = "../../crates/nuono-plugin" }
nuono-host-ext = { path = "../../crates/nuono-host-ext" }
"#,
        )
        .unwrap();
        std::fs::write(
            src.join("lib.rs"),
            r##"
#![forbid(unsafe_code)]
use nuono_host_ext::prelude::*;
use nuono_plugin::prelude::*;

// 注释里的 unsafe { } 和 ctx.http() 与 nuono_plugin::browser 不应被误判
const NOTE: &str = "unsafe fn fake() { ctx.secrets(); }";

impl Plugin for Demo {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("demo", "0.1.0", "demo")
            .migrations(vec![])
            .web_pages(vec![])
            .host_extensions(|ext| ext.plugin_role(PluginRole::Service).protects_services(true))
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let _ = ctx.framework_control();
        Ok(MountedPlugin::new()
            .with_web(router)
            .with_service_entitlement(policy))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_only_stuff() {
        let _ = ctx.http();
        unsafe { std::hint::black_box(1); }
    }
}
"##,
        )
        .unwrap();

        let profile = inspect_source_dir(SourceKind::Plugin, temp.path()).unwrap();
        assert_eq!(profile.sdk_tier, SdkTier::HostExt);
        assert_eq!(profile.source, SdkProfileSource::LocalSource);
        assert_eq!(
            profile.capabilities,
            vec![
                "service_entitlement",
                "framework_control",
                "service_role",
                "database",
                "web_pages",
                "web_routes",
            ]
        );
    }

    #[test]
    fn real_unsafe_block_is_detected() {
        let mut caps = BTreeSet::new();
        detect_capabilities_in_code(
            "pub fn f() { unsafe { do_something(); } }",
            false,
            &mut caps,
        );
        assert!(caps.contains("unsafe_code"));

        let mut safe_caps = BTreeSet::new();
        detect_capabilities_in_code(
            "#![forbid(unsafe_code)]\nfn unsafe_helper() {}",
            false,
            &mut safe_caps,
        );
        assert!(!safe_caps.contains("unsafe_code"));
    }
}
