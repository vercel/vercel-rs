//! Embed the detected compiler version in the SDK user agent at build time.

#[allow(clippy::expect_used)]
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = rustc_version::version().expect("Cargo must provide a Rust compiler");
    println!("cargo:rustc-env=DETECTED_RUSTC_VERSION={version}");
}
