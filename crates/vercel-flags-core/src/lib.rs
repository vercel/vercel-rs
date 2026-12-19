//! The Vercel Flags evaluation engine for Rust: parses a project's flag
//! definitions (the datafile) and evaluates flags by key, locally.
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
//! This is the engine of `@vercel/flags-core`: given a datafile, it decides
//! every flag the way the TypeScript SDK does, so a user lands in the same
//! bucket from either. It does no I/O: fetching the datafile, keeping it
//! current and reporting usage are not part of this crate yet.
//!
//! ```
//! use serde_json::json;
//! use vercel_flags_core::{Datafile, Reason};
//!
//! // `vercel flags datafile --json` prints a project's datafile.
//! let datafile = Datafile::from_json(br#"{
//!     "projectId": "prj_1",
//!     "environment": "production",
//!     "definitions": {
//!         "summer-sale": {
//!             "variants": [false, true],
//!             "environments": { "production": {
//!                 "rules": [{ "conditions": [[["user", "plan"], "eq", "pro"]], "outcome": 1 }],
//!                 "fallthrough": 0
//!             } }
//!         }
//!     }
//! }"#)?;
//!
//! // Key, default, entities. Never fails: errors serve the default.
//! let sale = datafile.evaluate("summer-sale", false, &json!({ "user": { "plan": "pro" } }));
//! assert!(*sale.value());
//! assert_eq!(sale.reason(), Reason::RuleMatch);
//! # Ok::<(), vercel_flags_core::Error>(())
//! ```
//!
//! # Regex conditions
//!
//! `regex` conditions use ECMAScript semantics with a backtracking matcher, as
//! in JavaScript, so a pattern with nested quantifiers (such as `(a+)+$`) can
//! take a long time on crafted input, up to the 10 000-character input cap.
//! Evaluation runs on the calling thread, so when end users control the
//! attribute, prefer anchored patterns without nested repetition, or
//! `startsWith`, `endsWith`, `contains` and `oneOf` conditions.

mod datafile;
mod engine;
mod error;
mod evaluation;

pub use datafile::Datafile;
pub use error::{Error, Result};
pub use evaluation::{Evaluation, EvaluationError, Reason};
