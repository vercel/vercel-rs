//! The Drives [`enum@Error`] type.

use std::borrow::Cow;

use http::StatusCode;
use vercel_core::ApiError;

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the Drives client.
///
/// An error response from the API is [`Error::Api`], keeping its status,
/// code, message and body; a missing Drive is a `404`
/// ([`is_not_found`](Self::is_not_found)).
///
/// ```no_run
/// # async fn run(drives: vercel_drives::DriveClient) -> vercel_drives::Result<()> {
/// match drives.get("cache").await {
///     Ok(drive) => println!("{} in {}", drive.name, drive.region),
///     Err(err) if err.is_not_found() => println!("no such drive"),
///     Err(err) => return Err(err),
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An argument was rejected before any request was sent (e.g. an empty
    /// Drive name, or a page size above [`DriveClient::MAX_PAGE_SIZE`]).
    ///
    /// [`DriveClient::MAX_PAGE_SIZE`]: crate::DriveClient::MAX_PAGE_SIZE
    #[error("invalid input: {0}")]
    InvalidInput(Cow<'static, str>),

    /// The Drives API answered with an error status, such as `404` for a
    /// missing Drive or `409` for a taken name, an attached Drive or an
    /// uninitialized fork source.
    #[error(transparent)]
    Api(Box<ApiError>),

    /// A successful response body did not match the expected shape.
    #[error("failed to decode response body: {0}")]
    Decode(#[source] serde_json::Error),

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
}

impl Error {
    pub(crate) fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidInput(message.into())
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&ApiError> {
        match self {
            Self::Api(api) => Some(api),
            Self::Core(err) => err.as_api_error(),
            _ => None,
        }
    }

    /// The HTTP status code, if this error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Http(err) => err.status(),
            Self::Core(err) => err.status(),
            _ => self.api_error().map(|api| api.status),
        }
    }

    /// The API's machine-readable error code, such as `"drive_not_initialized"`.
    pub fn code(&self) -> Option<&str> {
        self.api_error()?.code.as_deref()
    }

    /// `true` if the Drive (or a fork's source) does not exist.
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(StatusCode::NOT_FOUND)
    }

    /// `true` for a `409`: the name is taken, the Drive is attached to a
    /// sandbox, or a fork's source is uninitialized; see [`code`](Self::code).
    pub fn is_conflict(&self) -> bool {
        self.status() == Some(StatusCode::CONFLICT)
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            _ => false,
        }
    }

    /// `true` if no credentials were configured or found in the environment.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Core(err) if err.is_missing_credentials())
    }
}

impl From<ApiError> for Error {
    fn from(api: ApiError) -> Self {
        Self::Api(Box::new(api))
    }
}
