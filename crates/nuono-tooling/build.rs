mod build_profile;

fn is_forge_wrapper(value: &std::ffi::OsStr) -> bool {
    std::path::Path::new(value)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            let lower = stem.to_ascii_lowercase();
            lower == "forge" || lower.starts_with("forge-")
        })
}

fn detect_compile_build_tool() -> &'static str {
    for key in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO"] {
        if std::env::var_os(key).is_some_and(|value| is_forge_wrapper(&value)) {
            return "forge";
        }
    }
    if std::env::var_os("FORGE_BACKEND").is_some_and(|value| !value.is_empty()) {
        return "forge";
    }
    for key in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        if std::env::var(key).is_ok_and(|value| value.contains("rustc_codegen_forge")) {
            return "forge";
        }
    }
    "cargo"
}

fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let profile = build_profile::from_out_dir(&out).expect("recognized Cargo OUT_DIR layout");
    println!("cargo:rustc-env=NUONO_BUILD_PROFILE={profile}");
    println!(
        "cargo:rustc-env=NUONO_BUILD_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    println!(
        "cargo:rustc-env=NUONO_BUILD_TOOL={}",
        detect_compile_build_tool()
    );
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_profile.rs");
    for key in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "FORGE_BACKEND",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }
}
