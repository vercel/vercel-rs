//! Vercel Flags for Rust: loads a project's flag definitions (the
//! datafile), keeps them current and evaluates flags by key, locally.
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
//! This is the Rust counterpart of `@vercel/flags-core`: given the same
//! definitions it decides every flag the way the TypeScript SDK does, so a
//! user lands in the same bucket from either.
//!
//! ```no_run
//! # async fn run() -> vercel_flags_core::Result<()> {
//! use serde_json::json;
//! use vercel_flags_core::FlagsClient;
//! use vercel_flags_core::vercel_core::Context;
//!
//! let ctx = Context::from_env()?; // once, shared by every SDK client
//! // FLAGS (an SDK key), else the deployment's Vercel OIDC token. No I/O yet.
//! let (flags, driver) = FlagsClient::new(&ctx)?;
//! tokio::spawn(driver); // loads the definitions and keeps them current
//!
//! let sale = flags
//!     .evaluate("summer-sale", false) // key + default
//!     .entities(&json!({ "user": { "id": "u1" } }))
//!     .await; // never fails: errors serve the default
//! println!("{} ({})", sale.value(), sale.reason());
//! # Ok(()) }
//! ```
//!
//! # The driver
//!
//! There is no per-flag request: the client downloads the project's
//! definitions and evaluates in memory. All of its network work happens in
//! one task, the [`Driver`] returned with the client, which the application
//! spawns. **Without a running driver every flag serves its default**, with
//! [`EvaluationError::Unavailable`] as the cause and a warning in the logs,
//! **and no usage is reported**.
//!
//! - The first evaluation waits for the driver's first fetch, up to the
//!   client's timeout; [`FlagsClient::ready`] reports a failure at startup.
//! - Afterwards the driver checks for new definitions every 30 seconds.
//! - On Vercel, give each request's headers to the client with
//!   [`FlagsClient::with_context`]. They name the current version of the
//!   definitions, so the driver fetches a flag change as soon as a request
//!   reports it and need not poll, and they carry the deployment's OIDC
//!   token. The request that reports a change is served the definitions it
//!   replaces unless they are more than ten seconds out of date
//!   ([`FlagsClientBuilder::stale_while_revalidate`]).
//! - [`FlagsClient::shutdown`] sends pending usage reports and stops the
//!   driver.
//!
//! The update stream is not implemented yet.
//!
//! # Usage reports
//!
//! Like the other Vercel Flags SDKs, the client reports usage to Vercel:
//!
//! - **Config reads**, which are what Vercel Flags bills: one per request
//!   that reads flags, identified by the request's `x-vercel-id` header, so
//!   only requests given to the client with [`FlagsClient::with_context`]
//!   are counted.
//! - **Evaluation counts** per flag, variant and reason, behind the
//!   dashboard's charts. [`FlagsClientBuilder::evaluation_metrics`] turns
//!   these off.
//!
//! No entities or flag values are sent. The driver sends a batch five
//! seconds after its last event, or a minute after its first, and on
//! shutdown, so a process that exits must call [`FlagsClient::shutdown`]
//! first, for example on `SIGTERM`:
//!
//! ```no_run
//! # async fn run(flags: vercel_flags_core::FlagsClient, serve: impl Future<Output = ()>) {
//! serve.await; // e.g. axum's `with_graceful_shutdown`
//! flags.shutdown().await;
//! # }
//! ```
//!
//! Where the platform freezes the process between requests, as Vercel
//! Functions do, the driver only runs while a request is being handled, so
//! a batch can wait until the next request, and the last one before the
//! instance is retired is lost. Awaiting [`FlagsClient::flush`] before
//! responding sends it at the cost of that request's latency.
//!
//! # Without a client
//!
//! A [`Datafile`] evaluates by itself, with no client, driver or network:
//!
//! ```
//! use serde_json::json;
//! use vercel_flags_core::{Datafile, Reason};
//!
//! // `vercel flags datafile --json` prints a project's datafile.
//! let datafile = Datafile::from_json(br#"{
//!     "projectId": "prj_1",
//!     "environment": "production",
//!     "definitions": {
//!         "summer-sale": {
//!             "variants": [false, true],
//!             "environments": { "production": {
//!                 "rules": [{ "conditions": [[["user", "plan"], "eq", "pro"]], "outcome": 1 }],
//!                 "fallthrough": 0
//!             } }
//!         }
//!     }
//! }"#)?;
//!
//! let sale = datafile.evaluate("summer-sale", false, &json!({ "user": { "plan": "pro" } }));
//! assert!(*sale.value());
//! assert_eq!(sale.reason(), Reason::RuleMatch);
//! # Ok::<(), vercel_flags_core::Error>(())
//! ```
//!
//! # Regex conditions
//!
//! `regex` conditions use ECMAScript semantics with a backtracking matcher, as
//! in JavaScript, so a pattern with nested quantifiers (such as `(a+)+$`) can
//! take a long time on crafted input, up to the 10 000-character input cap.
//! Evaluation runs on the calling thread, so when end users control the
//! attribute, prefer anchored patterns without nested repetition, or
//! `startsWith`, `endsWith`, `contains` and `oneOf` conditions.
//!
//! # Features
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.

#![cfg_attr(docsrs, feature(doc_cfg))]

mod auth;
mod client;
mod datafile;
mod driver;
mod engine;
mod error;
mod evaluation;
pub mod ops;
mod request;
mod snapshot;
mod usage;

pub use client::{FlagsClient, FlagsClientBuilder};
pub use datafile::Datafile;
pub use driver::Driver;
pub use error::{Error, Result};
pub use evaluation::{Evaluation, EvaluationError, Reason};
pub use snapshot::Snapshot;

/// Re-export of the shared plumbing: [`Context`](vercel_core::Context),
/// which every client is built from, and the retry and token types.
pub use vercel_core;
