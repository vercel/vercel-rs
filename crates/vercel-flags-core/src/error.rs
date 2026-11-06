//! The crate's error type.

use std::borrow::Cow;

use http::StatusCode;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors from configuring the client or loading flag definitions.
///
/// Evaluations never return these: they serve the default and report the
/// cause as an [`EvaluationError`](crate::EvaluationError).
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// HTTP, TLS, configuration or credential errors from the shared plumbing,
    /// including API errors (`401 Unauthorized`, `5xx`).
    #[error(transparent)]
    Core(#[from] vercel_core::Error),

    /// The SDK key is not a Vercel Flags SDK key (`vf_server_…`, `vf_client_…`
    /// or a `flags:` connection string).
    #[error(
        "invalid Vercel Flags SDK key: expected `vf_server_…`, `vf_client_…` or a `flags:…sdkKey=…` connection string"
    )]
    InvalidSdkKey,

    /// A datafile could not be parsed.
    #[error("invalid datafile: {0}")]
    InvalidDatafile(Cow<'static, str>),

    /// Looking up the OIDC token failed: none is configured
    /// ([`is_missing_credentials`](Self::is_missing_credentials)), or a
    /// refresh failed for now and is retried.
    #[error(transparent)]
    Oidc(#[from] vercel_oidc::Error),

    /// A fetch shared by concurrent callers failed; the cause is inside.
    #[error(transparent)]
    Shared(std::sync::Arc<Error>),

    /// The client is offline and has no datafile.
    #[error("no flag definitions: the client is offline and was given no datafile")]
    Offline,

    /// Resolving the credential took longer than the request timeout.
    #[error("timed out resolving the Vercel Flags credential")]
    CredentialTimeout,

    /// A response body exceeded the size the client is willing to buffer.
    #[error("response body exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },
}

/// `Debug` shows the underlying error: a shared refresh failure is the same
/// error seen by several callers, not a different one.
impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(err) => f.debug_tuple("Core").field(err).finish(),
            Self::InvalidSdkKey => f.write_str("InvalidSdkKey"),
            Self::InvalidDatafile(message) => {
                f.debug_tuple("InvalidDatafile").field(message).finish()
            }
            Self::Oidc(err) => f.debug_tuple("Oidc").field(err).finish(),
            Self::Shared(err) => std::fmt::Debug::fmt(err, f),
            Self::Offline => f.write_str("Offline"),
            Self::CredentialTimeout => f.write_str("CredentialTimeout"),
            Self::ResponseTooLarge { limit } => f
                .debug_struct("ResponseTooLarge")
                .field("limit", limit)
                .finish(),
        }
    }
}

impl Error {
    /// The HTTP status, if the error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Core(err) | Self::Oidc(vercel_oidc::Error::Core(err)) => err.status(),
            Self::Shared(err) => err.status(),
            _ => None,
        }
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&vercel_core::ApiError> {
        match self {
            Self::Core(err) | Self::Oidc(vercel_oidc::Error::Core(err)) => err.as_api_error(),
            Self::Shared(err) => err.api_error(),
            _ => None,
        }
    }

    /// `true` if the request (or resolving its credential) timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Core(err) | Self::Oidc(vercel_oidc::Error::Core(err)) => err.is_timeout(),
            Self::CredentialTimeout => true,
            Self::Shared(err) => err.is_timeout(),
            _ => false,
        }
    }

    /// `true` for `401 Unauthorized`: the credential is wrong, or cannot read
    /// this project's flags.
    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(StatusCode::UNAUTHORIZED)
    }

    /// `true` if no credentials are configured.
    pub fn is_missing_credentials(&self) -> bool {
        match self {
            Self::Core(vercel_core::Error::MissingCredentials(_)) => true,
            Self::Oidc(err) => err.is_missing_credentials(),
            Self::Shared(err) => err.is_missing_credentials(),
            _ => false,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Core(vercel_core::Error::Http(err))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    // @lat: [[tests#vercel-flags-core#Error predicates see through wrappers]]
    #[test]
    fn error_predicates_see_through_wrappers() {
        let shared = Error::Shared(Arc::new(Error::CredentialTimeout));
        assert!(shared.is_timeout());
        let missing = Error::Shared(Arc::new(Error::Oidc(vercel_oidc::Error::Missing(
            "none".into(),
        ))));
        assert!(missing.is_missing_credentials());
        let api = vercel_core::ApiError::from_parts(
            StatusCode::UNAUTHORIZED,
            &http::HeaderMap::new(),
            b"{}",
        );
        let unauthorized = Error::Shared(Arc::new(Error::Core(api.into())));
        assert!(unauthorized.is_unauthorized());
        assert_eq!(
            unauthorized.api_error().map(|api| api.status),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            Error::ResponseTooLarge { limit: 10 }.to_string(),
            "response body exceeds 10 bytes"
        );
    }
}
