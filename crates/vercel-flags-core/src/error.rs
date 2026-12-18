//! The crate's error type.

use std::borrow::Cow;
use std::sync::Arc;

use http::StatusCode;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors from configuring the client or loading flag definitions.
///
/// Evaluations never return these: they serve the default and report the
/// cause as an [`EvaluationError`](crate::EvaluationError).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A datafile could not be parsed.
    #[error("invalid datafile: {0}")]
    InvalidDatafile(Cow<'static, str>),

    /// The SDK key is not a Vercel Flags SDK key (`vf_server_…`, `vf_client_…`
    /// or a `flags:` connection string).
    #[error(
        "invalid Vercel Flags SDK key: expected `vf_server_…`, `vf_client_…` or a `flags:…sdkKey=…` connection string"
    )]
    InvalidSdkKey,

    /// A datafile response exceeded the size the client is willing to buffer.
    #[error("datafile exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },

    /// The request could not be sent, timed out, or its response could not
    /// be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// Configuration and credential errors from the shared plumbing, and API
    /// errors such as `401 Unauthorized`.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),

    /// The driver's last attempt to load the definitions failed; the cause is
    /// inside. Returned by [`FlagsClient::ready`](crate::FlagsClient::ready).
    #[error(transparent)]
    Unavailable(Arc<Error>),

    /// The [`Driver`](crate::Driver) returned with the client is not running,
    /// so nothing loads the definitions. Spawn it: `tokio::spawn(driver)`.
    #[error("the Vercel Flags driver is not running: spawn the `Driver` returned with the client")]
    DriverNotRunning,
}

impl Error {
    /// The HTTP status code, if this error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Http(err) => err.status(),
            Self::Core(err) => err.status(),
            Self::Unavailable(err) => err.status(),
            _ => None,
        }
    }

    /// `true` for `401 Unauthorized`: the credential is wrong, or cannot read
    /// this project's flags.
    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(StatusCode::UNAUTHORIZED)
    }

    /// `true` if no credentials are configured: no SDK key and no Vercel
    /// OIDC token.
    pub fn is_missing_credentials(&self) -> bool {
        match self {
            Self::Core(err) => err.is_missing_credentials(),
            Self::Unavailable(err) => err.is_missing_credentials(),
            _ => false,
        }
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            Self::Unavailable(err) => err.is_timeout(),
            _ => false,
        }
    }
}
