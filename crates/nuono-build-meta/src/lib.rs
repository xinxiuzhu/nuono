//! 编译期固化的构建元信息与源码指纹访问入口。
//!
//! 全部访问函数显式标记 `#[inline(never)]`，避免编译期指纹字符串进入 `.rmeta` 元数据；
//! 当底层业务 crate 或迁移脚本变动时，只需重编本小箱并重新链接，不再触发 `nuono-server` 全量重编。

/// 编译最终应用程序时由 Cargo 固化的构建元信息（导出后的独立二进制无需依赖 Cargo 或 rustc 即可直接读取）。
#[derive(Debug, serde::Serialize)]
pub struct BuildMetadata {
    pub lock_sha256: Option<&'static str>,
    pub rust_version: Option<&'static str>,
    pub compiler: Option<&'static str>,
    pub compiler_commit: Option<&'static str>,
    pub llvm_version: Option<&'static str>,
    pub target_triple: Option<&'static str>,
    pub build_host: Option<&'static str>,
    pub build_profile: &'static str,
    pub dependencies: &'static [BuildDependencyMetadata],
}

/// 单项核心依赖的版本清单。
#[derive(Debug, serde::Serialize)]
pub struct BuildDependencyMetadata {
    pub name: &'static str,
    pub versions: &'static [&'static str],
}

static FALLBACK: BuildMetadata = include!(concat!(env!("OUT_DIR"), "/build_metadata.rs"));

/// 返回工作区编译期的回退构建元信息。
#[inline(never)]
#[must_use]
pub fn fallback_build_metadata() -> &'static BuildMetadata {
    &FALLBACK
}

/// 返回当前构建使用的 Cargo profile 目录名。
#[inline(never)]
#[must_use]
pub fn build_profile() -> &'static str {
    env!("NUONO_BUILD_PROFILE")
}

/// 返回数据库迁移脚本的 SHA-256 指纹。
#[inline(never)]
#[must_use]
pub fn storage_fingerprint() -> &'static str {
    env!("NUONO_STORAGE_FINGERPRINT")
}

/// 返回框架核心源码的 SHA-256 指纹。
#[inline(never)]
#[must_use]
pub fn framework_fingerprint() -> &'static str {
    env!("NUONO_FRAMEWORK_FINGERPRINT")
}
