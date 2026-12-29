use std::sync::OnceLock;

pub use nuono_build_meta::{BuildDependencyMetadata, BuildMetadata};

static APPLICATION: OnceLock<&'static BuildMetadata> = OnceLock::new();

/// 由生成的应用主入口在服务器启动前调用；
/// 注册后优先使用最终可执行文件自身的依赖锁与编译信息，而非 `nuono-server` 库编译时的回退值。
pub fn register(metadata: &'static BuildMetadata) {
    let _ = APPLICATION.set(metadata);
}

fn select_metadata(
    application: Option<&'static BuildMetadata>,
    fallback: &'static BuildMetadata,
) -> &'static BuildMetadata {
    application.unwrap_or(fallback)
}

pub(crate) fn current() -> &'static BuildMetadata {
    select_metadata(
        APPLICATION.get().copied(),
        nuono_build_meta::fallback_build_metadata(),
    )
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../nuono-tooling/build_support.rs"]
mod build_support;

#[cfg(test)]
mod tests {
    use super::*;

    static APPLICATION_INFO: BuildMetadata = BuildMetadata {
        lock_sha256: Some("application-lock"),
        rust_version: Some("application-rust"),
        compiler: None,
        compiler_commit: None,
        llvm_version: None,
        target_triple: Some("application-target"),
        build_host: None,
        build_profile: "release",
        dependencies: &[BuildDependencyMetadata {
            name: "reqwest",
            versions: &["application-version"],
        }],
    };

    #[test]
    fn application_metadata_overrides_the_server_library_fallback() {
        let fallback = nuono_build_meta::fallback_build_metadata();
        assert!(std::ptr::eq(select_metadata(None, fallback), fallback));
        let selected = select_metadata(Some(&APPLICATION_INFO), fallback);
        assert!(std::ptr::eq(selected, &APPLICATION_INFO));
        assert_eq!(selected.build_profile, "release");
        assert_eq!(selected.dependencies[0].versions, &["application-version"]);
    }
}
