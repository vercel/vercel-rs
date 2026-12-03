//! The [`SandboxClient`] and its builder.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::Region;
use http::HeaderValue;
use vercel_core::credentials::{
    DefaultCredentials, ProjectCredentials, ProjectCredentialsProvider,
};
use vercel_core::{Context, RetryPolicy};

use crate::Result;
use crate::ops::{
    CreateRequest, DeleteSnapshotRequest, ForkRequest, GetOrCreateRequest, GetRequest,
    GetSessionRequest, GetSnapshotRequest, ListRequest, ListSessionsRequest, ListSnapshotsRequest,
    ResumeRequest,
};

/// A Vercel Sandbox client.
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`. Every operation returns a
/// request builder: set options, then `.send().await` (or just `.await`).
///
/// Sandboxes belong to the project the client's credentials are for
/// ([`vercel_core::credentials`]).
///
/// ```no_run
/// # async fn run() -> vercel_sandbox::Result<()> {
/// use vercel_sandbox::SandboxClient;
/// use vercel_sandbox::vercel_core::Context;
///
/// let ctx = Context::from_env()?; // once, shared by every SDK client
/// let sandboxes = SandboxClient::new(&ctx)?;
/// let sandbox = sandboxes.create().port(3000).await?;
/// println!("{} at {:?}", sandbox.name(), sandbox.info().url(3000));
/// sandbox.stop().await?;
/// sandbox.delete().await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct SandboxClient {
    pub(crate) inner: Arc<Inner>,
    /// The app's context, or the request's ([`SandboxClient::with_context`]).
    pub(crate) context: Context,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    pub(crate) credentials: Arc<dyn ProjectCredentialsProvider>,
    pub(crate) api_url: reqwest::Url,
    pub(crate) user_agent: HeaderValue,
    pub(crate) retry: RetryPolicy,
    pub(crate) timeout: Option<Duration>,
    pub(crate) region: Option<Region>,
}

impl fmt::Debug for SandboxClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("SandboxClient")
            .field("api_url", &inner.api_url.as_str())
            .field("retry", &inner.retry)
            .field("timeout", &inner.timeout)
            .field("region", &inner.region)
            .finish_non_exhaustive()
    }
}

impl SandboxClient {
    /// The default Sandbox API endpoint.
    pub const DEFAULT_API_URL: &'static str = "https://vercel.com/api";

    /// The largest page the list requests accept.
    pub const MAX_PAGE_SIZE: u32 = 50;

    /// Retries after the first attempt, matching Vercel's other Sandbox SDKs.
    pub const DEFAULT_RETRIES: u32 = 2;

    /// Starts configuring a client built from `context`: its environment
    /// and connection pool, shared by every SDK client of the app.
    pub fn builder(context: &Context) -> SandboxClientBuilder {
        SandboxClientBuilder {
            context: context.clone(),
            credentials: None,
            api_url: None,
            timeout: None,
            retry: None,
            region: None,
        }
    }

    /// A client built from `context` with [`DefaultCredentials`]. Same as
    /// `SandboxClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// This client with `context` instead, typically the request's
    /// ([`Context::with_headers`]): with OIDC credentials, requests then use
    /// the request's `x-vercel-oidc-token`. Settings and the connection pool
    /// stay shared.
    pub fn with_context(&self, context: &Context) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            context: context.clone(),
        }
    }

    /// Creates a sandbox and waits until it is running.
    pub fn create(&self) -> CreateRequest {
        CreateRequest::new(self.clone())
    }

    /// Creates a sandbox from the sandbox named `source`: from its current
    /// snapshot, or its image when it has none. The fork inherits the
    /// source's configuration except its Drive mounts; options set here
    /// replace what they name.
    pub fn fork(&self, source: impl Into<String>) -> ForkRequest {
        ForkRequest::new(self.clone(), source.into())
    }

    /// Looks a sandbox up by name without resuming it. A missing sandbox is
    /// a `404` ([`Error::is_not_found`](crate::Error::is_not_found)).
    pub fn get(&self, name: impl Into<String>) -> GetRequest {
        GetRequest::new(self.clone(), name.into())
    }

    /// Looks a sandbox up by name and starts a session if it is stopped.
    pub fn resume(&self, name: impl Into<String>) -> ResumeRequest {
        ResumeRequest::new(self.clone(), name.into())
    }

    /// Returns the sandbox named `name`, resumed, or creates it if there is
    /// none; [`GetOrCreateSandbox::created`](crate::GetOrCreateSandbox::created)
    /// says which. The creation options are used only when it is created.
    pub fn get_or_create(&self, name: impl Into<String>) -> GetOrCreateRequest {
        GetOrCreateRequest::new(self.clone(), name.into())
    }

    /// Lists the project's sandboxes, one page per
    /// [`send`](ListRequest::send) or every page with
    /// [`pages`](ListRequest::pages).
    pub fn list(&self) -> ListRequest {
        ListRequest::new(self.clone())
    }

    /// Looks a session up by id.
    pub fn session(&self, id: impl Into<String>) -> GetSessionRequest {
        GetSessionRequest::new(self.clone(), id.into())
    }

    /// Lists the project's sessions, across sandboxes unless narrowed with
    /// [`sandbox`](ListSessionsRequest::sandbox).
    pub fn sessions(&self) -> ListSessionsRequest {
        ListSessionsRequest::new(self.clone())
    }

    /// Looks a snapshot up by id. An id that names no snapshot is a `404`
    /// ([`Error::is_not_found`](crate::Error::is_not_found)), or a `400` if
    /// it is not a well-formed id. A deleted or evicted snapshot is still
    /// found, with status [`Deleted`](crate::snapshots::SnapshotStatus::Deleted).
    pub fn snapshot(&self, id: impl Into<String>) -> GetSnapshotRequest {
        GetSnapshotRequest::new(self.clone(), id.into())
    }

    /// Deletes a snapshot for good. A stopped sandbox whose current
    /// snapshot it was can then no longer be resumed (code
    /// `snapshot_not_found`); [`get_or_create`](Self::get_or_create)
    /// creates such a sandbox again.
    pub fn delete_snapshot(&self, id: impl Into<String>) -> DeleteSnapshotRequest {
        DeleteSnapshotRequest::new(self.clone(), id.into())
    }

    /// Lists the project's snapshots, across sandboxes unless narrowed with
    /// [`sandbox`](ListSnapshotsRequest::sandbox).
    pub fn snapshots(&self) -> ListSnapshotsRequest {
        ListSnapshotsRequest::new(self.clone())
    }

    pub(crate) fn credentials(
        &self,
    ) -> impl Future<Output = vercel_core::Result<ProjectCredentials>> + Send + 'static + use<>
    {
        self.inner.credentials.credentials(&self.context)
    }
}

/// Configures a [`SandboxClient`]. Created by [`SandboxClient::builder`].
#[must_use]
pub struct SandboxClientBuilder {
    context: Context,
    credentials: Option<Arc<dyn ProjectCredentialsProvider>>,
    api_url: Option<String>,
    timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    region: Option<Region>,
}

impl fmt::Debug for SandboxClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxClientBuilder")
            .field("context", &self.context)
            .field("credentials", &self.credentials.as_ref().map(|_| "***"))
            .field("api_url", &self.api_url)
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .field("region", &self.region)
            .finish()
    }
}

impl SandboxClientBuilder {
    /// Uses `provider` instead of [`DefaultCredentials`]: fixed
    /// [`ProjectCredentials`], or any [`ProjectCredentialsProvider`] such as
    /// [`credentials::from_fn`](vercel_core::credentials::from_fn).
    pub fn credentials(mut self, provider: impl ProjectCredentialsProvider) -> Self {
        self.credentials = Some(Arc::new(provider));
        self
    }

    /// Uses this Sandbox API endpoint instead of
    /// [`SandboxClient::DEFAULT_API_URL`]; a path is kept, before
    /// `/v2/sandboxes`.
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Total timeout for each request attempt, instead of the pool's own
    /// ([`vercel_core::http::DEFAULT_TIMEOUT`] unless configured otherwise).
    /// A timed-out attempt is retried. For a deadline on a whole operation,
    /// retries and waiting for a sandbox to boot included, wrap its future
    /// in `tokio::time::timeout`.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The retry policy for transport failures, `429` and `5xx`. Defaults
    /// to [`SandboxClient::DEFAULT_RETRIES`] retries with 400 ms, then
    /// 800 ms, backoff plus jitter.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// The region of sandboxes created or forked without one of their own.
    /// Without it, no region is sent and the API places the sandbox;
    /// [`Region::Current`] uses the function's region.
    pub fn region(mut self, region: impl Into<Region>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Builds the client. Fails if the [`api_url`](Self::api_url) is not a
    /// base URL, or the context's pool cannot be built.
    pub fn build(self) -> Result<SandboxClient> {
        let http = self.context.http_client()?;
        let api_url = self
            .api_url
            .unwrap_or_else(|| SandboxClient::DEFAULT_API_URL.to_owned());
        let invalid = || vercel_core::Error::config(format!("invalid Sandbox API URL: {api_url}"));
        let mut url = reqwest::Url::parse(&api_url).map_err(|_| invalid())?;
        if url.cannot_be_a_base() {
            return Err(invalid().into());
        }
        url.set_fragment(None);
        url.set_query(None);
        let user_agent = HeaderValue::try_from(vercel_core::http::user_agent(
            "sandbox",
            env!("CARGO_PKG_VERSION"),
        ))
        .map_err(|_| vercel_core::Error::config("invalid User-Agent"))?;
        Ok(SandboxClient {
            inner: Arc::new(Inner {
                http,
                credentials: self
                    .credentials
                    .unwrap_or_else(|| Arc::new(DefaultCredentials)),
                api_url: url,
                user_agent,
                retry: self.retry.unwrap_or_else(default_retry),
                timeout: self.timeout,
                region: self.region,
            }),
            context: self.context,
        })
    }
}

/// Two retries waiting 400–800 ms, then 800–1600 ms, as vercel-py's Sandbox
/// SDK does.
fn default_retry() -> RetryPolicy {
    RetryPolicy::new(SandboxClient::DEFAULT_RETRIES)
        .with_backoff(Duration::from_millis(400), Duration::from_secs(2))
}
