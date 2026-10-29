//! Vercel OIDC tokens for Rust: resolve a deployment's own token, exchange it
//! for a custom audience, and verify tokens presented to you.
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
//! Everything goes through an [`OidcClient`], which owns the caches the
//! operations share (signing keys, exchanged tokens, a token refreshed in
//! development):
//!
//! - [`OidcClient::token`]: the deployment's token, from the
//!   `x-vercel-oidc-token` request header (explicit or the current
//!   [`RequestContext`]), `VERCEL_OIDC_TOKEN_FILE`
//!   or `VERCEL_OIDC_TOKEN`. In local development an expired or missing token
//!   is refreshed for the project linked with `vercel link`, using the Vercel
//!   CLI's login.
//! - [`OidcClient::exchange`]: a token for the same identity with a custom
//!   audience, cached until it expires.
//! - [`OidcClient::verify`]: authenticates an incoming token (RS256 against
//!   Vercel's keys, pinned issuer) and checks project, environment, owner and
//!   audience. Fails closed. [`bearer_token`] reads it from a request.
//! - [`OidcClient::identity`]: a stable, loggable digest of the identity a
//!   token names.
//!
//! The client is also a [`TokenProvider`], so it
//! can authenticate other SDK clients with the deployment's token.
//!
//! ```no_run
//! # async fn run(request_headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! use vercel_oidc::{OidcClient, bearer_token};
//!
//! let oidc = OidcClient::from_env()?;
//!
//! // Call an API that trusts Vercel's issuer for this audience.
//! let token = oidc.token().audience("https://api.example.com").send().await?;
//!
//! // Authenticate a request from another deployment of this project.
//! let claims = oidc.verify(bearer_token(&request_headers)?).send().await?;
//! println!("called by {}", claims.sub);
//! # drop(token); Ok(()) }
//! ```
//!
//! # Features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `rustls-aws-lc-rs` | yes | TLS, signature checks and hashing with aws-lc-rs |
//! | `rustls-ring` | | the same with `ring`; one of the two is required |
//! | `native-roots`, `webpki-roots`, `compression` | yes | forwarded to `vercel-core` |
//! | `http2`, `hickory-dns`, `system-proxy` | | forwarded to `vercel-core` |
//!
//! # Examples
//!
//! Runnable programs in the repository's
//! [`examples/`](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-oidc/examples)
//! directory: `token` (resolve and decode the deployment's token) and `verify`.
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")))]
compile_error!(
    "vercel-oidc needs a crypto provider: enable the `rustls-aws-lc-rs` (default) or `rustls-ring` feature"
);

mod client;
mod crypto;
mod error;
mod exchange;
mod http_util;
mod identity;
mod jwks;
mod jwt;
mod refresh;
mod source;
mod verify;

pub use client::{OidcClient, OidcClientBuilder};
pub use error::{Error, Result};
pub use identity::Identity;
pub use jwt::{Claims, decode_unverified};
pub use source::ambient_token;
pub use verify::{Expect, bearer_token};

/// Request builders returned by [`OidcClient`] methods.
pub mod ops {
    pub use crate::exchange::ExchangeRequest;
    pub use crate::identity::IdentityRequest;
    pub use crate::source::TokenRequest;
    pub use crate::verify::VerifyRequest;
}

pub use vercel_context::{Env, RequestContext};
pub use vercel_core::{self, Token, TokenProvider};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
