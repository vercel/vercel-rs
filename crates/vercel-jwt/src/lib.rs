//! Verifies RS256 JWTs against a published key set (JWKS), for services that
//! receive OIDC tokens. Deliberately narrow, because the known JWT attacks
//! are algorithm and key confusion:
//!
//! - RS256 is the only algorithm; the token's own `alg` never chooses a
//!   verifier, so `none` and HMAC confusion cannot happen.
//! - The key is the RSA key published under the token's `kid`; there is no
//!   "try every key" fallback, and the key set's URL never comes from the
//!   token.
//! - The [`Issuer`] and the audience must be given; there is no default that
//!   accepts any issuer, and accepting any audience is an explicit
//!   [`Expect::Any`].
//!
//! The caller brings the `reqwest::Client` keys are fetched with. Keys are
//! cached for 10 minutes; a token naming an unknown `kid` triggers a refetch,
//! a fetch that fails or still lacks the key throttles fetching for 30 s, and
//! concurrent misses share one fetch.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** Any release may change the API or behaviour
//! incompatibly. vercel-oidc's feature `verify` builds Vercel OIDC token
//! verification on it.
//!
//! </div>
//!
//! ```no_run
//! # async fn run(token: &str) -> vercel_jwt::Result<()> {
//! use vercel_jwt::{Issuer, Validation, Verifier};
//!
//! let jwks = "https://oidc.vercel.com/.well-known/jwks".parse().unwrap();
//! let verifier = Verifier::new(reqwest::Client::new(), jwks, Issuer::scoped("https://oidc.vercel.com"));
//! let claims = verifier
//!     .verify(token, &Validation::new("https://vercel.com/acme"))
//!     .await?;
//! # drop(claims); Ok(()) }
//! ```
//!
//! A rejected token is an error with `is_verification()` (answer 401); when
//! the signing keys cannot be fetched the token could not be checked, and the
//! error has `is_keys_unavailable()` instead (answer 503).
#![cfg_attr(docsrs, feature(doc_cfg))]

mod crypto;
mod error;
mod jwks;
mod verifier;

pub use error::{Error, Result};
pub use verifier::{Expect, Issuer, Validation, Verifier, VerifierBuilder};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
