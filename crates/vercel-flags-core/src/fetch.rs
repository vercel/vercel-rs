//! `GET /v1/datafile`, retried through vercel-core's [`RetryPolicy`].

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use vercel_core::ApiError;
use vercel_core::retry::{self, RetryDecision};

use crate::client::Inner;
use crate::request::RequestInfo;
use crate::{Datafile, Error, Result};

/// Largest datafile accepted; real ones are far smaller.
pub(crate) const MAX_DATAFILE_BYTES: usize = 128 * 1024 * 1024;
/// Error bodies are truncated to this size before parsing.
const MAX_ERROR_BYTES: usize = 64 * 1024;

pub(crate) const VERCEL_ENV: HeaderName = HeaderName::from_static("x-vercel-env");
pub(crate) const SOURCE_PROJECT: HeaderName = HeaderName::from_static("x-vercel-flags-project-id");

impl Inner {
    /// Headers every Vercel Flags request carries, besides authorization.
    pub(crate) fn base_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, self.user_agent.clone());
        if let Some(env) = &self.vercel_env {
            headers.insert(VERCEL_ENV, env.clone());
        }
        if let Some(project) = &self.source_project {
            headers.insert(SOURCE_PROJECT, project.clone());
        }
        headers
    }

    /// Fetches the current datafile.
    pub(crate) async fn fetch_datafile(&self, request: Option<&RequestInfo>) -> Result<Datafile> {
        let url = self.endpoint("/v1/datafile");
        let headers = self.base_headers();
        let body = self
            .send_with_retries(
                |token| {
                    self.http
                        .get(url.clone())
                        .headers(headers.clone())
                        .bearer_auth(token.expose())
                },
                request,
                MAX_DATAFILE_BYTES,
            )
            .await?;
        Datafile::from_json(&body)
    }

    /// Sends a request built by `build` (given a fresh token per attempt)
    /// with the client's retry policy; returns the successful body.
    pub(crate) async fn send_with_retries(
        &self,
        build: impl Fn(&vercel_core::Token) -> reqwest::RequestBuilder,
        request: Option<&RequestInfo>,
        limit: usize,
    ) -> Result<Vec<u8>> {
        self.retry
            .clone()
            .run(
                |_attempt| {
                    let build = &build;
                    async move {
                        // One deadline per attempt covers the credential, the
                        // request and its body; only missing credentials are final.
                        let deadline = tokio::time::Instant::now() + self.timeout;
                        let token =
                            match tokio::time::timeout_at(deadline, self.auth.token(request)).await
                            {
                                Ok(Ok(token)) => token,
                                Ok(Err(err)) if err.is_missing_credentials() => {
                                    return Err(Failure::Stop(err));
                                }
                                Ok(Err(err)) => return Err(Failure::Retry(err)),
                                Err(_) => return Err(Failure::Retry(Error::CredentialTimeout)),
                            };
                        let left = deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .max(Duration::from_millis(1));
                        let response = build(&token).timeout(left).send().await.map_err(|err| {
                            let retry = retry::is_transient(&err);
                            let err = Error::from(err);
                            if retry {
                                Failure::Retry(err)
                            } else {
                                Failure::Stop(err)
                            }
                        })?;
                        let status = response.status();
                        if status.is_success() {
                            return read_limited(response, limit, true)
                                .await
                                .map_err(Failure::from_read);
                        }
                        let headers = response.headers().clone();
                        let body = read_limited(response, MAX_ERROR_BYTES, false)
                            .await
                            .map_err(Failure::from_read)?;
                        let err = api_error(status, &headers, &body);
                        Err(match status {
                            StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(&headers) {
                                Some(delay) => Failure::RetryAfter(err, delay),
                                None => Failure::Retry(err),
                            },
                            StatusCode::REQUEST_TIMEOUT => Failure::Retry(err),
                            status if status.is_server_error() => Failure::Retry(err),
                            _ => Failure::Stop(err),
                        })
                    }
                },
                Failure::decision,
            )
            .await
            .map_err(Failure::into_error)
    }

    pub(crate) fn endpoint(&self, path: &str) -> reqwest::Url {
        let mut url = self.api_url.clone();
        let joined = format!("{}{path}", url.path().trim_end_matches('/'));
        url.set_path(&joined);
        url
    }
}

pub(crate) fn api_error(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Error {
    Error::Core(ApiError::from_parts(status, headers, body).into())
}

/// A failed attempt and whether to retry it: transport failures, `408` and
/// `5xx` retry, as do credential failures other than missing credentials;
/// `429` waits for its `Retry-After`; `401`, other `4xx` and missing
/// credentials stop.
// @lat: [[flags#Crates#Core Crate#Retries]]
pub(crate) enum Failure {
    Retry(Error),
    RetryAfter(Error, Duration),
    Stop(Error),
}

impl Failure {
    fn decision(&self) -> RetryDecision {
        match self {
            Self::Retry(_) => RetryDecision::Retry,
            Self::RetryAfter(_, delay) => RetryDecision::RetryAfter(*delay),
            Self::Stop(_) => RetryDecision::Stop,
        }
    }

    fn into_error(self) -> Error {
        match self {
            Self::Retry(err) | Self::RetryAfter(err, _) | Self::Stop(err) => err,
        }
    }

    /// A body cut off mid-read is transient; an oversized one is not.
    fn from_read(err: Error) -> Self {
        match &err {
            Error::Core(vercel_core::Error::Http(http)) if retry::is_transient(http) => {
                Self::Retry(err)
            }
            _ => Self::Stop(err),
        }
    }
}

/// Reads a body up to `limit` bytes; past it, an error (or truncation for
/// error bodies, which are only parsed for their message).
pub(crate) async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
    strict: bool,
) -> Result<Vec<u8>> {
    if strict
        && response
            .content_length()
            .is_some_and(|len| len > limit as u64)
    {
        return Err(Error::ResponseTooLarge { limit });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            if strict {
                return Err(Error::ResponseTooLarge { limit });
            }
            body.extend_from_slice(chunk.get(..limit - body.len()).unwrap_or_default());
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `HeaderValue` for a non-secret configuration string.
pub(crate) fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::try_from(value).map_err(|_| {
        Error::Core(vercel_core::Error::config(format!(
            "invalid header value: {value:?}"
        )))
    })
}
