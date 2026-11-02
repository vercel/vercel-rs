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
//! deployment's OIDC token; applications rarely use it directly. It ports
//! vercel-py's `vercel-oidc` package. [`OidcTokenProvider`] looks the token up in
//! this order, first hit wins:
//!
//! 1. the `x-vercel-oidc-token` header of the current request, which Vercel
//!    adds to every function request ([`OidcTokenProvider::token_for`]);
//! 2. the most recent valid token seen;
//! 3. the `VERCEL_OIDC_TOKEN` environment variable (`vercel env pull` writes it);
//! 4. the file named by `VERCEL_OIDC_TOKEN_FILE`, re-read as it rotates;
//! 5. with feature `local-refresh` (default), next to a `.vercel/project.json`
//!    from `vercel link`: a token minted with the Vercel CLI login.
//!
//! As in vercel-py, tokens 2 and 3 yield to 4 and 5 within 15 minutes of
//! expiry; unlike vercel-py, they are still used while valid when 4 and 5
//! have nothing.
//!
//! ```no_run
//! # async fn run(headers: http::HeaderMap) -> vercel_oidc::Result<()> {
//! use vercel_oidc::OidcTokenProvider;
//!
//! let oidc = OidcTokenProvider::from_env();
//! let token = oidc.token_for(&headers).await?;          // a vercel_core::Token
//! let claims = vercel_oidc::Claims::decode(&token)?;            // unverified payload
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
//! | `request` | request headers, later work without them, `TokenProvider`, `observe` | nothing |
//! | `configure` | the token file, turning off CLI-login refresh, a shared pool | nothing |
//!
//! Tokens are only decoded, never verified: this crate finds credentials to
//! send, it does not authenticate callers.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod base64url;
mod claims;
mod error;
#[cfg(feature = "local-refresh")]
mod refresh;
mod token;

pub use claims::Claims;
pub use error::{Error, Result};
pub use token::{OidcTokenProvider, OidcTokenProviderBuilder};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
