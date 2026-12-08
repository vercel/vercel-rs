//! The [`DriveClient`] and its builder.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http::HeaderValue;
use vercel_core::{Context, RetryPolicy};

use crate::credentials::{DefaultCredentials, DriveCredentials, DriveCredentialsProvider};
use crate::ops::{DeleteRequest, ForkRequest, GetOrCreateRequest, GetRequest, ListRequest};
use crate::{Region, Result};

/// A Vercel Drives client.
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`. Every operation returns a
/// request builder: set options, then `.send().await` (or just `.await`).
///
/// Drives always belong to the project the client's credentials are for
/// ([`credentials`](crate::credentials)).
///
/// ```no_run
/// # async fn run() -> vercel_drives::Result<()> {
/// use vercel_drives::DriveClient;
/// use vercel_drives::vercel_core::Context;
///
/// let ctx = Context::from_env()?; // once, shared by every SDK client
/// let drives = DriveClient::new(&ctx)?;
/// let cache = drives.get_or_create("cache").region("sfo1").await?;
/// println!("{} ({} created: {})", cache.drive.name, cache.drive.id, cache.created);
/// let copy = drives.fork(&cache.drive.name, "cache-copy").await?;
/// drives.delete(&copy.name).await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct DriveClient {
    pub(crate) inner: Arc<Inner>,
    /// The app's context, or the request's ([`DriveClient::with_context`]).
    pub(crate) context: Context,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    pub(crate) credentials: Arc<dyn DriveCredentialsProvider>,
    /// `<api_url>/v1/drives`.
    pub(crate) drives_url: reqwest::Url,
    pub(crate) user_agent: HeaderValue,
    pub(crate) retry: RetryPolicy,
    pub(crate) timeout: Option<Duration>,
    pub(crate) region: Option<Region>,
}

impl fmt::Debug for DriveClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("DriveClient")
            .field("drives_url", &inner.drives_url.as_str())
            .field("retry", &inner.retry)
            .field("timeout", &inner.timeout)
            .field("region", &inner.region)
            .finish_non_exhaustive()
    }
}

impl DriveClient {
    /// The default Vercel API endpoint, which serves Drives under `/v1/drives`.
    pub const DEFAULT_API_URL: &'static str = "https://api.vercel.com";

    /// The largest page [`ListRequest::limit`] accepts.
    pub const MAX_PAGE_SIZE: u32 = 50;

    /// Retries after the first attempt, matching Vercel's other Drives SDKs.
    pub const DEFAULT_RETRIES: u32 = 2;

    /// Starts configuring a client built from `context`: its environment
    /// and connection pool, shared by every SDK client of the app.
    pub fn builder(context: &Context) -> DriveClientBuilder {
        DriveClientBuilder {
            context: context.clone(),
            credentials: None,
            api_url: None,
            timeout: None,
            retry: None,
            region: None,
        }
    }

    /// A client built from `context` with [`DefaultCredentials`]. Same as
    /// `DriveClient::builder(context).build()`.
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

    /// Looks a Drive up by name or id, without creating it. A missing Drive
    /// is a `404` ([`Error::is_not_found`](crate::Error::is_not_found)).
    pub fn get(&self, name_or_id: impl Into<String>) -> GetRequest {
        GetRequest::new(self.clone(), name_or_id.into())
    }

    /// Returns the Drive named `name`, creating it if there is none;
    /// [`GetOrCreateDrive::created`](crate::GetOrCreateDrive::created) says
    /// which. An existing Drive must be in the requested region.
    pub fn get_or_create(&self, name: impl Into<String>) -> GetOrCreateRequest {
        GetOrCreateRequest::new(self.clone(), name.into())
    }

    /// Forks the Drive named `source` into a new, independent Drive named
    /// `name`, with a copy of its committed data, its region and its maximum
    /// size. Fails with `404` if there is no source, and `409` if `name` is
    /// taken or the source is uninitialized.
    pub fn fork(&self, source: impl Into<String>, name: impl Into<String>) -> ForkRequest {
        ForkRequest::new(self.clone(), source.into(), name.into())
    }

    /// Deletes the Drive named `name` and returns it. A Drive must be
    /// unmounted before it can be deleted.
    ///
    /// Deletion is by name, not id: if the name now refers to a replacement
    /// Drive, that is the one deleted. Compare the returned
    /// [`Drive::id`](crate::Drive::id) when that matters.
    pub fn delete(&self, name: impl Into<String>) -> DeleteRequest {
        DeleteRequest::new(self.clone(), name.into())
    }

    /// Lists the project's Drives, one page per [`send`](ListRequest::send)
    /// or every page with [`pages`](ListRequest::pages).
    pub fn list(&self) -> ListRequest {
        ListRequest::new(self.clone())
    }

    pub(crate) fn credentials(
        &self,
    ) -> impl Future<Output = vercel_core::Result<DriveCredentials>> + Send + 'static + use<> {
        self.inner.credentials.credentials(&self.context)
    }
}

/// Configures a [`DriveClient`]. Created by [`DriveClient::builder`].
#[must_use]
pub struct DriveClientBuilder {
    context: Context,
    credentials: Option<Arc<dyn DriveCredentialsProvider>>,
    api_url: Option<String>,
    timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    region: Option<Region>,
}

impl fmt::Debug for DriveClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveClientBuilder")
            .field("context", &self.context)
            .field("credentials", &self.credentials.as_ref().map(|_| "***"))
            .field("api_url", &self.api_url)
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .field("region", &self.region)
            .finish()
    }
}

impl DriveClientBuilder {
    /// Uses `provider` instead of [`DefaultCredentials`]: fixed
    /// [`DriveCredentials`], or any [`DriveCredentialsProvider`] such as
    /// [`credentials::from_fn`](crate::credentials::from_fn).
    pub fn credentials(mut self, provider: impl DriveCredentialsProvider) -> Self {
        self.credentials = Some(Arc::new(provider));
        self
    }

    /// Uses this Vercel API endpoint instead of
    /// [`DriveClient::DEFAULT_API_URL`]; a path is kept, before `/v1/drives`.
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Total timeout for each request attempt, instead of the pool's own
    /// ([`vercel_core::http::DEFAULT_TIMEOUT`] unless configured otherwise).
    /// A timed-out attempt is retried. For a deadline on a whole operation,
    /// retries included, wrap its future in `tokio::time::timeout`.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The retry policy for transport failures, `429` and `5xx`. Defaults
    /// to [`DriveClient::DEFAULT_RETRIES`] retries with 400 ms, then 800 ms,
    /// backoff plus jitter.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// The region of Drives that [`get_or_create`](DriveClient::get_or_create)
    /// creates without one of its own. Without it, no region is sent and the
    /// API places the Drive; [`Region::Current`] uses the function's region.
    pub fn region(mut self, region: impl Into<Region>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Builds the client. Fails if the [`api_url`](Self::api_url) is not a
    /// base URL, or the context's pool cannot be built.
    pub fn build(self) -> Result<DriveClient> {
        let http = self.context.http_client()?;
        let api_url = self
            .api_url
            .unwrap_or_else(|| DriveClient::DEFAULT_API_URL.to_owned());
        let invalid = || vercel_core::Error::config(format!("invalid Vercel API URL: {api_url}"));
        let mut drives_url = reqwest::Url::parse(&api_url).map_err(|_| invalid())?;
        drives_url.set_fragment(None);
        drives_url.set_query(None);
        drives_url
            .path_segments_mut()
            .map_err(|_| invalid())?
            .pop_if_empty()
            .extend(["v1", "drives"]);
        let user_agent = HeaderValue::try_from(vercel_core::http::user_agent(
            "drives",
            env!("CARGO_PKG_VERSION"),
        ))
        .map_err(|_| vercel_core::Error::config("invalid User-Agent"))?;
        Ok(DriveClient {
            inner: Arc::new(Inner {
                http,
                credentials: self
                    .credentials
                    .unwrap_or_else(|| Arc::new(DefaultCredentials)),
                drives_url,
                user_agent,
                retry: self.retry.unwrap_or_else(default_retry),
                timeout: self.timeout,
                region: self.region,
            }),
            context: self.context,
        })
    }
}

/// Two retries waiting 400–800 ms, then 800–1600 ms, as vercel-py's Drives
/// and Sandbox SDKs do.
fn default_retry() -> RetryPolicy {
    RetryPolicy::new(DriveClient::DEFAULT_RETRIES)
        .with_backoff(Duration::from_millis(400), Duration::from_secs(2))
}
