//! Shared plumbing for the Vercel Rust SDKs.
//!
//! Most applications use a service crate such as `vercel-blob-rs` and never touch
//! this crate directly. It provides:
//!
//! - [`http`]: connection pools (`reqwest::Client`) with portable TLS defaults
//!   and timeouts. No global state: share a pool by passing clones around.
//! - [`TlsConfig`]: trust the host certificate store (enterprise roots,
//!   TLS-terminating proxies) plus optional extra roots.
//! - [`RetryPolicy`]: retry loop with capped exponential backoff and jitter;
//!   services supply only the [`RetryDecision`] classifier.
//! - [`Token`] / [`TokenProvider`]: zeroizing, redacted credentials, resolved
//!   per request; [`mod@env`] reads secrets from the environment without copies.
//! - [`enum@Error`] / [`ApiError`]: shared error types.
//!
//! # Features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `rustls-aws-lc-rs` | yes | rustls with aws-lc-rs: post-quantum key exchange, FIPS-capable; also gives the app's own reqwest clients a default provider |
//! | `rustls-ring` | | rustls with `ring`, for targets aws-lc-rs does not support |
//! | `native-roots` | yes | trust the host certificate store |
//! | `webpki-roots` | yes | bundled Mozilla roots (fallback when the host store is empty) |
//! | `compression` | yes | decode gzip, deflate and brotli responses (`gzip`, `deflate`, `brotli` individually); pure Rust |
//! | `http2` | | HTTP/2 negotiation |
//! | `hickory-dns` | | pure-Rust DNS resolver |
//! | `system-proxy` | | macOS/Windows system proxy settings |
//!
//! No feature links a system dynamic library, so applications can ship fully
//! static binaries (e.g. `x86_64-unknown-linux-musl`). The default build needs
//! only a C compiler; no cmake, Go or NASM.
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod agent;
pub mod env;
pub mod error;
pub mod http;
pub mod retry;
pub mod tls;
pub mod token;

pub use error::{ApiError, Error, Result};
pub use retry::{RetryDecision, RetryPolicy};
pub use tls::TlsConfig;
pub use token::{Token, TokenProvider};

/// Re-exported so applications can build a compatible client to inject.
pub use reqwest;
