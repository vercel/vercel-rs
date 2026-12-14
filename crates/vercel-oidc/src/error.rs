//! The crate's error type.

#[cfg(feature = "verify")]
use std::borrow::Cow;

use http::StatusCode;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why an exchange or a verification failed. Messages never include a token
/// value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A received token failed verification: it is malformed, its signature
    /// or issuer is wrong, it has expired, or a claim does not match what was
    /// expected. Treat the request as unauthenticated (401).
    #[cfg(feature = "verify")]
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    #[error("the Vercel OIDC token failed verification: {0}")]
    Verification(Cow<'static, str>),

    /// Vercel's signing keys could not be fetched or read, so a received
    /// token could not be checked either way: it may well be valid. Temporary;
    /// a server should answer 503, not 401.
    #[cfg(feature = "verify")]
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    #[error("Vercel's signing keys are unavailable: {0}")]
    KeysUnavailable(Cow<'static, str>),

    /// Shared plumbing failed: credentials, HTTP, an API error response,
    /// decoding or configuration.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    /// `true` if no OIDC token could be found, as opposed to a transient
    /// failure; retrying will not help.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Core(err) if err.is_missing_credentials())
    }

    /// The HTTP status, if the error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Core(err) => err.status(),
            #[cfg(feature = "verify")]
            Self::Verification(_) | Self::KeysUnavailable(_) => None,
        }
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&vercel_core::ApiError> {
        match self {
            Self::Core(err) => err.as_api_error(),
            #[cfg(feature = "verify")]
            Self::Verification(_) | Self::KeysUnavailable(_) => None,
        }
    }

    /// `true` if a received token was rejected
    /// ([`Verification`](Self::Verification)): answer with 401.
    #[cfg(feature = "verify")]
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    pub fn is_verification(&self) -> bool {
        matches!(self, Self::Verification(_))
    }

    /// `true` if a received token could not be checked because Vercel's
    /// signing keys are unavailable ([`KeysUnavailable`](Self::KeysUnavailable)):
    /// answer with 503.
    #[cfg(feature = "verify")]
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    pub fn is_keys_unavailable(&self) -> bool {
        matches!(self, Self::KeysUnavailable(_))
    }

    /// `true` if the failure was a timeout.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Core(err) if err.is_timeout())
    }
}
