//! The crate's error type.

use std::borrow::Cow;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why no OIDC token could be found or used. Messages name the fix (for
/// example `vercel link` or `vercel env pull`), never a token value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No source in the lookup chain had an unexpired token.
    #[error("no Vercel OIDC token: {0}")]
    Missing(Cow<'static, str>),

    /// A token was found but is not a well-formed JWT.
    #[error("invalid Vercel OIDC token: {0}")]
    Invalid(Cow<'static, str>),

    /// Minting a token from the Vercel CLI login failed.
    #[error("failed to refresh the Vercel OIDC token: {0}")]
    Refresh(Cow<'static, str>),

    /// Shared plumbing failed (HTTP, configuration).
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    /// `true` if no credentials are configured at all, as opposed to a
    /// transient failure; retrying will not help.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Missing(_))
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
