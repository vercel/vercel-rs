//! Shared plumbing for the Vercel Rust SDKs.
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
//! Most applications use a service crate such as `vercel-blob` and never touch
//! this crate directly. It provides:
//!
//! - [`Context`]: what every SDK client is configured from: the environment
//!   snapshot, the connection pool, the request being handled and the Vercel
//!   OIDC token they lead to.
//! - [`http`]: connection pools (`reqwest::Client`) with portable TLS defaults
//!   and timeouts. No global state: clients share the pool of the context
//!   they are built from.
//! - [`TlsConfig`]: trust the host certificate store (enterprise roots,
//!   TLS-terminating proxies) plus optional extra roots.
//! - [`RetryPolicy`]: retry loop with capped exponential backoff and jitter;
//!   services supply only the [`RetryDecision`] classifier.
//! - [`Token`] / [`TokenProvider`]: zeroizing, redacted credentials, resolved
//!   per request; [`mod@env`] reads secrets from the environment without copies.
//! - [`ProjectCredentials`](credentials::ProjectCredentials) and its
//!   providers ([`credentials`]): a token with the team and project it is
//!   for, resolved per operation for project-scoped services.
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
//! | `blocking` | | `blocking::Context` for the service crates' synchronous APIs |
//! | `local-refresh` | | mint OIDC tokens with the Vercel CLI in local development |
//!
//! No feature links a system dynamic library, so applications can ship fully
//! static binaries (e.g. `x86_64-unknown-linux-musl`). The default build needs
//! only a C compiler; no cmake, Go or NASM.
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod agent;
#[cfg(feature = "blocking")]
#[cfg_attr(docsrs, doc(cfg(feature = "blocking")))]
pub mod blocking;
pub mod context;
pub mod credentials;
pub mod env;
pub mod error;
pub mod http;
pub mod pages;
pub mod region;
pub mod retry;
pub mod tls;
pub mod token;
// Not a stable API: plumbing for the Vercel service crates, which may change
// in any release without a semver bump.
#[doc(hidden)]
pub mod transfer;

pub use context::Context;
pub use error::{ApiError, Error, Result};
pub use region::Region;
pub use retry::{RetryDecision, RetryPolicy};
pub use tls::TlsConfig;
pub use token::{Token, TokenProvider};

/// Re-exported so applications can build a compatible client to inject.
pub use reqwest;
