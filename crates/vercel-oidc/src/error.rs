//! The error type of every OIDC operation.

use std::borrow::Cow;
use std::path::PathBuf;

/// Result alias for OIDC operations.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong resolving, exchanging or verifying a token.
///
/// Messages never contain token values.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No OIDC token is available: no request header, token file or
    /// `VERCEL_OIDC_TOKEN`, and refreshing one for local development failed.
    /// The message explains every step.
    #[error("{0}")]
    NoToken(Cow<'static, str>),

    /// `VERCEL_OIDC_TOKEN_FILE` names a file that cannot be read.
    #[error("cannot read the Vercel OIDC token file {}: {source}", path.display())]
    TokenFile {
        /// The configured path.
        path: PathBuf,
        /// Why reading it failed.
        #[source]
        source: std::io::Error,
    },

    /// `VERCEL_OIDC_TOKEN_FILE` names an empty file.
    #[error("the Vercel OIDC token file is empty: {}", .0.display())]
    EmptyTokenFile(PathBuf),

    /// Refreshing the token for local development failed: the project is not
    /// linked, the Vercel CLI is not logged in, or the API refused.
    #[error("failed to refresh the Vercel OIDC token: {0}")]
    Refresh(Cow<'static, str>),

    /// Exchanging the token for one with a custom audience failed.
    #[error("failed to exchange the Vercel OIDC token: {0}")]
    Exchange(Cow<'static, str>),

    /// A token did not verify, or the expected claims could not be
    /// determined. Treat it as an unauthenticated request.
    #[error("Vercel OIDC token verification failed: {0}")]
    Verification(Cow<'static, str>),

    /// A token is not a well-formed JWT.
    #[error("invalid Vercel OIDC token: {0}")]
    InvalidToken(Cow<'static, str>),

    /// Configuration, transport or decoding errors from the shared plumbing.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    pub(crate) fn verification(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Verification(message.into())
    }

    pub(crate) fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidToken(message.into())
    }

    pub(crate) fn refresh(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Refresh(message.into())
    }

    pub(crate) fn exchange(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Exchange(message.into())
    }

    /// `true` if a token was rejected (or could not be checked) by
    /// verification: answer with 401, not 500.
    pub fn is_verification(&self) -> bool {
        matches!(self, Self::Verification(_) | Self::InvalidToken(_))
    }

    /// `true` if no token could be found or refreshed.
    pub fn is_missing_token(&self) -> bool {
        matches!(self, Self::NoToken(_))
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Core(err.into())
    }
}

impl From<Error> for vercel_core::Error {
    /// For [`vercel_core::TokenProvider`]: core errors pass through, others
    /// become missing-credentials errors with the same message.
    fn from(err: Error) -> Self {
        match err {
            Error::Core(err) => err,
            other => vercel_core::Error::missing_credentials(other.to_string()),
        }
    }
}
