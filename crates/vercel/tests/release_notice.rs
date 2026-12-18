//! Keeps the experimental-alpha notice in step with the shared workspace
//! version (lat.md/releases.md#Experimental Notice).

/// Each user-facing page and manifest that must carry the notice while the
/// workspace version is a prerelease: crates.io READMEs and descriptions, and
/// the docs.rs crate roots.
const PAGES: &[(&str, &str)] = &[
    ("README.md", include_str!("../../../README.md")),
    ("crates/vercel/README.md", include_str!("../README.md")),
    ("crates/vercel/src/lib.rs", include_str!("../src/lib.rs")),
    ("crates/vercel/Cargo.toml", include_str!("../Cargo.toml")),
    (
        "crates/vercel-core/README.md",
        include_str!("../../vercel-core/README.md"),
    ),
    (
        "crates/vercel-core/src/lib.rs",
        include_str!("../../vercel-core/src/lib.rs"),
    ),
    (
        "crates/vercel-core/Cargo.toml",
        include_str!("../../vercel-core/Cargo.toml"),
    ),
    (
        "crates/vercel-blob/README.md",
        include_str!("../../vercel-blob/README.md"),
    ),
    (
        "crates/vercel-blob/src/lib.rs",
        include_str!("../../vercel-blob/src/lib.rs"),
    ),
    (
        "crates/vercel-blob/Cargo.toml",
        include_str!("../../vercel-blob/Cargo.toml"),
    ),
    (
        "crates/vercel-oidc/README.md",
        include_str!("../../vercel-oidc/README.md"),
    ),
    (
        "crates/vercel-oidc/src/lib.rs",
        include_str!("../../vercel-oidc/src/lib.rs"),
    ),
    (
        "crates/vercel-oidc/Cargo.toml",
        include_str!("../../vercel-oidc/Cargo.toml"),
    ),
    (
        "crates/vercel-otel/README.md",
        include_str!("../../vercel-otel/README.md"),
    ),
    (
        "crates/vercel-otel/src/lib.rs",
        include_str!("../../vercel-otel/src/lib.rs"),
    ),
    (
        "crates/vercel-otel/Cargo.toml",
        include_str!("../../vercel-otel/Cargo.toml"),
    ),
];

const NOTICE: &str = "experimental alpha";

/// The text that users see: the `description` for manifests, the whole file
/// otherwise (comments in a manifest do not reach crates.io).
fn shown(path: &str, text: &str) -> String {
    let shown = if path.ends_with("Cargo.toml") {
        text.lines()
            .find(|line| line.starts_with("description = "))
            .unwrap_or_default()
    } else {
        text
    };
    shown.to_lowercase()
}

// @lat: [[tests#Release notices#Prerelease docs carry the experimental notice]]
#[test]
fn prerelease_docs_carry_the_experimental_notice() {
    // Every crate inherits this version from `[workspace.package]`.
    let version = env!("CARGO_PKG_VERSION");
    let prerelease = version.contains('-');
    for (path, text) in PAGES {
        assert_eq!(
            shown(path, text).contains(NOTICE),
            prerelease,
            "{path}: the \"{NOTICE}\" notice must appear exactly while the version \
             ({version}) is a prerelease; add or remove it with the version change",
        );
    }
}
