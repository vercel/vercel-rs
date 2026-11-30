//! Vercel Sandbox: isolated microVMs for running untrusted code.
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
//! This version looks up and lists sandboxes and their sessions. Creating
//! and changing them, running commands and file access are not implemented
//! yet.
//!
//! ```no_run
//! # async fn run() -> vercel_sandbox::Result<()> {
//! use vercel_sandbox::SandboxClient;
//! use vercel_sandbox::vercel_core::Context;
//!
//! let ctx = Context::from_env()?; // once, shared by every SDK client
//! let sandboxes = SandboxClient::new(&ctx)?;
//!
//! // Look a sandbox up by name; a missing sandbox is a 404.
//! let sandbox = sandboxes.get("preview").await?;
//! let info = sandbox.info();
//! println!("{} is {:?} at {:?}", info.name, info.status, info.url(3000));
//!
//! // List every sandbox, fetching pages as needed.
//! let mut all = sandboxes.list().tag("env", "preview").sandboxes();
//! while let Some(sandbox) = all.next_sandbox().await {
//!     println!("{}", sandbox?.name());
//! }
//! # Ok(()) }
//! ```
//!
//! # Sandboxes and sessions
//!
//! A sandbox is a named configuration that persists; each time it runs is a
//! session. A [`Sandbox`] handle follows the sandbox; a [`Session`] handle
//! stays with one session.
//!
//! # Credentials
//!
//! Requests use the context's Vercel OIDC token, for the project and team it
//! names, or `VERCEL_TOKEN` with `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`;
//! see [`vercel_core::credentials`]. In a request handler, use the request's
//! context with [`SandboxClient::with_context`] so its `x-vercel-oidc-token`
//! is sent.
//!
//! # Drives
//!
//! A sandbox mounts [Drives](vercel_drives) by name; manage them with
//! [`vercel_drives::DriveClient`].
//!
//! # Features
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod client;
mod error;
mod handle;
pub mod ops;
mod pages;
mod request;
mod types;

pub use client::{SandboxClient, SandboxClientBuilder};
pub use error::{Error, Result};
pub use handle::{Sandbox, Session};
pub use pages::{ListPage, ListPages, ListSandboxes, ListSessions, SessionPage, SessionPages};
pub use types::{Mount, Route, SandboxInfo, SessionInfo, SortBy, SortOrder, Status, StopReason};
pub use vercel_core;
pub use vercel_drives;

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
