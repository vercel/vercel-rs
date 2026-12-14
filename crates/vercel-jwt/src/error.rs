//! The crate's error type.

use std::borrow::Cow;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why a token was not verified. Messages never include the token.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The token failed verification: it is malformed, its signature or
    /// issuer is wrong, it has expired, or its audience is not an expected
    /// one. Treat the request as unauthenticated (401).
    #[error("the token failed verification: {0}")]
    Verification(Cow<'static, str>),

    /// The signing keys could not be fetched or read, so the token could not
    /// be checked either way: it may well be valid. Temporary; a server
    /// should answer 503, not 401.
    #[error("the signing keys are unavailable: {0}")]
    KeysUnavailable(Cow<'static, str>),
}

impl Error {
    /// `true` if the token was rejected ([`Verification`](Self::Verification)):
    /// answer with 401.
    pub fn is_verification(&self) -> bool {
        matches!(self, Self::Verification(_))
    }

    /// `true` if the token could not be checked because the signing keys are
    /// unavailable ([`KeysUnavailable`](Self::KeysUnavailable)): answer with
    /// 503.
    pub fn is_keys_unavailable(&self) -> bool {
        matches!(self, Self::KeysUnavailable(_))
    }
}
