//! Vercel Runtime Cache: a regional key-value cache shared by a project's
//! Vercel Functions, Routing Middleware and builds, holding JSON values with
//! a TTL and tags.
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
//! ```no_run
//! # async fn run() -> vercel_cache::Result<()> {
//! use std::time::Duration;
//! use serde::{Deserialize, Serialize};
//! use vercel_cache::RuntimeCacheClient;
//! use vercel_cache::vercel_core::Context;
//!
//! #[derive(Serialize, Deserialize)]
//! struct Product {
//!     name: String,
//! }
//!
//! let ctx = Context::from_env()?; // once, shared by every SDK client
//! let cache = RuntimeCacheClient::builder(&ctx).namespace("products").build()?;
//!
//! let product = match cache.get::<Product>("product:123").await? {
//!     Some(product) => product,
//!     None => {
//!         let product = Product { name: "Notebook".into() };
//!         cache
//!             .set("product:123", &product)
//!             .ttl(Duration::from_secs(60))
//!             .tag("catalog")
//!             .await?;
//!         product
//!     }
//! };
//!
//! // Expire every entry tagged `catalog`, in every namespace.
//! cache.expire_tags(["catalog"]).await?;
//! # drop(product); Ok(()) }
//! ```
//!
//! Runtime Cache is not durable storage: each region has its own cache, an
//! entry holds at most 2 MB, and entries can be evicted before their TTL.
//! Treat every read as a possible miss.
//!
//! # Values are JSON
//!
//! [`set`](RuntimeCacheClient::set) stores any `Serialize` value encoded as
//! JSON with `serde_json`, and [`get`](RuntimeCacheClient::get) decodes it
//! into any `DeserializeOwned` type, `serde_json::Value` included. This is
//! what the other SDKs store, so they can read entries written here and
//! vice versa. There is no raw-bytes mode: a `Vec<u8>` is stored as a JSON
//! array of numbers, so encode binary data (for example as base64) first.
//!
//! # Availability
//!
//! The platform tells the client where the cache is, with its credentials,
//! through the environment, read from the [`Context`](vercel_core::Context)
//! when the client is built. Builds and `vercel dev` have it today; deployed
//! Rust functions do not yet. Where it is missing,
//! [`RuntimeCacheClientBuilder::build`] fails; there is no in-memory
//! fallback.
//!
//! # Sharing entries with other SDKs
//!
//! Keys are hashed with SHA-256 and prefixed with the client's namespace, as
//! `getCache` in `@vercel/functions` and `vercel-cache` in Python do, so a
//! client of either with the same namespace reads and writes the same
//! entries.
//!
//! # Errors
//!
//! A miss is `Ok(None)`; everything else that goes wrong is an
//! [`enum@Error`], so an outage is never mistaken for a miss. Requests time
//! out after 500 ms by default and, like Vercel's other SDKs, are not retried
//! unless the client is given a [`RetryPolicy`](vercel_core::RetryPolicy).
//!
//! # Features
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core`.
//!
//! Turning off default features also turns off TLS: enable `rustls-aws-lc-rs`
//! or `rustls-ring`, plus `native-roots` and/or `webpki-roots` for trusted
//! roots, or pass your own TLS-capable client to
//! [`ContextBuilder::http_client`](vercel_core::context::ContextBuilder::http_client).
#![cfg_attr(docsrs, feature(doc_cfg))]

mod client;
mod error;
pub mod ops;

pub use client::{RuntimeCacheClient, RuntimeCacheClientBuilder};
pub use error::{Error, Result};
pub use vercel_core;

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
