//! The [`Driver`]: the one task that does a client's network work.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use vercel_core::retry::{self, RetryDecision};
use vercel_core::token::BoxFuture;
use vercel_core::{ApiError, Context, RetryPolicy, Token};

use crate::auth::Credential;
use crate::client::{Control, RECHECK, Shared, State, is_behind, lock};
use crate::usage::{FlushReason, Process};
use crate::{Datafile, Error, Result};

/// Largest datafile accepted; real ones are far smaller.
const MAX_DATAFILE_BYTES: usize = 128 * 1024 * 1024;
/// Error bodies are only parsed for their message.
const MAX_ERROR_BYTES: usize = 64 * 1024;

const VERCEL_ENV: HeaderName = HeaderName::from_static("x-vercel-env");
const SOURCE_PROJECT: HeaderName = HeaderName::from_static("x-vercel-flags-project-id");
const FLUSH_REASON: HeaderName = HeaderName::from_static("x-vercel-flags-flush-reason");
const EVALUATING_OIDC_TOKEN: HeaderName = HeaderName::from_static("x-vercel-flags-oidc-token");
/// Events per ingest request (the server's limit is above this).
const MAX_EVENTS_PER_REQUEST: usize = 2000;

// @lat: [[flags#Client#Driver]]
/// The background work of a [`FlagsClient`](crate::FlagsClient): loading the
/// flag definitions, keeping them current and reporting usage. Returned with
/// the client and run by the application:
///
/// ```no_run
/// # fn run(ctx: vercel_flags_core::vercel_core::Context) -> vercel_flags_core::Result<()> {
/// let (flags, driver) = vercel_flags_core::FlagsClient::new(&ctx)?;
/// tokio::spawn(driver);
/// # drop(flags); Ok(()) }
/// ```
///
/// It is a future that completes after
/// [`shutdown`](crate::FlagsClient::shutdown), or once every clone of the
/// client is dropped. The client never spawns it itself, so the application
/// chooses the runtime and owns the task.
#[must_use = "a FlagsClient serves only defaults and reports no usage until its driver is spawned"]
pub struct Driver {
    future: BoxFuture<'static, ()>,
}

impl Driver {
    pub(crate) fn new(worker: Worker) -> Self {
        Self {
            future: Box::pin(worker.run()),
        }
    }
}

impl fmt::Debug for Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driver").finish_non_exhaustive()
    }
}

impl Future for Driver {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<()> {
        self.future.as_mut().poll(cx)
    }
}

/// The driver's state: everything here is owned by its one task.
pub(crate) struct Worker {
    pub(crate) http: reqwest::Client,
    pub(crate) api_url: reqwest::Url,
    pub(crate) user_agent: HeaderValue,
    pub(crate) vercel_env: Option<HeaderValue>,
    pub(crate) project: Option<HeaderValue>,
    pub(crate) credential: Credential,
    pub(crate) process: Process,
    pub(crate) context: Context,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) state: watch::Sender<State>,
    pub(crate) control: mpsc::Receiver<Control>,
    pub(crate) timeout: Duration,
    pub(crate) retry: RetryPolicy,
    pub(crate) poll_interval: Duration,
    pub(crate) client_name: Option<String>,
}

impl Worker {
    async fn run(mut self) {
        self.state.send_modify(|state| state.running = true);
        self.fetch().await;
        let mut polled_at = Instant::now();
        loop {
            // With version headers the platform says when definitions change;
            // without them, ask on a schedule.
            let (polling, flush_at) = {
                let shared = lock(&self.shared);
                (!shared.version_headers, shared.usage.due_at())
            };
            let poll_at = polling.then(|| polled_at + self.poll_interval);
            let wake_at = poll_at.into_iter().chain(flush_at.map(|(at, _)| at)).min();
            let message = match wake_at {
                Some(at) => tokio::time::timeout_at(at, self.control.recv()).await.ok(),
                None => Some(self.control.recv().await),
            };
            match message {
                Some(Some(Control::Refresh(expected))) => {
                    if self.wants_refresh(expected) {
                        self.fetch().await;
                        polled_at = Instant::now();
                    }
                }
                // The next turn of the loop schedules the batch's flush.
                Some(Some(Control::UsagePending)) => {}
                Some(Some(Control::Flush(done))) => {
                    self.flush(FlushReason::IdleTimeout).await;
                    let _ = done.send(());
                }
                Some(Some(Control::Shutdown(done))) => {
                    self.flush(FlushReason::Shutdown).await;
                    let _ = done.send(());
                    break;
                }
                // Every client was dropped.
                Some(None) => {
                    self.flush(FlushReason::Shutdown).await;
                    break;
                }
                None => {
                    // The poll is due, unless version headers arrived meanwhile.
                    if poll_at.is_some_and(|at| at <= Instant::now()) {
                        if !lock(&self.shared).version_headers {
                            self.fetch().await;
                        }
                        polled_at = Instant::now();
                    }
                    // The batch is due, unless later events moved its deadline.
                    let due = lock(&self.shared).usage.due_at();
                    if let Some((at, reason)) = due
                        && at <= Instant::now()
                    {
                        self.flush(reason).await;
                    }
                }
            }
        }
        self.state.send_modify(|state| state.running = false);
    }

    /// Whether a reader's request for definitions still stands: readers ask
    /// at the same time, and the first fetch usually answers them all.
    fn wants_refresh(&self, expected: Option<f64>) -> bool {
        let state = self.state.borrow();
        if state.checked_at.is_some_and(|at| at.elapsed() < RECHECK) {
            return false;
        }
        match &state.datafile {
            None => true,
            Some(datafile) => is_behind(datafile, expected),
        }
    }

    // @lat: [[flags#Client#Driver#Fetching]]
    /// Fetches the datafile and publishes the outcome.
    async fn fetch(&mut self) {
        let fetched = self.fetch_datafile().await;
        let checked_at = Some(Instant::now());
        match fetched {
            Ok(incoming) => self.state.send_modify(|state| {
                // Definitions only move forward: a response older than what
                // is held (from a lagging replica) is not a change.
                let older = state.datafile.as_ref().is_some_and(|current| {
                    match (incoming.config_updated_at(), current.config_updated_at()) {
                        (Some(new), Some(old)) => new < old,
                        _ => false,
                    }
                });
                if !older {
                    state.datafile = Some(incoming);
                    state.fetched = true;
                }
                state.error = None;
                state.checked_at = checked_at;
            }),
            Err(error) => {
                // Expected before the first request on Vercel, where the
                // OIDC token arrives with each request.
                if error.is_missing_credentials() {
                    tracing::debug!(%error, "no credentials for the Vercel Flags datafile yet");
                } else {
                    tracing::warn!(%error, "failed to fetch the Vercel Flags datafile");
                }
                self.state.send_modify(|state| {
                    state.error = Some(Arc::new(error));
                    state.checked_at = checked_at;
                });
            }
        }
    }

    async fn fetch_datafile(&self) -> Result<Datafile> {
        let url = self.endpoint("/v1/datafile");
        let headers = self.base_headers();
        let body = self
            .send(
                |token| {
                    self.http
                        .get(url.clone())
                        .headers(headers.clone())
                        .bearer_auth(token.expose())
                },
                MAX_DATAFILE_BYTES,
            )
            .await?;
        Datafile::from_json(&body)
    }

    // @lat: [[flags#Client#Driver#Reporting]]
    /// Sends everything counted so far to `/v1/ingest`. A batch that keeps
    /// failing is dropped: reporting never fails evaluations.
    async fn flush(&self, reason: FlushReason) {
        let events = lock(&self.shared)
            .usage
            .take(&self.process, self.client_name.as_deref());
        if events.is_empty() {
            return;
        }
        let url = self.endpoint("/v1/ingest");
        let mut headers = self.base_headers();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(FLUSH_REASON, HeaderValue::from_static(reason.as_str()));
        // With an SDK key, the deployment's own token says who evaluated.
        if matches!(self.credential, Credential::SdkKey(_))
            && let Ok(token) = self.oidc_token().await
            && let Ok(mut value) = HeaderValue::try_from(token.expose())
        {
            value.set_sensitive(true);
            headers.insert(EVALUATING_OIDC_TOKEN, value);
        }
        for chunk in events.chunks(MAX_EVENTS_PER_REQUEST) {
            let body = Value::Array(chunk.to_vec()).to_string();
            let sent = self
                .send(
                    |token| {
                        self.http
                            .post(url.clone())
                            .headers(headers.clone())
                            .bearer_auth(token.expose())
                            .body(body.clone())
                    },
                    MAX_ERROR_BYTES,
                )
                .await;
            if let Err(error) = sent {
                tracing::warn!(%error, events = chunk.len(), "failed to report Vercel Flags usage");
            }
        }
    }

    fn endpoint(&self, path: &str) -> reqwest::Url {
        let mut url = self.api_url.clone();
        let joined = format!("{}{path}", url.path().trim_end_matches('/'));
        url.set_path(&joined);
        url
    }

    /// Headers every Vercel Flags request carries, besides authorization.
    fn base_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, self.user_agent.clone());
        if let Some(env) = &self.vercel_env {
            headers.insert(VERCEL_ENV, env.clone());
        }
        if let Some(project) = &self.project {
            headers.insert(SOURCE_PROJECT, project.clone());
        }
        headers
    }

    /// The deployment's OIDC token: the latest request's while it lasts,
    /// else the context's token file or environment.
    async fn oidc_token(&self) -> Result<Token> {
        let context = lock(&self.shared).request_context.clone();
        let context = context.as_ref().unwrap_or(&self.context);
        let lookup = context.oidc_token();
        // With an SDK key the token only labels reports, which is not worth
        // minting one with the Vercel CLI.
        let lookup = match self.credential {
            Credential::Oidc => lookup,
            _ => lookup.without_local_refresh(),
        };
        Ok(lookup.send().await?)
    }

    async fn bearer(&self) -> Result<Token> {
        match &self.credential {
            Credential::SdkKey(key) => Ok(key.clone()),
            Credential::Provider(provider) => Ok(provider.token().await?),
            Credential::Oidc => self.oidc_token().await,
        }
    }

    /// Sends the request `build` makes (given a fresh token per attempt)
    /// through the retry policy and returns a successful response's body.
    ///
    /// Transport failures, `408`, `5xx` and failed credential lookups retry;
    /// `429` waits for its `Retry-After`; `401`, other `4xx` and missing
    /// credentials stop.
    async fn send(
        &self,
        build: impl Fn(&Token) -> reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let attempt = || async {
            let token = self.bearer().await.map_err(|error| Failure {
                decision: match error.is_missing_credentials() {
                    true => RetryDecision::Stop,
                    false => RetryDecision::Retry,
                },
                error,
            })?;
            let transport = |error: reqwest::Error| Failure {
                decision: match retry::is_transient(&error) {
                    true => RetryDecision::Retry,
                    false => RetryDecision::Stop,
                },
                error: Error::Http(error),
            };
            let mut response = build(&token)
                .timeout(self.timeout)
                .send()
                .await
                .map_err(transport)?;
            let status = response.status();
            let limit = match status.is_success() {
                true => limit,
                false => MAX_ERROR_BYTES,
            };
            let mut body = Vec::new();
            let complete = vercel_core::http::read_capped(&mut response, limit, &mut body)
                .await
                .map_err(transport)?;
            if status.is_success() {
                return match complete {
                    true => Ok(body),
                    false => Err(Failure {
                        error: Error::ResponseTooLarge { limit },
                        decision: RetryDecision::Stop,
                    }),
                };
            }
            let headers = response.headers();
            Err(Failure {
                decision: match status {
                    StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(headers) {
                        Some(delay) => RetryDecision::RetryAfter(delay),
                        None => RetryDecision::Retry,
                    },
                    StatusCode::REQUEST_TIMEOUT => RetryDecision::Retry,
                    status if status.is_server_error() => RetryDecision::Retry,
                    _ => RetryDecision::Stop,
                },
                error: Error::Core(ApiError::from_parts(status, headers, &body).into()),
            })
        };
        self.retry
            .run(|_attempt| attempt(), |failure: &Failure| failure.decision)
            .await
            .map_err(|failure| failure.error)
    }
}

/// A failed attempt and whether to retry it.
struct Failure {
    error: Error,
    decision: RetryDecision,
}
