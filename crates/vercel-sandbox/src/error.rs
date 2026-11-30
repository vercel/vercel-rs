//! The Sandbox [`enum@Error`] type.

use std::borrow::Cow;
use std::sync::Arc;

use http::StatusCode;
use vercel_core::ApiError;

use crate::Status;

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the Sandbox client.
///
/// An error response from the API is [`Error::Api`], keeping its status,
/// code, message and body; a missing sandbox is a `404`
/// ([`is_not_found`](Self::is_not_found)).
///
/// ```no_run
/// # async fn run(sandboxes: vercel_sandbox::SandboxClient) -> vercel_sandbox::Result<()> {
/// match sandboxes.get("preview").await {
///     Ok(sandbox) => println!("{:?}", sandbox.info().status),
///     Err(err) if err.is_not_found() => println!("no such sandbox"),
///     Err(err) => return Err(err),
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An argument was rejected before any request was sent (e.g. an empty
    /// sandbox name, or overlapping mount paths).
    #[error("invalid input: {0}")]
    InvalidInput(Cow<'static, str>),

    /// The Sandbox API answered with an error status.
    #[error(transparent)]
    Api(Box<ApiError>),

    /// A new sandbox stopped or failed before it was running.
    #[error("sandbox {name:?} is {status} instead of running")]
    NotRunning {
        /// The sandbox's name.
        name: String,
        /// The status it reached.
        status: Status,
    },

    /// A successful response body did not match the expected shape.
    #[error("failed to decode response body: {0}")]
    Decode(#[source] serde_json::Error),

    /// A successful response was well-formed but not what the request asked
    /// for, such as a different session than the one stopped.
    #[error("unexpected Sandbox API response: {0}")]
    UnexpectedResponse(Cow<'static, str>),

    /// A response body exceeded the size the client is willing to buffer.
    #[error("response body exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },

    /// The request could not be sent or the response could not be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// Configuration, credential or TLS errors from the shared plumbing.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),

    /// The failure of a resume that several callers were waiting on: each
    /// gets the same error. The predicates and accessors below see through
    /// it.
    #[error(transparent)]
    Shared(Arc<Error>),
}

impl Error {
    pub(crate) fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub(crate) fn unexpected(message: impl Into<Cow<'static, str>>) -> Self {
        Self::UnexpectedResponse(message.into())
    }

    fn root(&self) -> &Self {
        let mut error = self;
        while let Self::Shared(inner) = error {
            error = inner;
        }
        error
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&ApiError> {
        match self.root() {
            Self::Api(api) => Some(api),
            Self::Core(err) => err.as_api_error(),
            _ => None,
        }
    }

    /// The HTTP status code, if this error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self.root() {
            Self::Http(err) => err.status(),
            Self::Core(err) => err.status(),
            _ => self.api_error().map(|api| api.status),
        }
    }

    /// The API's machine-readable error code, such as `"sandbox_stopped"`.
    pub fn code(&self) -> Option<&str> {
        self.api_error()?.code.as_deref()
    }

    /// `true` if the sandbox, session or fork source does not exist.
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(StatusCode::NOT_FOUND)
    }

    // @lat: [[sandbox#Wire Protocol#Errors And Lifecycle]]
    /// `true` if the session the request was for is stopped, stopping or
    /// being snapshotted: a `410`, or one of the codes `sandbox_stopped`,
    /// `sandbox_stopping` and `sandbox_snapshotting`.
    ///
    /// Operations on a [`Sandbox`](crate::Sandbox) resume it and try once
    /// more before returning this; operations on a
    /// [`Session`](crate::Session) return it at once.
    pub fn is_session_gone(&self) -> bool {
        let Some(api) = self.api_error() else {
            return false;
        };
        match api.code.as_deref() {
            Some("sandbox_stream_closed") => false,
            Some("sandbox_stopped" | "sandbox_stopping" | "sandbox_snapshotting") => true,
            _ => api.status == StatusCode::GONE,
        }
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self.root() {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            _ => false,
        }
    }

    /// `true` if no credentials were configured or found in the environment.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self.root(), Self::Core(err) if err.is_missing_credentials())
    }
}

impl From<ApiError> for Error {
    fn from(api: ApiError) -> Self {
        Self::Api(Box::new(api))
    }
}
