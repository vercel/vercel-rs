//! The Vercel SDK for Rust.
//!
//! One dependency with each service behind a cargo feature, so builds only
//! compile what they use. This crate only re-exports the service crates.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! | Feature | Default | Service |
//! |---|---|---|
//! | `blob` | yes | [`blob`]: Vercel Blob object storage (`vercel-blob`) |
//! | `cache` | | `cache`: Vercel Runtime Cache, a key-value cache for functions and builds (`vercel-cache`) |
//! | `drives` | | `drives`: Vercel Drives, persistent filesystems for sandboxes (`vercel-drives`) |
//! | `oidc` | | `oidc`: exchanging Vercel OIDC tokens for other audiences (`vercel-oidc`) |
//! | `sandbox` | | `sandbox`: Vercel Sandbox, isolated microVMs (`vercel-sandbox`) |
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.
//!
//! Turning off default features also turns off TLS: enable `rustls-aws-lc-rs`
//! or `rustls-ring`, plus `native-roots` and/or `webpki-roots` for trusted
//! roots, or pass your own TLS-capable client to
//! [`ContextBuilder::http_client`](vercel_core::context::ContextBuilder::http_client).
//!
//! ```no_run
//! # #[cfg(feature = "blob")]
//! # async fn run() -> vercel::blob::Result<()> {
//! let ctx = vercel::core::Context::from_env()?; // shared by every SDK client
//! let blob = vercel::blob::BlobClient::new(&ctx)?;
//! blob.put("hello.txt", "hello").send().await?;
//! # Ok(()) }
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]

/// Shared plumbing: TLS, retries, tokens and connection pools.
pub use vercel_core as core;

/// Vercel Blob object storage.
#[cfg(feature = "blob")]
pub use vercel_blob as blob;

/// Vercel Runtime Cache: a key-value cache shared by functions and builds.
#[cfg(feature = "cache")]
pub use vercel_cache as cache;

/// Vercel Drives: persistent filesystems that sandboxes mount.
#[cfg(feature = "drives")]
pub use vercel_drives as drives;

/// Vercel OIDC: exchanging tokens for other audiences.
#[cfg(feature = "oidc")]
pub use vercel_oidc as oidc;

/// Vercel Sandbox: isolated microVMs for running untrusted code.
#[cfg(feature = "sandbox")]
pub use vercel_sandbox as sandbox;

/// The README's examples compile.
#[cfg(all(doctest, feature = "blob"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
