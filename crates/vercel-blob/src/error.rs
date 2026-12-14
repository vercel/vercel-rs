//! The Blob [`enum@Error`] type and how API errors map onto it.

use std::borrow::Cow;
use std::time::Duration;

use http::{HeaderMap, StatusCode};
use vercel_core::ApiError;
use vercel_core::retry::{RetryDecision, is_transient};

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the Blob client.
///
/// API failures are mapped from the service's error code onto a variant, the
/// same mapping Vercel's other Blob SDKs use. Each API variant carries the
/// [`ApiError`] (status, raw code, message and `x-vercel-id` request id).
///
/// ```no_run
/// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
/// match client.head("reports/missing.csv").await {
///     Ok(meta) => println!("{} bytes", meta.size),
///     Err(err) if err.is_not_found() => println!("no such blob"),
///     Err(err) => return Err(err),
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An argument was rejected before any request was sent (e.g. an empty or
    /// too long pathname).
    #[error("invalid input: {0}")]
    InvalidInput(Cow<'static, str>),

    /// The store has been suspended (`store_suspended`).
    #[error("this store has been suspended")]
    StoreSuspended(#[source] Box<ApiError>),

    /// The token is not valid for this resource (`forbidden`).
    #[error("access denied, provide a valid token for this resource")]
    Forbidden(#[source] Box<ApiError>),

    /// The upload's content type is not allowed by the client token
    /// (`content_type_not_allowed`).
    #[error("content type mismatch: {}", .0.message)]
    ContentTypeNotAllowed(#[source] Box<ApiError>),

    /// The pathname does not match the one in the client token
    /// (`client_token_pathname_mismatch`).
    #[error(
        "pathname mismatch: {}; check that the pathname matches the one in the client token",
        .0.message
    )]
    PathnameMismatch(#[source] Box<ApiError>),

    /// The client token has expired (`client_token_expired`).
    #[error("client token has expired")]
    ClientTokenExpired(#[source] Box<ApiError>),

    /// The body exceeds the allowed size (`file_too_large`).
    #[error("file is too large: {}", .0.message)]
    FileTooLarge(#[source] Box<ApiError>),

    /// A streamed transfer (a file or stream upload in one request, or a
    /// download) went this long without progress: no bytes sent or received,
    /// or no response. Steady transfers may take longer than the timeout.
    #[error("no progress for {0:?}")]
    Timeout(std::time::Duration),

    /// The blob does not exist (`not_found`, or `404` from the blob URL).
    #[error("the requested blob does not exist")]
    NotFound(#[source] Box<ApiError>),

    /// The store does not exist (`store_not_found`).
    #[error("this store does not exist")]
    StoreNotFound(#[source] Box<ApiError>),

    /// The request was malformed (`bad_request`).
    #[error("bad request: {}", .0.message)]
    BadRequest(#[source] Box<ApiError>),

    /// The service is temporarily unavailable (`service_unavailable`).
    /// Retried automatically before being returned.
    #[error("the blob service is currently not available, please try again")]
    ServiceUnavailable(#[source] Box<ApiError>),

    /// Too many requests (`rate_limited`); see [`Error::retry_after`].
    #[error("too many requests, lower the number of concurrent requests{}", retry_hint(*.retry_after))]
    RateLimited {
        /// The server's `Retry-After` delay, if it sent one.
        retry_after: Option<Duration>,
        /// The API response.
        #[source]
        source: Box<ApiError>,
    },

    /// Any other API failure, including unrecognised error codes.
    #[error(transparent)]
    Api(Box<ApiError>),

    /// A successful response was not JSON.
    #[error("unexpected response content type: {}", .0.as_deref().unwrap_or("<missing>"))]
    UnexpectedContentType(Option<String>),

    /// A successful response body did not match the expected shape.
    #[error("failed to decode response body: {0}")]
    Decode(#[source] serde_json::Error),

    /// A response body exceeded the size the client is willing to buffer.
    #[error("response body exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },

    /// Reading the upload body (a file, stream or reader) failed. Not retried:
    /// the source decides whether it can be read again.
    #[error("failed to read the upload body: {0}")]
    Body(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// Writing a download to disk failed ([`GetBlob::save_to`](crate::GetBlob::save_to)).
    #[error("file error: {0}")]
    Io(#[source] std::io::Error),

    /// The request could not be sent or the response could not be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// Configuration, credential or TLS errors from the shared plumbing.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

fn retry_hint(retry_after: Option<Duration>) -> String {
    match retry_after {
        Some(delay) if !delay.is_zero() => format!(" (try again in {} seconds)", delay.as_secs()),
        _ => String::new(),
    }
}

impl Error {
    pub(crate) fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidInput(message.into())
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&ApiError> {
        match self {
            Self::StoreSuspended(api)
            | Self::Forbidden(api)
            | Self::ContentTypeNotAllowed(api)
            | Self::PathnameMismatch(api)
            | Self::ClientTokenExpired(api)
            | Self::FileTooLarge(api)
            | Self::NotFound(api)
            | Self::StoreNotFound(api)
            | Self::BadRequest(api)
            | Self::ServiceUnavailable(api)
            | Self::Api(api)
            | Self::RateLimited { source: api, .. } => Some(api),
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

    /// `true` if the blob does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            Self::Timeout(_) => true,
            _ => false,
        }
    }

    /// `true` if no token was configured or found in the environment.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Core(vercel_core::Error::MissingCredentials(_)))
    }

    /// The server's `Retry-After` delay for [`Error::RateLimited`].
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    // @lat: [[blob#Errors]]
    /// Maps a non-success response onto a variant.
    ///
    /// Mirrors the other Blob SDKs: a missing code means `unknown_error`, and
    /// some codes are inferred from the message text.
    pub(crate) fn from_response(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Self {
        let api = Box::new(ApiError::from_parts(status, headers, body));
        match effective_code(&api) {
            "store_suspended" => Self::StoreSuspended(api),
            "forbidden" => Self::Forbidden(api),
            "content_type_not_allowed" => Self::ContentTypeNotAllowed(api),
            "client_token_pathname_mismatch" => Self::PathnameMismatch(api),
            "client_token_expired" => Self::ClientTokenExpired(api),
            "file_too_large" => Self::FileTooLarge(api),
            "not_found" => Self::NotFound(api),
            "store_not_found" => Self::StoreNotFound(api),
            "bad_request" => Self::BadRequest(api),
            "service_unavailable" => Self::ServiceUnavailable(api),
            "rate_limited" => Self::RateLimited {
                retry_after: vercel_core::retry::retry_after(headers),
                source: api,
            },
            _ => Self::Api(api),
        }
    }

    // @lat: [[blob#Retries]]
    /// The retry classifier for Blob API requests: transport failures and the
    /// `unknown_error`, `service_unavailable` and `internal_server_error` codes
    /// are retried; everything else (including `rate_limited`) is not.
    pub(crate) fn retry_decision(&self) -> RetryDecision {
        let retry = match self {
            Self::Http(err) => is_transient(err),
            // Like reqwest's own timeouts, a stall is transient.
            Self::ServiceUnavailable(_) | Self::Timeout(_) => true,
            Self::Api(api) => matches!(
                effective_code(api),
                "unknown_error" | "internal_server_error"
            ),
            _ => false,
        };
        if retry {
            RetryDecision::Retry
        } else {
            RetryDecision::Stop
        }
    }
}

/// The error code the other Blob SDKs act on: the server's code, defaulting
/// to `unknown_error`, overridden by well-known message texts.
fn effective_code(api: &ApiError) -> &str {
    let message = api.message.as_str();
    // Only an actual `message` field counts; `ApiError` falls back to the raw
    // body text, which the other SDKs never inspect.
    let has_message = api
        .body
        .as_ref()
        .and_then(|body| body.get("error"))
        .and_then(|error| error.get("message"))
        .is_some();
    if has_message {
        if message.contains("contentType") && message.contains("is not allowed") {
            return "content_type_not_allowed";
        }
        if message.contains("\"pathname\"") && message.contains("does not match the token payload")
        {
            return "client_token_pathname_mismatch";
        }
        if message == "Token expired" {
            return "client_token_expired";
        }
        if message.contains("the file length cannot be greater than") {
            return "file_too_large";
        }
    }
    match api.code.as_deref() {
        Some(code) if !code.is_empty() => code,
        _ => "unknown_error",
    }
}

impl From<vercel_core::transfer::Stalled> for Error {
    fn from(stalled: vercel_core::transfer::Stalled) -> Self {
        Self::Timeout(stalled.0)
    }
}

impl From<vercel_core::transfer::SizeChanged> for Error {
    fn from(err: vercel_core::transfer::SizeChanged) -> Self {
        Self::Body(Box::new(std::io::Error::other(err)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(status: u16, body: &str) -> Error {
        Error::from_response(
            StatusCode::from_u16(status).unwrap(),
            &HeaderMap::new(),
            body.as_bytes(),
        )
    }

    fn api_body(code: &str, message: &str) -> String {
        serde_json::json!({ "error": { "code": code, "message": message } }).to_string()
    }

    #[test]
    fn maps_codes_to_variants() {
        type Check = fn(&Error) -> bool;
        let cases: [(&str, Check); 10] = [
            ("store_suspended", |e| matches!(e, Error::StoreSuspended(_))),
            ("forbidden", |e| matches!(e, Error::Forbidden(_))),
            ("not_found", |e| matches!(e, Error::NotFound(_))),
            ("store_not_found", |e| matches!(e, Error::StoreNotFound(_))),
            ("bad_request", |e| matches!(e, Error::BadRequest(_))),
            ("service_unavailable", |e| {
                matches!(e, Error::ServiceUnavailable(_))
            }),
            ("file_too_large", |e| matches!(e, Error::FileTooLarge(_))),
            ("client_token_expired", |e| {
                matches!(e, Error::ClientTokenExpired(_))
            }),
            ("rate_limited", |e| matches!(e, Error::RateLimited { .. })),
            ("something_new", |e| matches!(e, Error::Api(_))),
        ];
        for (code, check) in cases {
            let err = map(400, &api_body(code, "msg"));
            assert!(check(&err), "{code} mapped to {err:?}");
            assert_eq!(err.api_error().unwrap().code.as_deref(), Some(code));
        }
    }

    #[test]
    fn infers_codes_from_messages() {
        let err = map(
            400,
            &api_body("bad_request", "contentType text/html is not allowed"),
        );
        assert!(matches!(err, Error::ContentTypeNotAllowed(_)), "{err:?}");
        let err = map(
            400,
            &api_body(
                "bad_request",
                r#"the "pathname" a.txt does not match the token payload"#,
            ),
        );
        assert!(matches!(err, Error::PathnameMismatch(_)), "{err:?}");
        let err = map(403, &api_body("forbidden", "Token expired"));
        assert!(matches!(err, Error::ClientTokenExpired(_)), "{err:?}");
        let err = map(
            400,
            &api_body("bad_request", "the file length cannot be greater than 5mb"),
        );
        assert!(matches!(err, Error::FileTooLarge(_)), "{err:?}");
    }

    #[test]
    fn rate_limited_carries_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "7".parse().unwrap());
        let err = Error::from_response(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            api_body("rate_limited", "slow down").as_bytes(),
        );
        assert_eq!(err.retry_after(), Some(Duration::from_secs(7)));
        assert!(err.to_string().contains("try again in 7 seconds"), "{err}");
        assert_eq!(err.retry_decision(), RetryDecision::Stop);
    }

    #[test]
    fn classifies_retryable_codes() {
        let retried = |body: &str| map(500, body).retry_decision() == RetryDecision::Retry;
        assert!(retried(&api_body("unknown_error", "x")));
        assert!(retried(&api_body("internal_server_error", "x")));
        assert!(retried(&api_body("service_unavailable", "x")));
        assert!(
            retried("<html>bad gateway</html>"),
            "no code means unknown_error"
        );
        assert!(retried(""));
        assert!(!retried(&api_body("not_found", "x")));
        assert!(!retried(&api_body("something_new", "x")));
        assert!(!retried(&api_body("forbidden", "x")));
    }

    #[test]
    fn text_bodies_are_not_inspected_for_codes() {
        let err = map(502, "Token expired");
        assert!(matches!(err, Error::Api(_)), "{err:?}");
    }
}
