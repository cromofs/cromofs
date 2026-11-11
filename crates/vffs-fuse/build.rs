// macOS: link macFUSE's libfuse for `fuse_mount` (see Cargo.toml).
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    if macos && std::env::var_os("CARGO_FEATURE_NO_LIBFUSE").is_none() {
        if let Err(e) = pkg_config::Config::new().atleast_version("2.9").probe("fuse") {
            panic!("macFUSE's libfuse not found ({e}); install macFUSE, or build with feature no-libfuse");
        }
    }
}
