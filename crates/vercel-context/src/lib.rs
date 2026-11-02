//! Where a Vercel application runs: its deployment configuration and the
//! request it is handling, gathered in one crate.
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
//! SDK crates that act for a deployment need both halves: what the
//! environment says about the deployment, and what the current request
//! carries. This crate re-exports them so such crates, and applications,
//! depend on one crate:
//!
//! - [`env`](mod@env) (`vercel-env`): [`Env`], the deployment's `VERCEL_*`
//!   configuration as a value, with credentials redacted and zeroized.
//! - [`headers`] (`vercel-headers`): [`RequestContext`], the current request's
//!   headers scoped to a future, and the [`header`] names Vercel sets.
//!
//! ```
//! use vercel_context::{Env, RequestContext};
//!
//! # async fn run() {
//! let env = Env::from_env();
//! if let Some(project) = env.project_id() {
//!     println!("running as {project}");
//! }
//!
//! # let headers = http::HeaderMap::new();
//! // Per request:
//! RequestContext::new(headers)
//!     .scope(async {
//!         // SDK calls in here can see the request's headers.
//!     })
//!     .await;
//! # }
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]

pub use vercel_env::{self as env, Env, EnvBuilder};
pub use vercel_headers::{self as headers, RequestContext, header};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
