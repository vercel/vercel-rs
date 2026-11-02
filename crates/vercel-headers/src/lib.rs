//! The Vercel request headers of the request being handled.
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
//! Vercel passes request-scoped data, such as the deployment's OIDC token,
//! in request headers. [`RequestContext`] makes the current request's headers
//! available, scoped to a future, to code that cannot receive them as an
//! argument; [`header`] names the headers Vercel sets.
//!
//! ```
//! use vercel_headers::RequestContext;
//!
//! # async fn run() {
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

mod request;

pub use request::{RequestContext, header};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
