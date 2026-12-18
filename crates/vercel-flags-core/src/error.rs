//! The crate's error type.

use std::borrow::Cow;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors from loading flag definitions.
///
/// Evaluations never return these: they serve the default and report the
/// cause as an [`EvaluationError`](crate::EvaluationError).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A datafile could not be parsed.
    #[error("invalid datafile: {0}")]
    InvalidDatafile(Cow<'static, str>),
}
