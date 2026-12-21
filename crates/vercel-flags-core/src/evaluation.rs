//! Evaluation results.

use std::fmt;
use std::sync::Arc;

/// Why an [`Evaluation`] has its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Reason {
    /// The flag is paused in this environment and serves one variant.
    Paused,
    /// The entities matched one of the flag's targets.
    TargetMatch,
    /// The entities matched one of the flag's rules.
    RuleMatch,
    /// No target or rule matched; the flag's fallthrough was served.
    Fallthrough,
    /// The value could not be evaluated; the default was served. See
    /// [`Evaluation::error`].
    Error,
}

impl Reason {
    /// The name `@vercel/flags-core` uses, as sent in usage reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::TargetMatch => "target_match",
            Self::RuleMatch => "rule_match",
            Self::Fallthrough => "fallthrough",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why an evaluation served the default.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EvaluationError {
    /// The datafile has no flag with this key.
    FlagNotFound,
    /// The flag's value does not deserialize into the requested type.
    TypeMismatch(Arc<str>),
    /// No flag definitions are available: the first fetch has not succeeded
    /// yet, or the client's driver is not running.
    Unavailable(Arc<str>),
    /// The flag's definition could not be decoded or evaluated.
    InvalidDefinition(Arc<str>),
    /// The entities given to the evaluation could not be serialized.
    InvalidEntities(Arc<str>),
}

impl fmt::Display for EvaluationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FlagNotFound => f.write_str("flag not found"),
            Self::TypeMismatch(message) => write!(f, "type mismatch: {message}"),
            Self::Unavailable(message) => write!(f, "flag definitions unavailable: {message}"),
            Self::InvalidDefinition(message) => write!(f, "invalid flag definition: {message}"),
            Self::InvalidEntities(message) => write!(f, "invalid entities: {message}"),
        }
    }
}

impl std::error::Error for EvaluationError {}

/// The result of evaluating a flag: always a value (the default when
/// evaluation fails), plus why it was chosen.
///
/// ```
/// use vercel_flags_core::{Evaluation, Reason};
///
/// let evaluation = Evaluation::new(true, Reason::RuleMatch).with_variant_id("on");
/// assert!(*evaluation.value());
/// assert_eq!(evaluation.variant_id(), Some("on"));
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Evaluation<T> {
    value: T,
    reason: Reason,
    variant_id: Option<Arc<str>>,
    error: Option<EvaluationError>,
}

impl<T> Evaluation<T> {
    /// A successful evaluation, e.g. for test doubles and higher layers.
    pub fn new(value: T, reason: Reason) -> Self {
        Self {
            value,
            reason,
            variant_id: None,
            error: None,
        }
    }

    /// The default served because of `error`, with [`Reason::Error`].
    pub fn from_error(default: T, error: EvaluationError) -> Self {
        Self {
            value: default,
            reason: Reason::Error,
            variant_id: None,
            error: Some(error),
        }
    }

    /// Sets the variant id.
    #[must_use]
    pub fn with_variant_id(mut self, id: impl Into<Arc<str>>) -> Self {
        self.variant_id = Some(id.into());
        self
    }

    /// The value: the flag's, or the default.
    pub fn value(&self) -> &T {
        &self.value
    }

    /// Takes the value.
    pub fn into_value(self) -> T {
        self.value
    }

    /// Why the value was chosen.
    pub fn reason(&self) -> Reason {
        self.reason
    }

    /// The id of the served variant, when the datafile names it.
    pub fn variant_id(&self) -> Option<&str> {
        self.variant_id.as_deref()
    }

    /// Why the default was served, for [`Reason::Error`].
    pub fn error(&self) -> Option<&EvaluationError> {
        self.error.as_ref()
    }

    /// Maps the value, keeping the reason, variant id and error.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Evaluation<U> {
        Evaluation {
            value: f(self.value),
            reason: self.reason,
            variant_id: self.variant_id,
            error: self.error,
        }
    }
}
