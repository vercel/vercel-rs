//! The Vercel Flags SDK for Rust: typed feature flags declared once as
//! constants, evaluated per request.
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
//! # async fn run(headers: http::HeaderMap) -> vercel_flags::Result<()> {
//! use serde_json::json;
//! use vercel_flags::{Flag, Source};
//!
//! // Declared once: key, type and default.
//! pub const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
//! pub const MAX_ITEMS: Flag<u32> = Flag::builder("max-items")
//!     .description("Items per page")
//!     .default_value(10);
//!
//! // Built once, kept in app state (e.g. axum `State`). No I/O yet.
//! let source = Source::from_env()?;     // FLAGS sdk key, else Vercel OIDC
//!
//! // Per request: one consistent snapshot; reads never fail.
//! let flags = source
//!     .evaluator()
//!     .headers(&headers)                 // on Vercel: version header, OIDC token
//!     .entities(&json!({ "user": { "id": "u1" } }))
//!     .await;
//! if flags.get(&SUMMER_SALE).await {
//!     // show the banner
//! }
//! let (sale, limit) = flags.get_all((&SUMMER_SALE, &MAX_ITEMS)).await;
//! # let _ = (sale, limit); Ok(()) }
//! ```
//!
//! # Concepts
//!
//! - [`Flag<T, S>`]: a key, a typed default and optional metadata, declared as
//!   a `const`. Any `serde` type works; enums suit closed sets.
//! - [`Source<S>`]: where flags come from, built once. [`Source::from_env`]
//!   is Vercel Flags of the current project; [`Source::vercel`] configures
//!   another project. The marker `S` ([`SourceMarker`]) ties flags to their
//!   source, so reading a flag from the wrong source does not compile.
//! - [`Evaluator`]: one request's decisions. Every read sees the same
//!   definitions; entities are serialized once.
//! - Local flags (`Flag<T, Local<C>>`) are decided in code by `decide`,
//!   from the evaluator's entities as a `C`.
//! - [`FlagSet`]: a group of flags loaded together; derive it with
//!   `#[derive(FlagSet)]` (feature `derive`).
//!
//! Background work (keeping definitions current, usage reports) runs only in
//! futures you drive: [`Source::sync`] on long-running servers,
//! [`Evaluator::flush`] handed to `wait_until` on Vercel, [`Source::shutdown`]
//! before a CLI exits. See `vercel-flags-core` for how definitions stay
//! current.
//!
//! # Examples
//!
//! [Runnable programs](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-flags/examples):
//! from a clone of the repository, run `cargo run -p vercel-flags --example <name>`.
//!
//! | Example | Shows | Needs |
//! |---|---|---|
//! | `quickstart` | declaring flags, evaluating per request, reasons | `FLAGS` or a linked project |
//! | `offline` | an embedded datafile, rules over entities, local flags, test evaluators | nothing |
//! | `sources` | flags of two projects, typed by source | nothing |
//! | `flag_set` | `#[derive(FlagSet)]` (`--features derive`) | nothing |
//! | `blocking` | the synchronous API (`--features blocking`) | `FLAGS` or a linked project |
//!
//! # Testing
//!
//! Code that takes an `&Evaluator` is tested with fixed values:
//!
//! ```
//! # async fn run() {
//! use vercel_flags::{Evaluator, Flag};
//!
//! const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
//!
//! let flags = Evaluator::builder().value(&SUMMER_SALE, true).build();
//! assert!(flags.get(&SUMMER_SALE).await);
//! # }
//! ```
//!
//! # Features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `derive` | | `#[derive(FlagSet)]` |
//! | `blocking` | | the synchronous API in `blocking` |
//! | `local-refresh` | yes | mint OIDC tokens from the Vercel CLI login in local development |
//!
//! TLS, compression and protocol features are forwarded to `vercel-core`.
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "blocking")]
#[cfg_attr(docsrs, doc(cfg(feature = "blocking")))]
pub mod blocking;
mod error;
mod evaluator;
mod flag;
mod source;

pub use error::{Error, Result};
pub use evaluator::{
    Decisions, Evaluator, EvaluatorBuilder, EvaluatorRequest, FlagSet, ReadAll, Readable,
};
pub use flag::{Flag, FlagBuilder, FlagDefinition};
pub use source::{DefaultSource, FlagSource, Local, Source, SourceMarker, VercelSourceBuilder};
/// The engine this SDK is built on; its client configures Vercel sources.
pub use vercel_flags_core as core;
pub use vercel_flags_core::{Datafile, Evaluation, EvaluationError, Reason};

/// `#[derive(FlagSet)]`: a struct of flags loaded together.
#[cfg(feature = "derive")]
#[cfg_attr(docsrs, doc(cfg(feature = "derive")))]
pub use vercel_flags_derive::FlagSet;

/// Seals the traits the crate implements.
mod sealed {
    pub trait Source {}
    pub trait Readable {}
    pub trait ReadAll {}
}

/// Re-exports used by `#[derive(FlagSet)]`; not public API.
#[doc(hidden)]
pub mod __private {
    pub use serde_json;

    /// Lets `#[flag(EXPR)]` take a `const`, a function call or a
    /// `LazyLock`: the expected type makes deref coercion apply.
    pub fn flag<T, S: crate::FlagSource>(flag: &crate::Flag<T, S>) -> &crate::Flag<T, S> {
        flag
    }
}

/// A derived set rejects a flag of another source at compile time.
///
/// ```compile_fail,E0277
/// use vercel_flags::{Flag, FlagSet, SourceMarker};
///
/// struct Marketing;
/// impl SourceMarker for Marketing {}
/// const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);
///
/// #[derive(FlagSet)]
/// struct ShopFlags {
///     #[flag(HERO_BANNER)] // a Marketing flag in a default-source set
///     hero_banner: bool,
/// }
/// ```
#[cfg(all(doctest, feature = "derive"))]
struct DeriveRejectsOtherSources;

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
