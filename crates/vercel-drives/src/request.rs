//! The one path every Drives API call takes: credentials, scope, headers,
//! retries, bounded body reads and JSON decoding.

use std::time::Duration;

use http::{HeaderMap, Method, StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use vercel_core::ApiError;
use vercel_core::retry::{self, RetryDecision};

use crate::{DriveClient, Error, Result};

/// Successful responses are small metadata; a list page holds at most 50 Drives.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// A server asking to wait longer than this is not retried, as in vercel-py.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(20);

/// Where the project a request is scoped to goes: the API takes it in the
/// body of get-or-create and in the query of everything else.
#[derive(Clone, Copy)]
pub(crate) enum ProjectIn {
    Query,
    Body,
}

pub(crate) struct ApiCall {
    method: Method,
    /// Path segments after `/v1/drives`, each percent-encoded as one segment.
    segments: Vec<String>,
    query: Vec<(&'static str, String)>,
    body: Option<Map<String, Value>>,
    project: ProjectIn,
    timeout: Option<Duration>,
}

impl ApiCall {
    pub(crate) fn new(method: Method, segments: impl IntoIterator<Item = String>) -> Self {
        Self {
            method,
            segments: segments.into_iter().collect(),
            query: Vec::new(),
            body: None,
            project: ProjectIn::Query,
            timeout: None,
        }
    }

    pub(crate) fn query(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    pub(crate) fn body(mut self, body: Map<String, Value>, project: ProjectIn) -> Self {
        self.body = Some(body);
        self.project = project;
        self
    }

    pub(crate) fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }
}

/// A Drive name in a path must be one segment: URL resolution would drop an
/// empty segment and resolve `.` and `..`, reaching another route.
pub(crate) fn check_name(name: &str, what: &str) -> Result<()> {
    if matches!(name.trim(), "" | "." | "..") {
        return Err(Error::invalid_input(format!(
            "{what} {name:?} is not a valid Drive name"
        )));
    }
    Ok(())
}

impl DriveClient {
    /// Sends `call` with retries and decodes the JSON body of the first
    /// successful response, also returning its status.
    pub(crate) async fn call<T: DeserializeOwned>(&self, call: ApiCall) -> Result<(StatusCode, T)> {
        let inner = std::sync::Arc::clone(&self.inner);
        let credentials = self.credentials().await?;

        let mut url = inner.drives_url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.extend(&call.segments);
        }
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("teamId", credentials.team_id());
            if let ProjectIn::Query = call.project {
                query.append_pair("projectId", credentials.project_id());
            }
            for (name, value) in &call.query {
                query.append_pair(name, value);
            }
        }
        let body = call
            .body
            .map(|mut body| {
                if let ProjectIn::Body = call.project {
                    body.insert("projectId".into(), credentials.project_id().into());
                }
                serde_json::to_vec(&body).map_err(Error::Decode)
            })
            .transpose()?;
        let timeout = call.timeout.or(inner.timeout);

        let (status, bytes) = inner
            .retry
            .run(
                |_attempt| {
                    let mut request = inner
                        .http
                        .request(call.method.clone(), url.clone())
                        .bearer_auth(credentials.token().expose())
                        .header(header::USER_AGENT, inner.user_agent.clone())
                        .header(header::ACCEPT, "application/json");
                    if let Some(body) = &body {
                        request = request
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(body.clone());
                    }
                    if let Some(timeout) = timeout {
                        request = request.timeout(timeout);
                    }
                    send_once(request)
                },
                |failure: &Failure| failure.decision,
            )
            .await
            .map_err(|failure| failure.error)?;
        let value = serde_json::from_slice(&bytes).map_err(Error::Decode)?;
        Ok((status, value))
    }
}

/// A failed attempt and whether to retry it.
struct Failure {
    error: Error,
    decision: RetryDecision,
}

impl Failure {
    fn stop(error: impl Into<Error>) -> Self {
        Self {
            error: error.into(),
            decision: RetryDecision::Stop,
        }
    }

    fn transport(error: reqwest::Error) -> Self {
        let decision = match retry::is_transient(&error) {
            true => RetryDecision::Retry,
            false => RetryDecision::Stop,
        };
        Self {
            error: Error::Http(error),
            decision,
        }
    }
}

async fn send_once(request: reqwest::RequestBuilder) -> Result<(StatusCode, Vec<u8>), Failure> {
    let mut response = request.send().await.map_err(Failure::transport)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Failure::transport)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Failure::stop(Error::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            }));
        }
        body.extend_from_slice(&chunk);
    }
    if status.is_success() {
        return Ok((status, body));
    }
    let headers = response.headers();
    Err(Failure {
        decision: retry_decision(status, headers),
        error: ApiError::from_parts(status, headers, &body).into(),
    })
}

// @lat: [[drives#Retries]]
/// `429` and `5xx` are retried, mutations included. A `429` waits for a
/// numeric `Retry-After` up to 20 s; one asking for longer is returned at
/// once.
fn retry_decision(status: StatusCode, headers: &HeaderMap) -> RetryDecision {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return match retry::retry_after(headers) {
            Some(delay) if delay > MAX_RETRY_AFTER => RetryDecision::Stop,
            Some(delay) if !delay.is_zero() => RetryDecision::RetryAfter(delay),
            _ => RetryDecision::Retry,
        };
    }
    match status.is_server_error() {
        true => RetryDecision::Retry,
        false => RetryDecision::Stop,
    }
}
