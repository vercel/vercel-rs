//! The [`FlagsClient`], its builder and the state it shares with its
//! [`Driver`].

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::HeaderValue;
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use vercel_core::{Context, RetryPolicy, Token, TokenProvider};

use crate::auth::{Credential, SDK_KEY_VAR, parse_sdk_key};
use crate::driver::{Driver, Worker};
use crate::ops::EvaluateRequest;
use crate::request::RequestInfo;
use crate::snapshot::Snapshot;
use crate::usage::{ConfigRead, Process, Recorded, Usage};
use crate::{Datafile, Error, Result};

/// After the driver checked for definitions, readers and the driver take the
/// answer as current for this long, so a version the server does not have
/// yet costs one fetch, not one per request.
pub(crate) const RECHECK: Duration = Duration::from_secs(1);

/// What the driver publishes to every client.
#[derive(Clone, Default)]
pub(crate) struct State {
    pub(crate) datafile: Option<Datafile>,
    /// The datafile came from the network, not the builder.
    pub(crate) fetched: bool,
    /// Why the last fetch failed; cleared by the next success.
    pub(crate) error: Option<Arc<Error>>,
    /// When the last fetch finished, whatever its outcome.
    pub(crate) checked_at: Option<Instant>,
    /// The driver is being polled.
    pub(crate) running: bool,
}

/// What clients tell the driver, behind one lock held for a few instructions.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) usage: Usage,
    /// The latest request context that carried an OIDC token: the driver
    /// works outside requests and on Vercel has no other token.
    pub(crate) request_context: Option<Context>,
    /// A request named this project's config version, so the platform says
    /// when definitions change and the driver need not poll.
    pub(crate) version_headers: bool,
    /// When a request last named the version that is held.
    confirmed_at: Option<Instant>,
    first_read_done: bool,
    warned_not_running: bool,
    warned_dropped: bool,
}

pub(crate) fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) enum Control {
    /// Definitions at least this new are wanted (`None`: any).
    Refresh(Option<f64>),
    /// A usage batch started, so the driver has a flush to schedule.
    UsagePending,
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

pub(crate) struct Inner {
    state: watch::Receiver<State>,
    control: mpsc::Sender<Control>,
    pub(crate) shared: Arc<Mutex<Shared>>,
    timeout: Duration,
    stale_while_revalidate: Duration,
    pub(crate) evaluation_metrics: bool,
}

impl Inner {
    fn warn_not_running(&self) {
        if !std::mem::replace(&mut lock(&self.shared).warned_not_running, true) {
            tracing::warn!(
                "the Vercel Flags driver is not running, so flags serve their defaults and \
                 no usage is reported: spawn the `Driver` returned with the client"
            );
        }
    }

    /// Follows up on a usage event: wakes the driver for a new batch, or
    /// warns (once) that events are being dropped.
    pub(crate) fn recorded(&self, recorded: Recorded) {
        match recorded {
            Recorded::Counted => {}
            // Full only when the driver has messages to wake it anyway.
            Recorded::Started => drop(self.control.try_send(Control::UsagePending)),
            Recorded::Dropped => {
                if !std::mem::replace(&mut lock(&self.shared).warned_dropped, true) {
                    tracing::warn!(
                        "Vercel Flags usage is being dropped: too much is pending. \
                         Is the `Driver` returned with the client running?"
                    );
                }
            }
        }
    }

    /// The published state, after waiting for the driver when definitions
    /// are missing or older than `expected`, and whether it waited.
    async fn current(&self, expected: Option<f64>) -> (State, bool) {
        let state = self.state.borrow().clone();
        if !wanted(&state, expected) {
            return (state, false);
        }
        // Full only when refreshes are already queued.
        let _ = self.control.try_send(Control::Refresh(expected));
        let mut updates = self.state.clone();
        let arrived = updates.wait_for(|state| !wanted(state, expected));
        let state = match tokio::time::timeout(self.timeout, arrived).await {
            Ok(Ok(current)) => current.clone(),
            // The driver was dropped, or did not answer in time.
            Ok(Err(_)) | Err(_) => self.state.borrow().clone(),
        };
        if !state.running {
            self.warn_not_running();
        }
        (state, true)
    }

    /// Waits for the driver to start being polled; `false` if it has not by
    /// the client's timeout, or was dropped.
    async fn running(&self) -> bool {
        let mut state = self.state.clone();
        let running = tokio::time::timeout(self.timeout, state.wait_for(|s| s.running)).await;
        let running = matches!(running, Ok(Ok(_)));
        if !running {
            self.warn_not_running();
        }
        running
    }
}

// @lat: [[flags#Client]]
/// A Vercel Flags client: evaluates a project's flags locally, from
/// definitions its [`Driver`] loads and keeps current.
///
/// Building a client returns the client and its driver. The driver does all
/// of the client's network work (loading definitions, refreshing them,
/// reporting usage) and must be spawned; **without it, every flag serves its
/// default and no usage is reported**.
///
/// ```no_run
/// # async fn run() -> vercel_flags_core::Result<()> {
/// use serde_json::json;
/// use vercel_flags_core::FlagsClient;
/// use vercel_flags_core::vercel_core::Context;
///
/// let ctx = Context::from_env()?; // once, shared by every SDK client
/// let (flags, driver) = FlagsClient::new(&ctx)?; // FLAGS (an SDK key), else Vercel OIDC
/// tokio::spawn(driver);
///
/// let sale = flags
///     .evaluate("summer-sale", false) // key + default
///     .entities(&json!({ "user": { "id": "u1" } }))
///     .await; // never fails: errors serve the default
/// println!("{} ({})", sale.value(), sale.reason());
///
/// flags.shutdown().await; // sends pending usage reports
/// # Ok(()) }
/// ```
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`.
///
/// # Requests
///
/// On Vercel, give each request's headers to the client with
/// [`with_context`](Self::with_context): they say whether the definitions
/// are current, identify the request for the usage report and carry the
/// deployment's OIDC token.
///
/// ```no_run
/// # async fn handler(
/// #     ctx: vercel_flags_core::vercel_core::Context,
/// #     flags: vercel_flags_core::FlagsClient,
/// #     headers: http::HeaderMap,
/// # ) {
/// let flags = flags.with_context(&ctx.with_headers(&headers));
/// let sale = flags.evaluate("summer-sale", false).await;
/// # drop(sale); }
/// ```
#[derive(Clone)]
pub struct FlagsClient {
    inner: Arc<Inner>,
    context: Context,
}

impl fmt::Debug for FlagsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.borrow();
        f.debug_struct("FlagsClient")
            .field("datafile", &state.datafile)
            .field("driver_running", &state.running)
            .field("timeout", &self.inner.timeout)
            .finish_non_exhaustive()
    }
}

impl FlagsClient {
    /// The Vercel Flags API.
    pub const DEFAULT_API_URL: &'static str = "https://flags.vercel.com";

    /// The timeout of each request attempt, and the longest an evaluation
    /// waits for definitions.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

    /// How often the driver checks for new definitions when no request has
    /// told it the project's config version.
    pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

    /// How recently definitions must have been current for a request that
    /// expects newer ones to be served them while the driver fetches.
    pub const DEFAULT_STALE_WHILE_REVALIDATE: Duration = Duration::from_secs(10);

    /// Starts configuring a client built from `context`: its environment,
    /// connection pool and OIDC token, shared by every SDK client of the app.
    pub fn builder(context: &Context) -> FlagsClientBuilder {
        FlagsClientBuilder {
            context: context.clone(),
            credential: None,
            project: None,
            datafile: None,
            api_url: None,
            timeout: Self::DEFAULT_TIMEOUT,
            retry: RetryPolicy::new(2),
            poll_interval: Self::DEFAULT_POLL_INTERVAL,
            stale_while_revalidate: Self::DEFAULT_STALE_WHILE_REVALIDATE,
            evaluation_metrics: true,
            client_name: None,
        }
    }

    /// A client built from `context` with every default, and its driver.
    /// Same as `FlagsClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<(Self, Driver)> {
        Self::builder(context).build()
    }

    /// This client for one request: `context` is the app's context with the
    /// request's headers (`ctx.with_headers(&headers)`). The copy shares the
    /// definitions, the driver and the usage counts.
    pub fn with_context(&self, context: &Context) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            context: context.clone(),
        }
    }

    /// Evaluates the flag `key`, serving `default` when it cannot be
    /// evaluated. Set the entities, then `.await`.
    ///
    /// The first evaluation waits for the driver to load the definitions, up
    /// to the client's timeout. Later ones do no I/O and do not wait, unless
    /// the request's headers say newer definitions exist and the ones held
    /// were last known current longer ago than
    /// [`stale_while_revalidate`](FlagsClientBuilder::stale_while_revalidate).
    pub fn evaluate<T: DeserializeOwned>(
        &self,
        key: impl Into<String>,
        default: T,
    ) -> EvaluateRequest<T> {
        EvaluateRequest::new(self.clone(), key.into(), default)
    }

    // @lat: [[flags#Client#Reading Definitions]]
    /// The current definitions, to evaluate several flags against one
    /// revision. Waits like [`evaluate`](Self::evaluate), and counts as the
    /// request's one config read.
    pub fn snapshot(&self) -> impl Future<Output = Snapshot> + Send + 'static + use<> {
        let inner = Arc::clone(&self.inner);
        let context = self.context.clone();
        async move {
            let started = Instant::now();
            let cached = inner.state.borrow().datafile.is_some();
            let request = RequestInfo::from_context(&context);
            if request.has_oidc_token {
                lock(&inner.shared).request_context = Some(context);
            }
            // The header names versions by project, which is known only once
            // definitions are loaded.
            let (mut state, mut blocking) = inner.current(None).await;
            let expected = state
                .datafile
                .as_ref()
                .and_then(|datafile| request.version_for(datafile.project_id()));
            if let (Some(expected), Some(datafile)) = (expected, &state.datafile) {
                let confirmed_at = {
                    let mut shared = lock(&inner.shared);
                    shared.version_headers = true;
                    if datafile.config_updated_at() == Some(expected) {
                        shared.confirmed_at = Some(Instant::now());
                    }
                    shared.confirmed_at
                };
                if is_behind(datafile, Some(expected)) {
                    // Known current a moment ago: serve them while the
                    // driver fetches. Otherwise there is no telling how far
                    // behind they are, so wait.
                    let current_within = |at: Option<Instant>| {
                        at.is_some_and(|at| at.elapsed() <= inner.stale_while_revalidate)
                    };
                    if current_within(confirmed_at) || current_within(state.checked_at) {
                        let _ = inner.control.try_send(Control::Refresh(Some(expected)));
                    } else {
                        (state, blocking) = inner.current(Some(expected)).await;
                    }
                }
            }

            // Billing counts requests that read the definitions.
            if let (Some(datafile), Some(request_id)) = (&state.datafile, request.request_id) {
                let recorded = {
                    let mut shared = lock(&inner.shared);
                    let read = ConfigRead {
                        request_id,
                        host: request.host,
                        cached,
                        blocking,
                        first_read: !std::mem::replace(&mut shared.first_read_done, true),
                        duration: started.elapsed(),
                        fetched: state.fetched,
                        version_headers: shared.version_headers,
                        driver_running: state.running,
                        config_updated_at: datafile.config_updated_at(),
                        revision: datafile.revision(),
                    };
                    shared.usage.record_read(read)
                };
                inner.recorded(recorded);
            }

            let unavailable = match (&state.datafile, &state.error) {
                (Some(_), _) => None,
                (None, Some(error)) => Some(error.to_string()),
                (None, None) if state.running => Some("timed out loading definitions".to_owned()),
                (None, None) => Some(Error::DriverNotRunning.to_string()),
            };
            Snapshot::new(state.datafile, unavailable, inner)
        }
    }

    /// Waits until the definitions are loaded, or reports why they are not:
    /// the driver's fetch failed ([`Error::Unavailable`]) or the driver is
    /// not running. Optional: evaluations wait by themselves; this fails
    /// fast at startup.
    pub fn ready(&self) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let inner = Arc::clone(&self.inner);
        async move {
            let mut state = inner.state.clone();
            let settled = state.wait_for(|s| s.datafile.is_some() || s.error.is_some());
            let settled = tokio::time::timeout(inner.timeout, settled).await;
            let state = match settled {
                Ok(Ok(state)) => state.clone(),
                Ok(Err(_)) | Err(_) => inner.state.borrow().clone(),
            };
            match (state.datafile, state.error) {
                (Some(_), _) => Ok(()),
                (None, Some(error)) => Err(Error::Unavailable(error)),
                (None, None) => Err(Error::DriverNotRunning),
            }
        }
    }

    // @lat: [[flags#Client#Flushing]]
    /// Waits until the driver has sent the usage counted so far. Await it
    /// before a response where the process may be frozen right after one,
    /// as on Vercel Functions; a server that keeps running needs only
    /// [`shutdown`](Self::shutdown).
    ///
    /// The driver does the sending, so this returns at once (with a warning)
    /// when the driver is not running.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.ask(Control::Flush)
    }

    /// Sends pending usage reports and stops the driver. Call it before the
    /// process exits, for example on `SIGTERM`. Afterwards flags keep
    /// evaluating against the last definitions, which no longer refresh,
    /// and usage is no longer reported.
    pub fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.ask(Control::Shutdown)
    }

    fn ask(
        &self,
        message: fn(oneshot::Sender<()>) -> Control,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        let inner = Arc::clone(&self.inner);
        async move {
            if !inner.running().await {
                return;
            }
            let (done, finished) = oneshot::channel();
            if inner.control.send(message(done)).await.is_ok() {
                // An error means the driver stopped, which also ends the wait.
                let _ = finished.await;
            }
        }
    }
}

/// Whether a read should wait for the driver before serving `state`:
/// definitions are missing, or older than the version a request expects.
///
/// Not right after a fetch, so a version the server does not have yet costs
/// one fetch, not one per request. With definitions to serve, not after a
/// failed fetch either: an outage then delays no one.
fn wanted(state: &State, expected: Option<f64>) -> bool {
    if state.checked_at.is_some_and(|at| at.elapsed() < RECHECK) {
        return false;
    }
    match &state.datafile {
        None => true,
        Some(datafile) => state.error.is_none() && is_behind(datafile, expected),
    }
}

/// The datafile is older than the version a request expects.
pub(crate) fn is_behind(datafile: &Datafile, expected: Option<f64>) -> bool {
    match (expected, datafile.config_updated_at()) {
        (Some(expected), Some(current)) => expected > current,
        _ => false,
    }
}

/// Configures a [`FlagsClient`]. Created by [`FlagsClient::builder`].
#[must_use]
pub struct FlagsClientBuilder {
    context: Context,
    credential: Option<Credential>,
    project: Option<String>,
    datafile: Option<Datafile>,
    api_url: Option<String>,
    timeout: Duration,
    retry: RetryPolicy,
    poll_interval: Duration,
    stale_while_revalidate: Duration,
    evaluation_metrics: bool,
    client_name: Option<String>,
}

impl fmt::Debug for FlagsClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagsClientBuilder")
            .field("context", &self.context)
            .field("credential", &self.credential)
            .field("project", &self.project)
            .field("datafile", &self.datafile)
            .field("api_url", &self.api_url)
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .field("poll_interval", &self.poll_interval)
            .field("stale_while_revalidate", &self.stale_while_revalidate)
            .field("evaluation_metrics", &self.evaluation_metrics)
            .field("client_name", &self.client_name)
            .finish()
    }
}

impl FlagsClientBuilder {
    /// Authenticates with this SDK key (`vf_server_…`, `vf_client_…` or a
    /// `flags:` connection string) instead of the `FLAGS` environment
    /// variable or the context's Vercel OIDC token.
    pub fn sdk_key(mut self, key: impl Into<Token>) -> Self {
        self.credential = Some(Credential::SdkKey(key.into()));
        self
    }

    /// Authenticates with the bearer tokens `provider` supplies, asked
    /// before every request attempt, instead of an SDK key or the context's
    /// Vercel OIDC token: a fixed [`Token`], or any [`TokenProvider`] such
    /// as [`token::from_fn`](vercel_core::token::from_fn).
    pub fn token_provider(mut self, provider: impl TokenProvider) -> Self {
        self.credential = Some(Credential::Provider(Arc::new(provider)));
        self
    }

    /// Reads the flags of this project (its id) instead of the credential's
    /// own.
    pub fn project(mut self, project_id: impl Into<String>) -> Self {
        self.project = Some(project_id.into());
        self
    }

    /// Definitions to evaluate until the driver has loaded newer ones, for
    /// example a datafile embedded at build time
    /// (`vercel flags datafile --json`). With one, evaluations never wait
    /// for the first fetch.
    pub fn datafile(mut self, datafile: Datafile) -> Self {
        self.datafile = Some(datafile);
        self
    }

    /// Uses this endpoint instead of [`FlagsClient::DEFAULT_API_URL`].
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// The timeout of each request attempt, and the longest an evaluation
    /// waits for definitions, instead of [`FlagsClient::DEFAULT_TIMEOUT`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Retries transport failures, `408`, `429` and `5xx` with `retry`
    /// instead of twice.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// How often the driver checks for new definitions, instead of
    /// [`FlagsClient::DEFAULT_POLL_INTERVAL`]. Unused once requests carry
    /// the project's config version, as they do on Vercel.
    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// When a request's headers say newer definitions exist, the ones held
    /// are still served, while the driver fetches, if they were current
    /// within `window`
    /// ([`FlagsClient::DEFAULT_STALE_WHILE_REVALIDATE`] by default): a
    /// request named their version, or the driver fetched them. Older ones
    /// make the read wait for the fetch. Zero always waits.
    pub fn stale_while_revalidate(mut self, window: Duration) -> Self {
        self.stale_while_revalidate = window;
        self
    }

    /// Whether evaluation counts (the dashboard's charts) are reported;
    /// they are by default. Config reads, which are billed, always are.
    pub fn evaluation_metrics(mut self, enabled: bool) -> Self {
        self.evaluation_metrics = enabled;
        self
    }

    /// Names this client in evaluation reports.
    pub fn client_name(mut self, name: impl Into<String>) -> Self {
        self.client_name = Some(name.into());
        self
    }

    // @lat: [[flags#Client#Configuration]]
    /// Builds the client and its [`Driver`], without any I/O. Spawn the
    /// driver: `tokio::spawn(driver)`.
    ///
    /// Fails for an invalid SDK key, API URL or project id, or when the
    /// context's connection pool cannot be built. Missing credentials are
    /// not an error here: with no SDK key or token provider, the OIDC token
    /// is looked up when the driver fetches.
    pub fn build(self) -> Result<(FlagsClient, Driver)> {
        let env = self.context.env();
        let credential = match self.credential {
            Some(credential) => credential,
            None => match env.token(SDK_KEY_VAR)? {
                Some(key) => Credential::SdkKey(key),
                None => Credential::Oidc,
            },
        };
        let credential = match credential {
            Credential::SdkKey(key) => Credential::SdkKey(parse_sdk_key(&key)?),
            other => other,
        };

        let config = |message: String| Error::Core(vercel_core::Error::config(message));
        let api_url = self
            .api_url
            .as_deref()
            .unwrap_or(FlagsClient::DEFAULT_API_URL);
        let api_url = reqwest::Url::parse(api_url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| config(format!("invalid Vercel Flags API URL: {api_url:?}")))?;
        let header = |what: &str, value: &str| {
            HeaderValue::try_from(value).map_err(|_| config(format!("invalid {what}: {value:?}")))
        };
        let project = self
            .project
            .as_deref()
            .map(|project| header("project id", project))
            .transpose()?;
        let environment = env.get("VERCEL_ENV").map(str::to_owned);
        let vercel_env = environment
            .as_deref()
            .map(|value| header("VERCEL_ENV", value))
            .transpose()?;
        let user_agent = vercel_core::http::user_agent("flags", env!("CARGO_PKG_VERSION"));

        let state = State {
            datafile: self.datafile,
            ..State::default()
        };
        let (state_tx, state_rx) = watch::channel(state);
        let (control_tx, control_rx) = mpsc::channel(64);
        let shared = Arc::new(Mutex::new(Shared::default()));

        let worker = Worker {
            http: self.context.http_client()?,
            api_url,
            user_agent: header("user agent", &user_agent)?,
            vercel_env,
            project,
            credential,
            process: Process {
                deployment_id: env.get("VERCEL_DEPLOYMENT_ID").map(str::to_owned),
                region: env.get("VERCEL_REGION").map(str::to_owned),
                environment: environment.or_else(|| env.get("NODE_ENV").map(str::to_owned)),
            },
            context: self.context.clone(),
            shared: Arc::clone(&shared),
            state: state_tx,
            control: control_rx,
            timeout: self.timeout,
            retry: self.retry,
            poll_interval: self.poll_interval,
            client_name: self.client_name,
        };
        let client = FlagsClient {
            inner: Arc::new(Inner {
                state: state_rx,
                control: control_tx,
                shared,
                timeout: self.timeout,
                stale_while_revalidate: self.stale_while_revalidate,
                evaluation_metrics: self.evaluation_metrics,
            }),
            context: self.context,
        };
        Ok((client, Driver::new(worker)))
    }
}
