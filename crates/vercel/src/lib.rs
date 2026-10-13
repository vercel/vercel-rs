//! The Vercel SDK for Rust.
//!
//! One dependency with each service behind a cargo feature, so builds only
//! compile what they use. This crate only re-exports the service crates.
//!
//! | Feature | Default | Service |
//! |---|---|---|
//! | `blob` | yes | [`blob`]: Vercel Blob object storage (`vercel-blob-rs`) |
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.
//!
//! ```no_run
//! # #[cfg(feature = "blob")]
//! # async fn run() -> vercel::blob::Result<()> {
//! let blob = vercel::blob::BlobClient::from_env()?;
//! blob.put("hello.txt", "hello").send().await?;
//! # Ok(()) }
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]

/// Shared plumbing: TLS, retries, tokens and connection pools.
pub use vercel_core as core;

/// Vercel Blob object storage.
#[cfg(feature = "blob")]
pub use vercel_blob as blob;

/// The README's examples compile.
#[cfg(all(doctest, feature = "blob"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
