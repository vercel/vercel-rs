//! The one path every Sandbox API call takes: credentials, scope, headers,
//! retries, bounded body reads and JSON decoding.

use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, Method, StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use vercel_core::ApiError;
use vercel_core::credentials::ProjectCredentials;
use vercel_core::retry::{self, RetryDecision};

use crate::{Error, Result, SandboxClient};

/// Successful responses are metadata; a list page holds at most 50 sandboxes.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// A server asking to wait longer than this is not retried, as in vercel-py.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(20);

/// Where the project a request is scoped to goes. The API is not uniform:
/// listings take `project`, calls on one sandbox `projectId`, and calls on a
/// session nothing. A query's project is the credentials' own unless one is
/// given.
#[derive(Clone)]
enum ProjectIn {
    Nowhere,
    /// `?projectId=`.
    Query(Option<String>),
    /// `?project=`.
    ListQuery(Option<String>),
}

pub(crate) struct ApiCall {
    method: Method,
    /// Path segments after the API URL, each percent-encoded as one segment.
    segments: Vec<String>,
    query: Vec<(&'static str, String)>,
    body: Option<Map<String, Value>>,
    project_in: ProjectIn,
}

impl ApiCall {
    pub(crate) fn new<S: Into<String>>(
        method: Method,
        segments: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            method,
            segments: segments.into_iter().map(Into::into).collect(),
            query: Vec::new(),
            body: None,
            project_in: ProjectIn::Nowhere,
        }
    }

    /// Scopes the call to `project` (or the credentials' own) with
    /// `?projectId=`.
    pub(crate) fn project_id(mut self, project: Option<String>) -> Self {
        self.project_in = ProjectIn::Query(project);
        self
    }

    /// Scopes a listing to `project` (or the credentials' own) with
    /// `?project=`.
    pub(crate) fn list_project(mut self, project: Option<String>) -> Self {
        self.project_in = ProjectIn::ListQuery(project);
        self
    }

    pub(crate) fn query(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    pub(crate) fn body(mut self, body: Map<String, Value>) -> Self {
        self.body = Some(body);
        self
    }
}

/// A name in a path must be one segment: URL resolution would drop an empty
/// segment and resolve `.` and `..`, reaching another route.
pub(crate) fn check_name(name: &str, what: &str) -> Result<()> {
    if matches!(name.trim(), "" | "." | "..") {
        return Err(Error::invalid_input(format!(
            "{what} {name:?} cannot be used in a request path"
        )));
    }
    Ok(())
}

impl SandboxClient {
    /// Sends `call` with the client's credentials.
    pub(crate) async fn call<T: DeserializeOwned>(&self, call: ApiCall) -> Result<T> {
        let credentials = self.credentials().await?;
        self.call_as(&credentials, call).await
    }

    /// Sends `call` with retries and decodes the JSON body of the first
    /// successful response.
    pub(crate) async fn call_as<T: DeserializeOwned>(
        &self,
        credentials: &ProjectCredentials,
        call: ApiCall,
    ) -> Result<T> {
        let inner = Arc::clone(&self.inner);

        let mut url = inner.api_url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(&call.segments);
        }
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("teamId", credentials.team_id());
            match &call.project_in {
                ProjectIn::Query(project) => {
                    let project = project.as_deref().unwrap_or(credentials.project_id());
                    query.append_pair("projectId", project);
                }
                ProjectIn::ListQuery(project) => {
                    let project = project.as_deref().unwrap_or(credentials.project_id());
                    query.append_pair("project", project);
                }
                ProjectIn::Nowhere => {}
            }
            for (name, value) in &call.query {
                query.append_pair(name, value);
            }
        }
        let body = call
            .body
            .map(|body| serde_json::to_vec(&body).map_err(Error::Decode))
            .transpose()?;
        let timeout = inner.timeout;

        let bytes = inner
            .retry
            .run(
                |_attempt| {
                    let mut request = inner
                        .http
                        .request(call.method.clone(), url.clone())
                        .bearer_auth(credentials.token().expose())
                        .header(header::USER_AGENT, inner.user_agent.clone())
                        .header(header::ACCEPT, "application/json")
                        .header(header::CONTENT_TYPE, "application/json");
                    if let Some(body) = &body {
                        request = request.body(body.clone());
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
        serde_json::from_slice(&bytes).map_err(Error::Decode)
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

async fn send_once(request: reqwest::RequestBuilder) -> Result<Vec<u8>, Failure> {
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
        return Ok(body);
    }
    let headers = response.headers();
    Err(Failure {
        decision: retry_decision(status, headers),
        error: ApiError::from_parts(status, headers, &body).into(),
    })
}

// @lat: [[sandbox#Wire Protocol#Retries And Timeouts]]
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
