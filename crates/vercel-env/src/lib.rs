//! A Vercel deployment's configuration from the environment, as a value.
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
//! Configuration is read from the environment once and then passed around as
//! a value, never looked up ad hoc. [`Env`] is a snapshot of the `VERCEL_*`
//! variables and the deployment identity SDK crates need
//! (`VERCEL_PROJECT_ID`, `VERCEL_TARGET_ENV`, `VERCEL_OIDC_TOKEN`, …).
//! Credentials are redacted and zeroized. SDK client builders accept one, so
//! tests and other hosts can supply configuration without touching the
//! process environment.
//!
//! ```
//! use vercel_env::Env;
//!
//! let env = Env::from_env();
//! if let Some(project) = env.project_id() {
//!     println!("running as {project}");
//! }
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]

mod env;

pub use env::{Env, EnvBuilder};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
