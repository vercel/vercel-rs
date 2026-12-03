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

use crate::client::Inner;
use crate::{Error, Result, SandboxClient};

/// Successful responses are metadata; a list page holds at most 50 sandboxes.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// A server asking to wait longer than this is not retried, as in vercel-py.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(20);

/// reqwest's total timeout can only be replaced, not removed (a pool may set
/// one); streams and long polls replace it with this.
const NO_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The media type of a command's output stream: a CBOR Sequence.
pub(crate) const COMMAND_STREAM: &str = "application/vnd.vercel.sandbox.command-stream+cbor-seq";

/// The code the API reports when it loses its connection to the sandbox,
/// whether or not the sandbox stopped.
pub(crate) const STREAM_CLOSED: &str = "sandbox_stream_closed";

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

/// Which failed attempts are tried again.
#[derive(Clone, Copy)]
pub(crate) enum Retries {
    /// Transport failures, `429` and `5xx`, mutations included.
    Transient,
    /// As `Transient`, plus `410 sandbox_stream_closed`: reads of a command,
    /// which the API answers that way when it loses the sandbox's stream.
    Read,
    /// Only failures that show the request was not acted on: connection
    /// failures, which precede sending it, and `429`. For starting a command,
    /// which must not start twice.
    Unsent,
    /// Nothing: the streamed run, which starts a command with its first
    /// byte.
    Never,
}

pub(crate) struct ApiCall {
    method: Method,
    /// Path segments after the API URL, each percent-encoded as one segment.
    segments: Vec<String>,
    query: Vec<(&'static str, String)>,
    body: Option<Map<String, Value>>,
    project_in: ProjectIn,
    retries: Retries,
    /// No attempt timeout, for a call that may wait as long as a command runs.
    no_timeout: bool,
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
            retries: Retries::Transient,
            no_timeout: false,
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

    pub(crate) fn retries(mut self, retries: Retries) -> Self {
        self.retries = retries;
        self
    }

    /// Waits as long as the server takes: no attempt timeout.
    pub(crate) fn no_timeout(mut self) -> Self {
        self.no_timeout = true;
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
        let retries = call.retries;
        let prepared = self.prepare(credentials, call)?;
        let bytes = self
            .inner
            .retry
            .run(
                |_attempt| send_once(prepared.request(credentials, "application/json"), retries),
                |failure: &Failure| failure.decision,
            )
            .await
            .map_err(|failure| failure.error)?;
        serde_json::from_slice(&bytes).map_err(Error::Decode)
    }

    /// Sends one attempt at `call` and decodes its JSON body. A failure
    /// carries what [`Retries::Transient`] would do with it, for callers
    /// with their own retry scheme.
    pub(crate) async fn call_once<T: DeserializeOwned>(
        &self,
        call: ApiCall,
    ) -> Result<T, (Error, RetryDecision)> {
        let stop = |error: Error| (error, RetryDecision::Stop);
        let credentials = self.credentials().await.map_err(|err| stop(err.into()))?;
        let prepared = self.prepare(&credentials, call).map_err(stop)?;
        let request = prepared.request(&credentials, "application/json");
        let bytes = send_once(request, Retries::Transient)
            .await
            .map_err(|failure| (failure.error, failure.decision))?;
        serde_json::from_slice(&bytes).map_err(|err| stop(Error::Decode(err)))
    }

    /// Sends `call` with its retries, asking for a command stream with no
    /// attempt timeout, and returns the first successful response, which
    /// must be a command stream. Its body is the caller's to read.
    pub(crate) async fn open_stream(&self, call: ApiCall) -> Result<reqwest::Response> {
        let credentials = self.credentials().await?;
        let retries = call.retries;
        let prepared = self.prepare(&credentials, call.no_timeout())?;
        self.inner
            .retry
            .run(
                |_attempt| {
                    let request = prepared
                        .request(&credentials, COMMAND_STREAM)
                        .header(header::CONNECTION, "close");
                    open_once(request, retries)
                },
                |failure: &Failure| failure.decision,
            )
            .await
            .map_err(|failure| failure.error)
    }

    fn prepare(&self, credentials: &ProjectCredentials, call: ApiCall) -> Result<Prepared> {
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
        let timeout = match call.no_timeout {
            true => Some(NO_TIMEOUT),
            false => inner.timeout,
        };
        Ok(Prepared {
            inner,
            method: call.method,
            url,
            body,
            timeout,
        })
    }
}

/// A call ready to be sent, once per attempt.
struct Prepared {
    inner: Arc<Inner>,
    method: Method,
    url: reqwest::Url,
    body: Option<Vec<u8>>,
    timeout: Option<Duration>,
}

impl Prepared {
    fn request(&self, credentials: &ProjectCredentials, accept: &str) -> reqwest::RequestBuilder {
        let inner = &self.inner;
        let mut request = inner
            .http
            .request(self.method.clone(), self.url.clone())
            .bearer_auth(credentials.token().expose())
            .header(header::USER_AGENT, inner.user_agent.clone())
            .header(header::ACCEPT, accept)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(body) = &self.body {
            request = request.body(body.clone());
        }
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }
        request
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

    fn transport(error: reqwest::Error, retries: Retries) -> Self {
        let retry = match retries {
            Retries::Transient | Retries::Read => retry::is_transient(&error),
            Retries::Unsent => error.is_connect(),
            Retries::Never => false,
        };
        Self {
            error: Error::Http(error),
            decision: match retry {
                true => RetryDecision::Retry,
                false => RetryDecision::Stop,
            },
        }
    }
}

async fn read_bounded(response: &mut reqwest::Response) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| Failure::transport(err, Retries::Transient))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Failure::stop(Error::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            }));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads a body whose loss is retried only if the request may be repeated
/// once it has been sent.
async fn read_body(response: &mut reqwest::Response, retries: Retries) -> Result<Vec<u8>, Failure> {
    read_bounded(response)
        .await
        .map_err(|failure| match retries {
            Retries::Unsent | Retries::Never => Failure::stop(failure.error),
            Retries::Transient | Retries::Read => failure,
        })
}

async fn send_once(request: reqwest::RequestBuilder, retries: Retries) -> Result<Vec<u8>, Failure> {
    let mut response = request
        .send()
        .await
        .map_err(|err| Failure::transport(err, retries))?;
    let status = response.status();
    let body = read_body(&mut response, retries).await?;
    if status.is_success() {
        return Ok(body);
    }
    Err(status_failure(status, response.headers(), &body, retries))
}

/// Sends one attempt at opening a command stream, leaving the body of a
/// successful response unread.
async fn open_once(
    request: reqwest::RequestBuilder,
    retries: Retries,
) -> Result<reqwest::Response, Failure> {
    let mut response = request
        .send()
        .await
        .map_err(|err| Failure::transport(err, retries))?;
    let status = response.status();
    if !status.is_success() {
        let body = read_body(&mut response, retries).await?;
        return Err(status_failure(status, response.headers(), &body, retries));
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case(COMMAND_STREAM) {
        return Err(Failure::stop(Error::unexpected(format!(
            "a command stream of type {content_type:?}"
        ))));
    }
    Ok(response)
}

fn status_failure(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    retries: Retries,
) -> Failure {
    let error = ApiError::from_parts(status, headers, body);
    let decision = match retries {
        Retries::Read
            if status == StatusCode::GONE && error.code.as_deref() == Some(STREAM_CLOSED) =>
        {
            RetryDecision::Retry
        }
        Retries::Unsent if status != StatusCode::TOO_MANY_REQUESTS => RetryDecision::Stop,
        Retries::Never => RetryDecision::Stop,
        _ => retry_decision(status, headers),
    };
    Failure {
        decision,
        error: error.into(),
    }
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
