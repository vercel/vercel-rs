//! The [`Driver`]: the one task that does a client's network work.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use vercel_core::retry::{self, RetryDecision};
use vercel_core::token::BoxFuture;
use vercel_core::{ApiError, Context, RetryPolicy, Token};

use crate::auth::Credential;
use crate::client::{Control, RECHECK, Shared, State, is_behind, lock};
use crate::{Datafile, Error, Result};

/// Largest datafile accepted; real ones are far smaller.
const MAX_DATAFILE_BYTES: usize = 128 * 1024 * 1024;
/// Error bodies are only parsed for their message.
const MAX_ERROR_BYTES: usize = 64 * 1024;

const VERCEL_ENV: HeaderName = HeaderName::from_static("x-vercel-env");
const SOURCE_PROJECT: HeaderName = HeaderName::from_static("x-vercel-flags-project-id");

// @lat: [[flags#Client#Driver]]
/// The background work of a [`FlagsClient`](crate::FlagsClient): loading the
/// flag definitions and keeping them current. Returned with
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
#[must_use = "a FlagsClient serves only defaults until its driver is spawned"]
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
    pub(crate) context: Context,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) state: watch::Sender<State>,
    pub(crate) control: mpsc::Receiver<Control>,
    pub(crate) timeout: Duration,
    pub(crate) retry: RetryPolicy,
    pub(crate) poll_interval: Duration,
}

impl Worker {
    async fn run(mut self) {
        self.state.send_modify(|state| state.running = true);
        self.fetch().await;
        let mut polled_at = Instant::now();
        loop {
            // With version headers the platform says when definitions change;
            // without them, ask on a schedule.
            let polling = !lock(&self.shared).version_headers;
            let message = if polling {
                let until_poll = self.poll_interval.saturating_sub(polled_at.elapsed());
                tokio::time::timeout(until_poll, self.control.recv())
                    .await
                    .ok()
            } else {
                Some(self.control.recv().await)
            };
            match message {
                Some(Some(Control::Refresh(expected))) => {
                    if self.wants_refresh(expected) {
                        self.fetch().await;
                        polled_at = Instant::now();
                    }
                }
                Some(Some(Control::Shutdown(done))) => {
                    let _ = done.send(());
                    break;
                }
                // Every client was dropped.
                Some(None) => break,
                // The poll is due, unless version headers arrived meanwhile.
                None => {
                    if !lock(&self.shared).version_headers {
                        self.fetch().await;
                    }
                    polled_at = Instant::now();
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
        Ok(context.oidc_token().send().await?)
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
