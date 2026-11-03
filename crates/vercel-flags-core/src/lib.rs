//! The Vercel Flags evaluation engine for Rust: loads a project's flag
//! definitions (the datafile), keeps them current and evaluates flags by key.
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
//! This is the Rust counterpart of `@vercel/flags-core`: imperative and
//! keyed by strings. Most applications use the typed flags of the
//! [`vercel-flags`](https://docs.rs/vercel-flags) SDK, which is built on this
//! crate; use it directly for custom integrations.
//!
//! ```no_run
//! # async fn run(headers: http::HeaderMap) -> vercel_flags_core::Result<()> {
//! use serde_json::json;
//! use vercel_flags_core::FlagsClient;
//!
//! // FLAGS (an SDK key), else the deployment's Vercel OIDC token. No I/O yet.
//! let client = FlagsClient::from_env()?;
//!
//! let sale = client
//!     .evaluate("summer-sale", false)                 // key + default
//!     .entities(&json!({ "user": { "id": "u1" } }))   // evaluation context
//!     .headers(&headers)                              // on Vercel: version, OIDC, request id
//!     .await;                                         // never fails: errors serve the default
//! println!("{} ({})", sale.value(), sale.reason());
//! # Ok(()) }
//! ```
//!
//! The [`evaluate`](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-flags-core/examples/evaluate.rs)
//! example evaluates every flag of a project: `FLAGS=vf_server_… cargo run
//! -p vercel-flags-core --example evaluate`.
//!
//! # Keeping definitions current
//!
//! Evaluation is local: the client fetches the datafile once and evaluates
//! against it. How it stays current depends on where it runs, and background
//! work happens only in futures you drive:
//!
//! - **On Vercel** (`VERCEL=1`), each request's config-version header (pass
//!   the request's headers) tells the client whether its datafile is current;
//!   no stream. Hand `client.flush()` to `wait_until` so background refreshes
//!   and usage reports finish after the response.
//! - **Long-running servers** spawn `client.sync()`: a stream of updates that
//!   falls back to polling, plus usage reporting.
//! - **CLIs and jobs** call `client.shutdown().await` before exiting.
//!
//! A datafile embedded at build time (`vercel flags datafile --json`) can seed
//! the client with [`FlagsClientBuilder::datafile`]; with
//! [`offline`](FlagsClientBuilder::offline) it is used alone.
//!
//! # Regex conditions
//!
//! `regex` conditions use ECMAScript semantics with a backtracking matcher, as
//! in JavaScript, so a pattern with nested quantifiers (such as `(a+)+$`) can
//! take a long time on crafted input, up to the 10 000-character input cap.
//! Evaluation runs on the calling task, so when end users control the
//! attribute, prefer anchored patterns without nested repetition, or
//! `startsWith`, `endsWith`, `contains` and `oneOf` conditions.
//!
//! # Usage reports
//!
//! Like the other Vercel Flags SDKs, the client reports config reads (used
//! for billing) and evaluation counts (the dashboard charts) to Vercel, in
//! batches. Evaluation counts can be turned off with
//! [`FlagsClientBuilder::evaluation_metrics`].
//!
//! # Features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `blocking` | | the synchronous API in `blocking` |
//! | `local-refresh` | yes | mint OIDC tokens from the Vercel CLI login in local development (`vercel-oidc`) |
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod auth;
#[cfg(feature = "blocking")]
#[cfg_attr(docsrs, doc(cfg(feature = "blocking")))]
pub mod blocking;
mod cache;
mod client;
mod datafile;
mod engine;
mod error;
mod evaluation;
mod fetch;
pub mod ops;
mod report;
mod request;
mod snapshot;
mod stream;

pub use client::{FlagsClient, FlagsClientBuilder, MetricEnvironment};
pub use datafile::Datafile;
pub use error::{Error, Result};
pub use evaluation::{Evaluation, EvaluationError, Reason};
pub use snapshot::Snapshot;
/// Shared plumbing, re-exported so applications can configure pools and TLS.
pub use vercel_core;
pub use vercel_core::{RetryPolicy, TlsConfig, Token, TokenProvider};
/// The request scope: headers scoped here reach evaluations not given any.
pub use vercel_headers::{self, RequestContext};
/// The OIDC token lookup, re-exported for [`FlagsClientBuilder::oidc`].
pub use vercel_oidc::{self, OidcClient};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
