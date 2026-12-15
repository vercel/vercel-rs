//! The Runtime Cache [`enum@Error`] type.

use std::borrow::Cow;

use http::StatusCode;

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the Runtime Cache client.
///
/// A cache miss is not an error: [`get`](crate::RuntimeCacheClient::get)
/// returns `Ok(None)`. Every failure is returned, so callers can tell an
/// outage from a miss and decide for themselves whether to treat it as one.
///
/// ```no_run
/// # async fn run(cache: vercel_runtime_cache::RuntimeCacheClient) -> vercel_runtime_cache::Result<()> {
/// let value = match cache.get::<String>("greeting").await {
///     Ok(Some(value)) => value,
///     Ok(None) => "computed".to_owned(),
///     Err(err) if err.is_timeout() => "computed".to_owned(),
///     Err(err) => return Err(err),
/// };
/// # drop(value); Ok(()) }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An argument was rejected before any request was sent: a tag with a
    /// comma, or a tag or display name that is not a valid header value.
    #[error("invalid input: {0}")]
    InvalidInput(Cow<'static, str>),

    /// The service answered with an unexpected status. The body is not kept:
    /// the service is internal and its errors carry nothing actionable.
    #[error("unexpected HTTP status {status} from Runtime Cache")]
    Status {
        /// The response status.
        status: StatusCode,
    },

    /// A value could not be encoded as JSON, or a cached value did not
    /// decode as the requested type.
    #[error("JSON error: {0}")]
    Json(#[source] serde_json::Error),

    /// A cached value exceeded the client's
    /// [`max_entry_size`](crate::RuntimeCacheClientBuilder::max_entry_size).
    #[error("cached value exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },

    /// The request could not be sent, timed out, or its response could not
    /// be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// Runtime Cache is not available here (its environment variables are
    /// missing or invalid), or another configuration error from the shared
    /// plumbing.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    pub(crate) fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidInput(message.into())
    }

    /// The HTTP status code, if this error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status } => Some(*status),
            Self::Http(err) => err.status(),
            _ => None,
        }
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            _ => false,
        }
    }
}
