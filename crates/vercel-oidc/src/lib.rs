//! Vercel OIDC tokens for the Vercel Rust SDKs.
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
//! Service crates (for example `vercel-flags-core`) use this crate to find the
//! deployment's OIDC token to authenticate with; applications rarely call it
//! directly. [`OidcClient`] looks the token up in this order, first hit wins:
//!
//! 1. the `x-vercel-oidc-token` header of the request being handled, which
//!    Vercel adds to every function request ([`TokenRequest::headers`], or
//!    [`RequestContext::scope`] for code that cannot see the headers);
//! 2. the file named by `VERCEL_OIDC_TOKEN_FILE`, re-read as it rotates;
//! 3. the `VERCEL_OIDC_TOKEN` environment variable (`vercel env pull` writes it);
//! 4. with feature `local-refresh` (default), outside Vercel: a token minted
//!    from the Vercel CLI login for the project linked with `vercel link` (or
//!    one named on the builder), cached on disk.
//!
//! An environment token with less than 15 minutes left yields to source 4
//! when it has one, and is still used while valid when it does not. The
//! environment is read once, when the client is built; pass one
//! [`vercel_core::env::Env`] snapshot to every SDK client with
//! [`OidcClientBuilder::env`].
//!
//! ```no_run
//! # async fn run(headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! use vercel_oidc::{Claims, OidcClient};
//!
//! let oidc = OidcClient::from_env()?;                    // once, at start-up
//! let token = oidc.token().headers(&headers).await?;     // a vercel_core::Token
//! let claims = Claims::decode(&token)?;                  // unverified payload
//! println!("project {:?}", claims.project_id());
//! # Ok(()) }
//! ```
//!
//! # Examples
//!
//! [Runnable programs](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-oidc/examples):
//! from a clone of the repository, run `cargo run -p vercel-oidc --example <name>`.
//!
//! | Example | Shows | Needs |
//! |---|---|---|
//! | `quickstart` | finding the token, reading its claims, missing-token errors | a linked project, or `VERCEL_OIDC_TOKEN` |
//! | `request` | request headers, `RequestContext`, `TokenProvider` | nothing |
//! | `configure` | the token file, project overrides, turning off CLI-login refresh, a shared pool | nothing |
//!
//! # Other audiences and ids
//!
//! `oidc.token().audience("api://my-service")` exchanges the token for one
//! with another audience (cached until it expires), and
//! [`OidcClient::credentials`] adds the project and team ids for APIs that
//! need them, falling back to `VERCEL_TOKEN`.
//!
//! # Verifying tokens
//!
//! With feature `verify`, a service that *receives* Vercel OIDC tokens checks
//! them with `OidcClient::verify` (signature against Vercel's published
//! keys, issuer, time and Vercel claims) and derives a stable identity with
//! `OidcClient::identity`. Without it, tokens are only decoded
//! ([`Claims::decode`]): fine for tokens this process sends, never for ones
//! it accepts. [`Error::KeysUnavailable`] means Vercel's keys could not be
//! fetched, not that the token is bad: answer 503 rather than 401.
//!
//! ```no_run
//! # #[cfg(feature = "verify")]
//! # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! let token = vercel_oidc::bearer_token(&headers)?;
//! let claims = oidc.verify(token).owner_id("team_1").await?;
//! let caller = oidc.identity(vercel_oidc::bearer_token(&headers)?).await?; // stable, safe to log
//! # Ok(()) }
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]

mod claims;
mod client;
mod config;
mod credentials;
#[cfg(feature = "verify")]
mod crypto;
mod error;
mod exchange;
mod file;
#[cfg(feature = "verify")]
mod jwks;
#[cfg(feature = "local-refresh")]
mod refresh;
#[cfg(feature = "verify")]
mod verify;

pub use claims::Claims;
pub use client::{OidcClient, OidcClientBuilder, TokenRequest};
pub use credentials::{Credentials, CredentialsRequest};
pub use error::{Error, Result};
/// The current request's headers, from `vercel-headers`: scope it once per
/// request and token lookups that are not given headers use its token.
pub use vercel_headers::RequestContext;
#[cfg(feature = "verify")]
#[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
pub use verify::{Expect, IdentityRequest, VerifyRequest, bearer_token};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
