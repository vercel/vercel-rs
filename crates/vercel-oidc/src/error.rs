//! The crate's error type.

use std::borrow::Cow;

use http::StatusCode;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why no OIDC token could be found or used. Messages name the fix (for
/// example `vercel link` or `vercel env pull`), never a token value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No source had a usable token, and retrying will not help: nothing is
    /// configured, or the Vercel CLI login is missing, expired or rejected.
    #[error("no Vercel OIDC token: {0}")]
    Missing(Cow<'static, str>),

    /// A token was found but is not a well-formed JWT.
    #[error("invalid Vercel OIDC token: {0}")]
    Invalid(Cow<'static, str>),

    /// Minting a token from the Vercel CLI login returned an unusable
    /// response.
    #[error("failed to refresh the Vercel OIDC token: {0}")]
    Refresh(Cow<'static, str>),

    /// A received token failed verification (feature `verify`): it is
    /// malformed, its signature or issuer is wrong, it has expired, or a
    /// claim does not match what was expected.
    #[error("the Vercel OIDC token failed verification: {0}")]
    Verification(Cow<'static, str>),

    /// Shared plumbing failed: HTTP, an API error response, configuration.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    /// `true` if no credentials are available at all, as opposed to a
    /// transient failure; retrying will not help.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Missing(_))
    }

    /// The HTTP status, if the error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Core(err) => err.status(),
            _ => None,
        }
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&vercel_core::ApiError> {
        match self {
            Self::Core(err) => err.as_api_error(),
            _ => None,
        }
    }

    pub(crate) fn missing(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Missing(message.into())
    }
}

impl From<Error> for vercel_core::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Core(err) => err,
            Error::Missing(message) => vercel_core::Error::missing_credentials(message),
            // Not "missing": a failed refresh may succeed on retry.
            other => vercel_core::Error::config(other.to_string()),
        }
    }
}
