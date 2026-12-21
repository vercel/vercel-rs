//! Vercel OIDC: exchanging the deployment's OIDC token for one with another
//! audience, for services that accept only their own (AWS STS, for example),
//! and (feature `verify`) verifying the tokens a service receives.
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
//! The exchange lives in `vercel_core::oidc` (feature `oidc-exchange`), so
//! service crates can exchange tokens for their own audiences; this crate's
//! [`OidcClient`] wraps it for applications.
//!
//! The token exchanged is the one [`Context::oidc_token`] finds: the
//! request's `x-vercel-oidc-token` in a request's context, else the token
//! file or `VERCEL_OIDC_TOKEN`.
//!
//! ```no_run
//! # async fn run(headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! use vercel_oidc::OidcClient;
//! use vercel_oidc::vercel_core::Context;
//!
//! let ctx = Context::from_env()?; // once, shared by every SDK client
//! let oidc = OidcClient::new(&ctx)?;
//!
//! // Inside a request: exchange that request's token.
//! let oidc = oidc.with_context(&ctx.with_headers(&headers));
//! let token = oidc.exchange("https://sts.amazonaws.com").await?;
//! # drop(token); Ok(()) }
//! ```
//!
//! # Verifying tokens
//!
//! With feature `verify`, a service that *receives* Vercel OIDC tokens checks
//! them with `OidcClient::verify` (signature against Vercel's published
//! keys, issuer, time and Vercel claims, using the `vercel-jwt` crate) and derives a stable identity with
//! `OidcClient::identity`. The expected audience defaults to
//! `https://vercel.com/<team>`, the team named by the context's own OIDC
//! token; the expected project and environment to the context's
//! `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV` (else `VERCEL_ENV`).
//!
//! A rejected token is an error with `is_verification()` (answer 401); when
//! Vercel's signing keys cannot be fetched the token could not be checked,
//! and the error has `is_keys_unavailable()` instead (answer 503).
//!
//! ```no_run
//! # #[cfg(feature = "verify")]
//! # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! let token = vercel_oidc::bearer_token(&headers)?;
//! let claims = oidc.verify(token.clone()).owner_id("team_1").await?;
//! let caller = oidc.identity(token).await?; // stable, safe to log
//! # drop((claims, caller)); Ok(()) }
//! ```
//!
//! [`Context::oidc_token`]: vercel_core::Context::oidc_token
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

#[cfg(feature = "verify")]
mod claims;
mod client;
#[cfg(feature = "verify")]
mod crypto;
mod error;
#[cfg(feature = "verify")]
mod verify;

#[cfg(feature = "verify")]
#[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
pub use claims::Claims;
pub use client::{OidcClient, OidcClientBuilder};
pub use error::{Error, Result};
pub use vercel_core::oidc::ExchangeRequest;
pub use vercel_core::{self, Token};
#[cfg(feature = "verify")]
#[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
pub use vercel_jwt::{self, Expect};
#[cfg(feature = "verify")]
#[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
pub use verify::{IdentityRequest, VerifyRequest, bearer_token};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
