//! The [`FlagsClient`] and its builder.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::HeaderValue;
use serde::de::DeserializeOwned;
use vercel_core::env::Env;
use vercel_core::{RetryPolicy, TlsConfig, Token, TokenProvider};
use vercel_oidc::OidcClient;

use crate::auth::{self, Auth};
use crate::cache::Cache;
use crate::fetch::header_value;
use crate::ops::{BulkEvaluateRequest, EvaluateRequest, SnapshotRequest};
use crate::report::{FlushReason, Reports};
use crate::stream::SyncState;
use crate::{Datafile, Error, Result};

/// A Vercel Flags client: loads the project's datafile, keeps it current and
/// evaluates flags by key.
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`. Building it does no I/O.
///
/// ```no_run
/// # async fn run(headers: http::HeaderMap) -> vercel_flags_core::Result<()> {
/// use serde_json::json;
/// use vercel_flags_core::FlagsClient;
///
/// let client = FlagsClient::from_env()?;      // FLAGS sdk key, else Vercel OIDC
/// let sale = client
///     .evaluate("summer-sale", false)
///     .entities(&json!({ "user": { "id": "u1" } }))
///     .headers(&headers)                       // on Vercel: version, OIDC, request id
///     .await;
/// if *sale.value() {
///     // ...
/// }
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct FlagsClient {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    pub(crate) auth: Auth,
    /// Reads another project's flags (`X-Vercel-Flags-Project-Id`).
    pub(crate) source_project: Option<HeaderValue>,
    pub(crate) api_url: reqwest::Url,
    pub(crate) user_agent: HeaderValue,
    pub(crate) vercel_env: Option<HeaderValue>,
    pub(crate) retry: RetryPolicy,
    pub(crate) timeout: Duration,
    /// Use per-request config-version headers (Vercel mode).
    pub(crate) version_headers: bool,
    /// `VERCEL` is set: request OIDC headers come from the platform, so
    /// they can be trusted and kept for work outside requests.
    pub(crate) on_vercel: bool,
    pub(crate) offline: bool,
    pub(crate) swr: Duration,
    pub(crate) stale_if_error: Option<Duration>,
    pub(crate) cache: Cache,
    pub(crate) reports: Reports,
    pub(crate) sync: SyncState,
    /// A `401` was seen: stop reporting and streaming.
    pub(crate) unauthorized: AtomicBool,
}

impl fmt::Debug for FlagsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("FlagsClient")
            .field("auth", &inner.auth)
            .field("api_url", &inner.api_url.as_str())
            .field("offline", &inner.offline)
            .field("version_headers", &inner.version_headers)
            .finish_non_exhaustive()
    }
}

impl FlagsClient {
    /// The default Vercel Flags endpoint.
    pub const DEFAULT_API_URL: &'static str = "https://flags.vercel.com";
    /// Default timeout for each HTTP request attempt.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
    /// Default retries after the first attempt (three attempts, as
    /// `@vercel/flags-core` makes).
    pub const DEFAULT_RETRIES: u32 = 2;
    /// Default stale-while-revalidate window.
    pub const DEFAULT_STALE_WHILE_REVALIDATE: Duration = Duration::from_secs(10);
    /// The environment variable holding an SDK key.
    pub const SDK_KEY_ENV: &'static str = auth::SDK_KEY_ENV;

    /// Starts configuring a client.
    pub fn builder() -> FlagsClientBuilder {
        FlagsClientBuilder::default()
    }

    /// A client for the current project: the SDK key in `FLAGS`, else the
    /// deployment's Vercel OIDC token. Same as `FlagsClient::builder().build()`.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Evaluates `key`, serving `default` when it cannot be evaluated.
    pub fn evaluate<T>(&self, key: impl Into<String>, default: T) -> EvaluateRequest<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        EvaluateRequest::new(self.clone(), key.into(), default)
    }

    /// Evaluates several flags against one datafile revision. Values are
    /// untyped JSON; each comes with its default.
    pub fn bulk_evaluate<I, K>(&self, flags: I) -> BulkEvaluateRequest
    where
        I: IntoIterator<Item = (K, serde_json::Value)>,
        K: Into<String>,
    {
        BulkEvaluateRequest::new(
            self.clone(),
            flags.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        )
    }

    /// A [`Snapshot`](crate::Snapshot): one datafile revision for one request,
    /// evaluated synchronously. The building block for higher-level SDKs.
    pub fn snapshot(&self) -> SnapshotRequest {
        SnapshotRequest::new(self.clone())
    }

    /// The current datafile, loading it if needed, under the usual freshness
    /// rules.
    pub async fn datafile(&self) -> Result<Datafile> {
        self.inner
            .read(None)
            .await
            .map(|read| read.datafile)
            .map_err(unwrap_shared)
    }

    /// Loads the datafile now if none is cached, returning the error that
    /// evaluations would otherwise turn into defaults. Optional: evaluations
    /// load on first use.
    pub async fn initialize(&self) -> Result<()> {
        if self.inner.cache.current().is_some() {
            return Ok(());
        }
        if self.inner.offline {
            return Err(Error::Offline);
        }
        self.inner.refresh(None).await.map_err(unwrap_shared)
    }

    /// Keeps definitions current over the stream, for long-running servers;
    /// falls back to polling if the stream gives up for good. Also sends usage
    /// reports on schedule. Runs until [`shutdown`](Self::shutdown) (or until
    /// dropped); spawn it: `tokio::spawn(client.sync())`. Nothing else in the
    /// client spawns tasks.
    ///
    /// A spawned task runs outside any request scope. With OIDC on Vercel it
    /// authenticates with the last request token this client saw, else the
    /// token file or `VERCEL_OIDC_TOKEN`.
    pub fn sync(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        Arc::clone(&self.inner).run_sync()
    }

    /// Finishes background work: a refresh requested by a stale read, and the
    /// pending usage report (sent once its batch is idle for ~5 s, at most
    /// 60 s after its first event). Concurrent calls share one flush, so
    /// handing it to every request's `wait_until` sends one report, not one
    /// per request:
    ///
    /// ```no_run
    /// # fn run(client: vercel_flags_core::FlagsClient, state: impl Fn(std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>)) {
    /// // vercel_runtime: state.wait_until(client.flush());
    /// state(Box::pin(client.flush()));
    /// # }
    /// ```
    pub fn flush(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        Arc::clone(&self.inner).flush_when_due()
    }

    /// Stops `sync()` and sends every pending report now. Call before a CLI or
    /// job exits.
    pub async fn shutdown(&self) {
        self.inner.sync.stopped.store(true, Ordering::Relaxed);
        self.inner.sync.wake.notify_waiters();
        self.inner.send_reports(FlushReason::Shutdown).await;
        // Batches already taken by `sync()` or a flush finish sending too.
        self.inner.sends_finished().await;
    }
}

/// Unwraps a shared fetch error for a caller that wants an owned [`Error`].
pub(crate) fn unwrap_shared(err: Arc<Error>) -> Error {
    Arc::try_unwrap(err).unwrap_or_else(Error::Shared)
}

/// Environment the metrics are attributed to (`X-Vercel-Env` on reports).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MetricEnvironment {
    /// Local development.
    Development,
    /// Preview deployments.
    Preview,
    /// Production.
    Production,
}

impl MetricEnvironment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Preview => "preview",
            Self::Production => "production",
        }
    }
}

/// Configures a [`FlagsClient`]. Created by [`FlagsClient::builder`].
///
/// Unset options fall back to the environment, then to the defaults
/// `@vercel/flags-core` uses.
#[derive(Default)]
#[must_use]
pub struct FlagsClientBuilder {
    env: Option<Env>,
    sdk_key: Option<Token>,
    token_provider: Option<Arc<dyn TokenProvider>>,
    oidc: Option<OidcClient>,
    project: Option<String>,
    datafile: Option<Datafile>,
    http_client: Option<reqwest::Client>,
    tls: Option<TlsConfig>,
    timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    api_url: Option<String>,
    swr: Option<Duration>,
    stale_if_error: Option<Duration>,
    version_headers: Option<bool>,
    offline: bool,
    client_name: Option<String>,
    metric_environment: Option<MetricEnvironment>,
    evaluation_metrics: Option<bool>,
}

impl fmt::Debug for FlagsClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagsClientBuilder")
            .field("sdk_key", &self.sdk_key.as_ref().map(|_| "***"))
            .field("project", &self.project)
            .field("datafile", &self.datafile)
            .field("offline", &self.offline)
            .finish_non_exhaustive()
    }
}

impl FlagsClientBuilder {
    /// Reads configuration (`FLAGS`, `VERCEL`, `VERCEL_ENV`, …) from this
    /// snapshot instead of the process environment: share one
    /// [`Env`] between every SDK client, or build one from pairs in tests.
    /// The OIDC client this builder creates reads it too.
    pub fn env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// Looks up the deployment's OIDC token with this client instead of
    /// one built from the environment, so the app's SDK clients share one
    /// token file, mint and configuration. Used for authentication without
    /// an SDK key, and for the deployment token reports carry with one.
    pub fn oidc(mut self, client: OidcClient) -> Self {
        self.oidc = Some(client);
        self
    }

    /// Authenticates with this SDK key (`vf_server_…`, or a `flags:`
    /// connection string) instead of `FLAGS` or OIDC. Needed outside Vercel,
    /// or to read another project's flags.
    pub fn sdk_key(mut self, key: impl Into<Token>) -> Self {
        self.sdk_key = Some(key.into());
        self
    }

    /// Resolves the bearer token from `provider` before every request.
    pub fn token_provider(mut self, provider: impl TokenProvider) -> Self {
        self.token_provider = Some(Arc::new(provider));
        self
    }

    /// Reads the flags of another project with this deployment's OIDC token
    /// (sent as `X-Vercel-Flags-Project-Id`); the projects must be connected.
    pub fn project(mut self, project_id: impl Into<String>) -> Self {
        self.project = Some(project_id.into());
        self
    }

    /// Starts from this datafile, e.g. one embedded at build time with
    /// `vercel flags datafile --json`, and falls back to it if loading
    /// fails. On Vercel a matching version header serves it without a fetch;
    /// elsewhere its age comes from `fetchedAt`, and without one the first
    /// read fetches.
    pub fn datafile(mut self, datafile: Datafile) -> Self {
        self.datafile = Some(datafile);
        self
    }

    /// Never use the network: serve only the [`datafile`](Self::datafile).
    /// For CLIs and tests. Nothing is reported.
    pub fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    /// Uses an existing connection pool, e.g. to share it with other clients.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// TLS settings for the pool this builder creates.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Timeout for each HTTP request attempt (default
    /// [`FlagsClient::DEFAULT_TIMEOUT`]). The stream is bounded by its ping
    /// watchdog instead.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Retry policy (default [`FlagsClient::DEFAULT_RETRIES`] retries with
    /// vercel-core's backoff).
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Overrides the API endpoint (default [`FlagsClient::DEFAULT_API_URL`]).
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// How long stale data is served while a refresh runs in the background
    /// (default 10 s). `Duration::ZERO` makes such reads wait for the refresh.
    pub fn stale_while_revalidate(mut self, window: Duration) -> Self {
        self.swr = Some(window);
        self
    }

    /// How long cached data is served after refreshes start failing (default:
    /// unlimited). After the window, evaluations serve defaults.
    pub fn stale_if_error(mut self, window: Duration) -> Self {
        self.stale_if_error = Some(window);
        self
    }

    /// Decide freshness from each request's `x-vercel-flags-config-versions`
    /// header (default: when `VERCEL=1`). Requests without the header fall
    /// back to age-based refreshes.
    pub fn version_headers(mut self, enabled: bool) -> Self {
        self.version_headers = Some(enabled);
        self
    }

    /// Names this client in usage reports and logs.
    pub fn client_name(mut self, name: impl Into<String>) -> Self {
        self.client_name = Some(name.into());
        self
    }

    /// Attributes reports to this environment (default `VERCEL_ENV`). Does not
    /// select the environment flags are evaluated in.
    pub fn metric_environment(mut self, environment: MetricEnvironment) -> Self {
        self.metric_environment = Some(environment);
        self
    }

    /// Reports evaluation counts for the dashboard charts (default `true`).
    /// Config reads, which Vercel uses for billing, are always reported.
    pub fn evaluation_metrics(mut self, enabled: bool) -> Self {
        self.evaluation_metrics = Some(enabled);
        self
    }

    /// Builds the client, taking a snapshot of the process environment
    /// unless [`env`](Self::env) was given. Does no I/O; fails only on
    /// invalid configuration, e.g. an `FLAGS` value that is not an SDK key.
    pub fn build(self) -> Result<FlagsClient> {
        let env = self.env.unwrap_or_else(Env::from_process);
        let http = match self.http_client {
            Some(client) => client,
            None => vercel_core::http::build_client_with_tls(&self.tls.unwrap_or_default())?,
        };
        // A deployment's own token: never minted from a CLI login.
        let deployment = |oidc: Option<OidcClient>| -> Result<auth::DeploymentOidc> {
            let client = match oidc {
                Some(client) => client,
                None => OidcClient::builder()
                    .env(env.clone())
                    .without_local_refresh()
                    .build()?,
            };
            Ok(auth::DeploymentOidc::new(client))
        };
        let auth = if let Some(provider) = self.token_provider {
            Auth::Provider(provider)
        } else if let Some(key) = &self.sdk_key {
            Auth::SdkKey(auth::parse_sdk_key(key)?, deployment(self.oidc)?)
        } else if let Some(key) = env.token(auth::SDK_KEY_ENV)? {
            Auth::SdkKey(auth::parse_sdk_key(&key)?, deployment(self.oidc)?)
        } else {
            let client = match self.oidc {
                Some(client) => client,
                None => {
                    let builder = OidcClient::builder().env(env.clone());
                    // Minting from a CLI login reuses the client's pool.
                    #[cfg(feature = "local-refresh")]
                    let builder = builder.http_client(http.clone());
                    builder.build()?
                }
            };
            Auth::Oidc(auth::DeploymentOidc::new(client))
        };
        let api_url = self
            .api_url
            .unwrap_or_else(|| FlagsClient::DEFAULT_API_URL.to_owned());
        let api_url = reqwest::Url::parse(&api_url).map_err(|_| {
            vercel_core::Error::config(format!("invalid Vercel Flags API URL: {api_url}"))
        })?;
        let user_agent = header_value(&vercel_core::http::user_agent(
            "flags",
            env!("CARGO_PKG_VERSION"),
        ))?;
        let vercel_env = env.get("VERCEL_ENV").map(header_value).transpose()?;
        let metric_environment = match self.metric_environment {
            Some(env) => Some(HeaderValue::from_static(env.as_str())),
            None => vercel_env.clone(),
        };
        let source_project = self.project.as_deref().map(header_value).transpose()?;
        Ok(FlagsClient {
            inner: Arc::new(Inner {
                http,
                auth,
                source_project,
                api_url,
                user_agent,
                vercel_env,
                retry: self
                    .retry
                    .unwrap_or_else(|| RetryPolicy::new(FlagsClient::DEFAULT_RETRIES)),
                timeout: self.timeout.unwrap_or(FlagsClient::DEFAULT_TIMEOUT),
                version_headers: self
                    .version_headers
                    .unwrap_or_else(|| env.get("VERCEL") == Some("1")),
                on_vercel: env.on_vercel(),
                offline: self.offline,
                swr: self
                    .swr
                    .unwrap_or(FlagsClient::DEFAULT_STALE_WHILE_REVALIDATE),
                stale_if_error: self.stale_if_error,
                cache: Cache::new(self.datafile),
                reports: Reports::new(
                    &env,
                    self.evaluation_metrics.unwrap_or(true),
                    self.client_name,
                    metric_environment,
                ),
                sync: SyncState::default(),
                unauthorized: AtomicBool::new(false),
            }),
        })
    }
}
