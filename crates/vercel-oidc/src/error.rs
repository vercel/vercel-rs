//! The crate's error type.

use std::borrow::Cow;

use http::StatusCode;

/// A `Result` alias with this crate's [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why no OIDC token could be found or used. Messages name the fix (for
/// example `vercel link` or `vercel env pull`), never a token value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No source had a usable token, and retrying will not help: nothing is
    /// configured, or the Vercel CLI login is missing, expired or rejected.
    #[error("no Vercel OIDC token: {0}")]
    Missing(Cow<'static, str>),

    /// A token was found but is not a well-formed JWT.
    #[error("invalid Vercel OIDC token: {0}")]
    Invalid(Cow<'static, str>),

    /// Minting a token from the Vercel CLI login failed for now (an
    /// unusable response, or a recent failure still throttling it); a later
    /// lookup may succeed.
    #[error("failed to refresh the Vercel OIDC token: {0}")]
    Refresh(Cow<'static, str>),

    /// A received token failed verification (feature `verify`): it is
    /// malformed, its signature or issuer is wrong, it has expired, or a
    /// claim does not match what was expected.
    #[error("the Vercel OIDC token failed verification: {0}")]
    Verification(Cow<'static, str>),

    /// Vercel's signing keys could not be fetched (feature `verify`), so a
    /// received token could not be checked either way: the token may well be
    /// valid. Transient; a server should answer 503, not 401.
    #[error("Vercel's signing keys are unavailable: {0}")]
    KeysUnavailable(Cow<'static, str>),

    /// Shared plumbing failed: HTTP, an API error response, configuration.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    /// `true` if no credentials are available at all, as opposed to a
    /// transient failure; retrying will not help.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Missing(_))
    }

    /// `true` if the failure is temporary and the same call may succeed
    /// later: a failed refresh, unavailable signing keys, or a transport
    /// error, timeout, 429 or 5xx from a Vercel service. `false` for missing
    /// credentials, invalid or rejected tokens, and configuration errors.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Refresh(_) | Self::KeysUnavailable(_) => true,
            Self::Core(vercel_core::Error::CredentialsUnavailable(_)) => true,
            Self::Core(err) => {
                matches!(err, vercel_core::Error::Http(err) if vercel_core::retry::is_transient(err))
                    || err.status().is_some_and(|status| {
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
                    })
            }
            _ => false,
        }
    }

    /// The HTTP status, if the error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Core(err) => err.status(),
            _ => None,
        }
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&vercel_core::ApiError> {
        match self {
            Self::Core(err) => err.as_api_error(),
            _ => None,
        }
    }

    pub(crate) fn missing(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Missing(message.into())
    }
}

/// How callers that see only vercel-core's error (through `TokenProvider`)
/// tell the kinds apart: missing credentials stay missing, a failed refresh
/// is retryable `CredentialsUnavailable` carrying this error as its source.
impl From<Error> for vercel_core::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Core(err) => err,
            Error::Missing(message) => vercel_core::Error::missing_credentials(message),
            err @ (Error::Refresh(_) | Error::KeysUnavailable(_)) => {
                vercel_core::Error::credentials_unavailable(err)
            }
            // Only `Claims::decode` and verification report these: the
            // chain passes tokens it cannot decode on as they are.
            err @ (Error::Invalid(_) | Error::Verification(_)) => {
                vercel_core::Error::config(err.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    // @lat: [[tests#vercel-oidc#Refresh failures stay retryable through vercel-core]]
    #[test]
    fn refresh_failures_stay_retryable_through_vercel_core() {
        let core: vercel_core::Error = Error::Refresh("the response is too large".into()).into();
        assert!(
            matches!(core, vercel_core::Error::CredentialsUnavailable(_)),
            "{core:?}"
        );
        let source = core.source().unwrap();
        assert!(source.to_string().contains("too large"), "{source}");
        let core: vercel_core::Error = Error::missing("run `vercel login`").into();
        assert!(matches!(core, vercel_core::Error::MissingCredentials(_)));
    }
}
