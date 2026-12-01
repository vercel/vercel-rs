//! Error types shared by every Vercel SDK crate.
//!
//! Service crates either use [`enum@Error`] directly or wrap it in their own
//! error enum with service-specific variants.

use std::borrow::Cow;
use std::fmt;

use http::{HeaderMap, StatusCode};

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors produced by the shared HTTP plumbing.
///
/// Service crates (blob, api, ...) either use this directly or wrap it in their
/// own error enum with service-specific variants.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No credential could be resolved (explicit, environment, or OIDC).
    #[error("missing credentials: {0}")]
    MissingCredentials(Cow<'static, str>),

    /// A credential source is configured but failed for now (for example a
    /// token refresh hit a network error or a 5xx); retrying may succeed.
    /// The source's own error is kept as [`source`](std::error::Error::source).
    #[error("credentials unavailable: {0}")]
    CredentialsUnavailable(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The client was configured with invalid options.
    #[error("invalid configuration: {0}")]
    Config(Cow<'static, str>),

    /// TLS could not be configured (trust store, certificates, provider).
    #[error("TLS configuration error: {0}")]
    Tls(Cow<'static, str>),

    /// The Vercel API answered with a non-success status code.
    #[error(transparent)]
    Api(Box<ApiError>),

    /// The request could not be sent or the response could not be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// A response body did not match the expected shape.
    #[error("failed to decode response body: {0}")]
    Decode(#[source] serde_json::Error),
}

impl Error {
    /// Creates an [`Error::Config`].
    pub fn config(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Config(message.into())
    }

    /// Creates an [`Error::Tls`].
    pub fn tls(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Tls(message.into())
    }

    /// Creates an [`Error::MissingCredentials`].
    pub fn missing_credentials(message: impl Into<Cow<'static, str>>) -> Self {
        Self::MissingCredentials(message.into())
    }

    /// Creates an [`Error::CredentialsUnavailable`] around the source's error.
    pub fn credentials_unavailable(
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::CredentialsUnavailable(source.into())
    }

    /// `true` if no credentials are available at all, as opposed to a
    /// transient failure; retrying will not help.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::MissingCredentials(_))
    }

    /// The HTTP status code, if this error came from an API response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Api(err) => Some(err.status),
            Self::Http(err) => err.status(),
            _ => None,
        }
    }

    /// The structured API error, if any.
    pub fn as_api_error(&self) -> Option<&ApiError> {
        match self {
            Self::Api(err) => Some(err),
            _ => None,
        }
    }

    /// `true` if the API answered `404 Not Found`.
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(StatusCode::NOT_FOUND)
    }

    /// `true` if the failure was a timeout.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Http(err) if err.is_timeout())
    }
}

impl From<ApiError> for Error {
    fn from(value: ApiError) -> Self {
        Self::Api(Box::new(value))
    }
}

/// A non-success response from a Vercel API.
///
/// Vercel APIs report errors as `{"error": {"code": "...", "message": "..."}}`;
/// both fields are extracted when present and the raw body is preserved.
#[derive(Clone)]
#[non_exhaustive]
pub struct ApiError {
    /// HTTP status code.
    pub status: StatusCode,
    /// Machine readable error code, e.g. `"not_found"` or `"forbidden"`.
    pub code: Option<String>,
    /// Human readable error message.
    pub message: String,
    /// The parsed JSON body, when the response was JSON.
    pub body: Option<serde_json::Value>,
    /// The `x-vercel-id` request id, useful when contacting support.
    pub request_id: Option<String>,
}

impl ApiError {
    /// Builds an error from the parts of an HTTP response.
    pub fn from_parts(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Self {
        let parsed: Option<serde_json::Value> = serde_json::from_slice(body).ok();
        let error_obj = parsed.as_ref().and_then(|v| v.get("error"));
        let code = error_obj
            .and_then(|e| e.get("code"))
            .and_then(|c| c.as_str())
            .map(str::to_owned);
        let message = error_obj
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|m| m.as_str())
            .map(str::to_owned)
            .or_else(|| {
                parsed
                    .as_ref()
                    .and_then(|v| v.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                let text = String::from_utf8_lossy(body);
                let text = text.trim();
                if text.is_empty() {
                    status
                        .canonical_reason()
                        .unwrap_or("unknown error")
                        .to_owned()
                } else {
                    text.chars().take(512).collect()
                }
            });
        let request_id = headers
            .get("x-vercel-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Self {
            status,
            code,
            message,
            body: parsed,
            request_id,
        }
    }
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiError")
            .field("status", &self.status)
            .field("code", &self.code)
            .field("message", &self.message)
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Vercel API error {}", self.status.as_u16())?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for ApiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_error() {
        let body = br#"{"error":{"code":"forbidden","message":"Not authorized"}}"#;
        let mut headers = HeaderMap::new();
        headers.insert("x-vercel-id", "iad1::abc".parse().unwrap());
        let err = ApiError::from_parts(StatusCode::FORBIDDEN, &headers, body);
        assert_eq!(err.code.as_deref(), Some("forbidden"));
        assert_eq!(err.message, "Not authorized");
        assert_eq!(err.request_id.as_deref(), Some("iad1::abc"));
        assert_eq!(
            err.to_string(),
            "Vercel API error 403 (forbidden): Not authorized"
        );
    }

    #[test]
    fn falls_back_to_text_body() {
        let err = ApiError::from_parts(StatusCode::BAD_GATEWAY, &HeaderMap::new(), b"upstream");
        assert_eq!(err.code, None);
        assert_eq!(err.message, "upstream");
    }

    #[test]
    fn falls_back_to_reason_phrase() {
        let err = ApiError::from_parts(StatusCode::NOT_FOUND, &HeaderMap::new(), b"");
        assert_eq!(err.message, "Not Found");
        assert!(Error::from(err).is_not_found());
    }
}
