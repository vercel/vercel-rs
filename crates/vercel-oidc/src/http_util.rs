//! Sending requests with retries and reading bounded bodies.

use http::StatusCode;
use secrecy::zeroize::Zeroizing;
use vercel_core::RetryPolicy;
use vercel_core::retry::{RetryDecision, is_transient, retry_after};

use crate::{Error, Result};

/// Largest response body buffered.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// A failed attempt: a transport error, or an answer worth retrying.
enum Failure {
    Transport(reqwest::Error),
    Status(reqwest::Response),
}

/// Sends the request `build` creates, retrying transport failures, 429 and
/// 5xx answers. Returns the last response, successful or not.
pub(crate) async fn send(
    retry: &RetryPolicy,
    build: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response> {
    let result = retry
        .run(
            |_| {
                let request = build().send();
                async move {
                    match request.await {
                        Ok(response) if retryable(response.status()) => {
                            Err(Failure::Status(response))
                        }
                        Ok(response) => Ok(response),
                        Err(err) => Err(Failure::Transport(err)),
                    }
                }
            },
            |failure| match failure {
                Failure::Status(response) => retry_after(response.headers())
                    .map_or(RetryDecision::Retry, RetryDecision::RetryAfter),
                Failure::Transport(err) if is_transient(err) => RetryDecision::Retry,
                Failure::Transport(_) => RetryDecision::Stop,
            },
        )
        .await;
    match result {
        Ok(response) | Err(Failure::Status(response)) => Ok(response),
        Err(Failure::Transport(err)) => Err(err.into()),
    }
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Buffers a response body, refusing more than 1 MiB. The buffer is wiped on
/// drop: token responses hold credentials.
pub(crate) async fn read_capped(mut response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Error::Core(vercel_core::Error::config(
                "response body is too large",
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `"<code> <reason>"` for error messages.
pub(crate) fn status_text(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {reason}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    }
}
