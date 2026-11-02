//! The crate's error type.

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors from building a source or loading definitions. Flag reads never
/// return errors: they serve the flag's default.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The Vercel Flags client failed (configuration, credentials, HTTP).
    #[error(transparent)]
    Vercel(#[from] vercel_flags_core::Error),
}

impl Error {
    /// The HTTP status, if the error came from a response.
    pub fn status(&self) -> Option<http::StatusCode> {
        match self {
            Self::Vercel(err) => err.status(),
        }
    }

    /// `true` for `401 Unauthorized`: the credential is wrong, or cannot read
    /// this project's flags.
    pub fn is_unauthorized(&self) -> bool {
        match self {
            Self::Vercel(err) => err.is_unauthorized(),
        }
    }

    /// `true` if no credentials are configured.
    pub fn is_missing_credentials(&self) -> bool {
        match self {
            Self::Vercel(err) => err.is_missing_credentials(),
        }
    }

    /// `true` if the request (or resolving its credential) timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Vercel(err) => err.is_timeout(),
        }
    }
}

/// `Debug` shows the provider's error directly.
impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vercel(err) => std::fmt::Debug::fmt(err, f),
        }
    }
}
