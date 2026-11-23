//! The [`BlobClient`] and its builder.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use http::HeaderValue;
use vercel_core::{Context, RetryPolicy, Token, TokenProvider};

use crate::credentials::{
    BlobCredentials, BlobCredentialsProvider, DefaultCredentials, ReadWriteTokens,
};
use crate::ops::{
    CopyRequest, CreateFolderRequest, CreateMultipartUploadRequest, DeleteRequest, GetRequest,
    HeadRequest, ListRequest, PutFileRequest, PutRequest, PutStreamRequest,
    ResumeMultipartUploadRequest,
};
use crate::{BlobRef, Body, Error, Result};

/// A Vercel Blob client.
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`. Every operation returns a request
/// builder: set options, then `.send().await` (or just `.await`).
///
/// ```no_run
/// # async fn run() -> vercel_blob::Result<()> {
/// use vercel_blob::vercel_core::Context;
/// use vercel_blob::{Access, BlobClient};
///
/// let ctx = Context::from_env()?; // once, shared by every SDK client
/// let client = BlobClient::new(&ctx)?; // BLOB_READ_WRITE_TOKEN
/// let uploaded = client
///     .put("reports/q3.csv", "region,total\nemea,42\n")
///     .access(Access::Private)
///     .content_type("text/csv")
///     .send()
///     .await?;
/// let meta = client.head(&uploaded).await?; // `.send()` is optional
/// println!("{} is {} bytes", meta.pathname, meta.size);
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct BlobClient {
    pub(crate) inner: Arc<Inner>,
    /// The app's context, or the request's ([`BlobClient::with_context`]).
    context: Context,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    credentials: Arc<dyn BlobCredentialsProvider>,
    /// Operation suffixes (`/delete`, `/mpu`) extend its path; its query is
    /// kept on every request.
    pub(crate) api_url: reqwest::Url,
    pub(crate) api_version: HeaderValue,
    pub(crate) user_agent: HeaderValue,
    pub(crate) retry: RetryPolicy,
    pub(crate) timeout: Duration,
    pub(crate) proxy_through_alternative_api: Option<HeaderValue>,
    pub(crate) send_content_length: bool,
}

impl fmt::Debug for BlobClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("BlobClient")
            .field("api_url", &inner.api_url.as_str())
            .field("retry", &inner.retry)
            .field("timeout", &inner.timeout)
            .finish_non_exhaustive()
    }
}

impl BlobClient {
    /// The default Blob API endpoint.
    pub const DEFAULT_API_URL: &'static str = "https://vercel.com/api/blob";

    /// The Blob API version sent as `x-api-version`, matching `@vercel/blob`
    /// (version 12 adds ETags to results).
    pub const API_VERSION: &'static str = "12";

    /// Default per-request timeout, matching Vercel's other Blob SDKs.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Default number of retries after the first attempt (`VERCEL_BLOB_RETRIES`
    /// overrides it).
    pub const DEFAULT_RETRIES: u32 = 10;

    /// Environment variables holding the read-write token, in lookup order.
    pub const TOKEN_ENV_VARS: [&'static str; 2] =
        ["BLOB_READ_WRITE_TOKEN", "VERCEL_BLOB_READ_WRITE_TOKEN"];

    /// The environment variable holding the id of the store a Vercel OIDC
    /// token is used for (`store_<id>` or `<id>`), set when a store is connected to a
    /// project.
    pub const STORE_ID_ENV_VAR: &'static str = "BLOB_STORE_ID";

    /// The longest pathname the service accepts, in characters.
    pub const MAX_PATHNAME_LENGTH: usize = crate::pathname::MAX_PATHNAME_LENGTH;

    /// Part size used by [`PutRequest::multipart`] (8 MiB).
    pub const MULTIPART_PART_SIZE: usize = crate::multipart::PART_SIZE;

    /// Smallest allowed part, except the last one (5 MiB).
    pub const MULTIPART_MIN_PART_SIZE: usize = crate::multipart::MIN_PART_SIZE;

    /// Parts uploaded concurrently by multipart uploads.
    pub const MULTIPART_CONCURRENCY: usize = crate::multipart::CONCURRENCY;

    /// Starts configuring a client built from `context`: its environment
    /// and connection pool, shared by every SDK client of the app.
    pub fn builder(context: &Context) -> BlobClientBuilder {
        BlobClientBuilder {
            context: context.clone(),
            credentials: None,
            timeout: None,
            retry: None,
            api_url: None,
        }
    }

    /// A client built from `context`, with [`DefaultCredentials`] and the
    /// `VERCEL_BLOB_*` settings in its environment. Same as
    /// `BlobClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// This client with `context` instead, typically the request's
    /// ([`Context::with_headers`]): with OIDC credentials, requests then use
    /// the request's `x-vercel-oidc-token`. Settings and the connection pool
    /// stay shared.
    ///
    /// ```no_run
    /// # use vercel_blob::BlobClient;
    /// # use vercel_blob::vercel_core::Context;
    /// // Built once at start-up and kept in the app's state, with
    /// // BLOB_STORE_ID set: no read-write token is needed.
    /// # fn app() -> vercel_blob::Result<()> {
    /// let ctx = Context::from_env()?;
    /// let blob = BlobClient::new(&ctx)?;
    /// # drop(blob); Ok(()) }
    ///
    /// // Per request: the request's copy sends its OIDC token.
    /// async fn handle(
    ///     blob: &BlobClient,
    ///     ctx: &Context,
    ///     headers: &http::HeaderMap,
    /// ) -> vercel_blob::Result<()> {
    ///     let blob = blob.with_context(&ctx.with_headers(headers));
    ///     blob.put("uploads/report.csv", "region,total\n").send().await?;
    ///     Ok(())
    /// }
    /// ```
    pub fn with_context(&self, context: &Context) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            context: context.clone(),
        }
    }

    /// The credentials for the next request attempt.
    pub(crate) async fn credentials(&self) -> Result<BlobCredentials> {
        self.inner.credentials.credentials(&self.context).await
    }

    /// Uploads `body` to `pathname`.
    ///
    /// Defaults match the other Blob SDKs: public access, no random suffix,
    /// and an existing blob at `pathname` is an error unless
    /// [`allow_overwrite`](PutRequest::allow_overwrite) is set. Large bodies
    /// can be sent in parallel parts with [`multipart`](PutRequest::multipart).
    pub fn put(&self, pathname: impl Into<String>, body: impl Into<Body>) -> PutRequest {
        PutRequest::new(self.clone(), pathname.into(), body.into())
    }

    /// Uploads a local file to `pathname`, streamed from disk so it never
    /// sits in memory whole. One request by default (retried by reopening
    /// the file); [`multipart`](PutFileRequest::multipart) sends it in parts.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
    /// let video = client.put_file("videos/talk.mp4", "talk.mp4").send().await?;
    /// # drop(video); Ok(()) }
    /// ```
    pub fn put_file(&self, pathname: impl Into<String>, path: impl AsRef<Path>) -> PutFileRequest {
        PutFileRequest::new(self.clone(), pathname.into(), path.as_ref().to_path_buf())
    }

    /// Uploads a stream of byte chunks, e.g. an axum request body
    /// (`body.into_data_stream()`), without buffering it whole.
    ///
    /// One chunked request by default, which is not retried because a stream
    /// cannot be replayed; with [`multipart`](PutStreamRequest::multipart) it
    /// is sent in parts and a failed part is retried from its buffered bytes.
    ///
    /// ```no_run
    /// # use futures_core::Stream;
    /// # async fn run(
    /// #     client: vercel_blob::BlobClient,
    /// #     chunks: impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + 'static,
    /// # ) -> vercel_blob::Result<()> {
    /// // `chunks` can be any stream of byte chunks, e.g. an axum request body
    /// // from `body.into_data_stream()`.
    /// let blob = client.put_stream("uploads/request.bin", chunks).send().await?;
    /// # drop(blob); Ok(()) }
    /// ```
    pub fn put_stream<S, B, E>(&self, pathname: impl Into<String>, chunks: S) -> PutStreamRequest
    where
        S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
        B: Into<Bytes>,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        PutStreamRequest::new(
            self.clone(),
            pathname.into(),
            crate::upload::from_stream(chunks),
        )
    }

    /// Fetches a blob's metadata.
    pub fn head(&self, blob: impl Into<BlobRef>) -> HeadRequest {
        HeadRequest::new(self.clone(), blob.into())
    }

    /// Lists blobs, one page per request; see [`ListRequest::pages`] for
    /// automatic pagination.
    pub fn list(&self) -> ListRequest {
        ListRequest::new(self.clone())
    }

    /// Deletes blobs. Deleting a blob that does not exist is not an error.
    pub fn delete<I>(&self, blobs: I) -> DeleteRequest
    where
        I: IntoIterator,
        I::Item: Into<BlobRef>,
    {
        DeleteRequest::new(self.clone(), blobs.into_iter().map(Into::into).collect())
    }

    /// Copies a blob to a new pathname.
    pub fn copy(&self, from: impl Into<BlobRef>, to: impl Into<String>) -> CopyRequest {
        CopyRequest::new(self.clone(), from.into(), to.into())
    }

    /// Creates a folder entry; a trailing `/` is added if missing.
    pub fn create_folder(&self, pathname: impl Into<String>) -> CreateFolderRequest {
        CreateFolderRequest::new(self.clone(), pathname.into())
    }

    /// Downloads a blob.
    ///
    /// The body is streamed: read it with [`GetBlob::bytes`](crate::GetBlob::bytes)
    /// or [`GetBlob::into_stream`](crate::GetBlob::into_stream).
    pub fn get(&self, blob: impl Into<BlobRef>) -> GetRequest {
        GetRequest::new(self.clone(), blob.into())
    }

    /// Starts a multipart upload you drive part by part, e.g. to stream a
    /// large file without holding it in memory. For in-memory bodies,
    /// [`PutRequest::multipart`] does all of this for you.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient, chunks: Vec<Vec<u8>>) -> vercel_blob::Result<()> {
    /// let upload = client.create_multipart_upload("videos/raw.mp4").send().await?;
    /// let mut parts = Vec::new();
    /// for (i, chunk) in chunks.into_iter().enumerate() {
    ///     // every part but the last must be at least 5 MiB
    ///     parts.push(upload.upload_part(i as u32 + 1, chunk).send().await?);
    /// }
    /// let blob = upload.complete(parts).send().await?;
    /// # drop(blob); Ok(()) }
    /// ```
    pub fn create_multipart_upload(
        &self,
        pathname: impl Into<String>,
    ) -> CreateMultipartUploadRequest {
        CreateMultipartUploadRequest::new(self.clone(), pathname.into())
    }

    /// Rebuilds the handle of an upload started earlier (possibly in another
    /// process) from its persisted ids and creation options, to upload the
    /// remaining parts and complete it. See
    /// [`MultipartUpload`](crate::MultipartUpload)'s lifecycle notes.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient, saved: Vec<(u32, String)>) -> vercel_blob::Result<()> {
    /// use vercel_blob::{Access, Part};
    ///
    /// let upload = client
    ///     .resume_multipart_upload("videos/raw.mp4", "the-upload-id", "the-key")
    ///     .access(Access::Private) // same options as at creation
    ///     .build()?;
    /// let parts = saved.into_iter().map(|(n, etag)| Part::new(n, etag));
    /// upload.complete(parts).send().await?;
    /// # Ok(()) }
    /// ```
    pub fn resume_multipart_upload(
        &self,
        pathname: impl Into<String>,
        upload_id: impl Into<String>,
        key: impl Into<String>,
    ) -> ResumeMultipartUploadRequest {
        ResumeMultipartUploadRequest::new(
            self.clone(),
            pathname.into(),
            upload_id.into(),
            key.into(),
        )
    }
}

/// Configures a [`BlobClient`]. Created by [`BlobClient::builder`].
///
/// Unset options fall back to the context's environment, then to the SDK
/// defaults.
#[must_use]
pub struct BlobClientBuilder {
    context: Context,
    credentials: Option<Arc<dyn BlobCredentialsProvider>>,
    timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    api_url: Option<String>,
}

impl fmt::Debug for BlobClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobClientBuilder")
            .field("context", &self.context)
            .field("credentials", &self.credentials.as_ref().map(|_| "***"))
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .field("api_url", &self.api_url)
            .finish()
    }
}

impl BlobClientBuilder {
    /// Uses this read-write token instead of the environment; same as
    /// `.credentials(BlobCredentials::read_write(token))`.
    pub fn token(self, token: impl Into<Token>) -> Self {
        self.credentials(BlobCredentials::read_write(token))
    }

    /// Resolves a read-write token from `provider` before every request
    /// attempt, for the store the token includes. For tokens that include
    /// none, such as Vercel OIDC tokens, use [`credentials`](Self::credentials)
    /// to give the store id as well.
    pub fn token_provider(self, provider: impl TokenProvider) -> Self {
        self.credentials(ReadWriteTokens(Arc::new(provider)))
    }

    /// Asks `provider` for the credentials before every request attempt,
    /// instead of [`DefaultCredentials`]; see [`crate::credentials`].
    pub fn credentials(mut self, provider: impl BlobCredentialsProvider) -> Self {
        self.credentials = Some(Arc::new(provider));
        self
    }

    /// Timeout for each HTTP request attempt (default
    /// [`BlobClient::DEFAULT_TIMEOUT`]). Applied per request, so it also governs
    /// injected pools. Operations can override it.
    ///
    /// This is **not** a deadline for the whole `send()`: retries, backoff,
    /// preliminary lookups and multipart steps can add time. To cap an entire
    /// operation, wrap its future in `tokio::time::timeout` (or a blocking
    /// call in your own deadline). Cancelling locally does not prove that the
    /// service did not complete the request.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> Result<(), Box<dyn std::error::Error>> {
    /// use std::time::Duration;
    ///
    /// let head = tokio::time::timeout(Duration::from_secs(10), client.head("a.txt")).await??;
    /// # drop(head); Ok(()) }
    /// ```
    ///
    /// # Timeout scopes
    ///
    /// - **Retries:** every API attempt gets a fresh timeout. Backoff and later
    ///   attempts are additional time.
    /// - **Requests without a body** (`head`, `list`, `create_folder`, `copy`
    ///   and multipart creation) must finish each attempt within it.
    /// - **Requests with a body** (`put`, `put_file`, `put_stream`, parts,
    ///   multipart completion and `delete`) are bounded by inactivity: sending
    ///   bytes restarts the timer, so a steady attempt can take longer. Once the
    ///   full upload body is sent, the wait may also allow 1 s per 8 MiB for
    ///   storage; any response ends that allowance.
    /// - **Multipart uploads** time creation, each part and completion
    ///   separately; there is no shared deadline. Streamed sources also fail when
    ///   waiting for their next chunk exceeds the timeout.
    /// - **Downloads** bound the wait for response headers and then each wait for
    ///   more body. Pathname lookups in `get` (for tokens without a store id) and
    ///   `copy` use a separate `head` request with the same duration.
    ///
    /// A larger value permits longer stalls; it does not limit how long a
    /// continuously progressing transfer may take.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Retry policy for API requests (default:
    /// [`BlobClient::DEFAULT_RETRIES`] retries, or `VERCEL_BLOB_RETRIES`).
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Overrides the API endpoint (default `VERCEL_BLOB_API_URL`, then
    /// [`BlobClient::DEFAULT_API_URL`]).
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Builds the client.
    pub fn build(self) -> Result<BlobClient> {
        let context = self.context;
        let vars = context.env();
        let env = EnvConfig::from_lookup(|name| vars.get(name).map(str::to_owned));
        let credentials = self
            .credentials
            .unwrap_or_else(|| Arc::new(DefaultCredentials));
        let http = context.http_client()?;
        let api_url = self
            .api_url
            .or(env.api_url)
            .unwrap_or_else(|| BlobClient::DEFAULT_API_URL.to_owned());
        let mut api_url = reqwest::Url::parse(&api_url)
            .map_err(|_| vercel_core::Error::config(format!("invalid Blob API URL: {api_url}")))?;
        let path = api_url.path().trim_end_matches('/').to_owned();
        api_url.set_path(&path);
        api_url.set_fragment(None);
        let api_version = header_value(
            env.api_version
                .as_deref()
                .unwrap_or(BlobClient::API_VERSION),
        )?;
        let proxy_through_alternative_api = env
            .proxy_through_alternative_api
            .as_deref()
            .map(header_value)
            .transpose()?;
        let user_agent = header_value(&vercel_core::http::user_agent(
            "blob",
            env!("CARGO_PKG_VERSION"),
        ))?;
        Ok(BlobClient {
            inner: Arc::new(Inner {
                http,
                credentials,
                api_url,
                api_version,
                user_agent,
                retry: self.retry.unwrap_or_else(|| {
                    RetryPolicy::new(env.retries.unwrap_or(BlobClient::DEFAULT_RETRIES))
                }),
                timeout: self.timeout.unwrap_or(BlobClient::DEFAULT_TIMEOUT),
                proxy_through_alternative_api,
                send_content_length: env.send_content_length,
            }),
            context,
        })
    }
}

fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::try_from(value).map_err(|_| {
        Error::Core(vercel_core::Error::config(format!(
            "invalid header value: {value:?}"
        )))
    })
}

// @lat: [[blob#Client Configuration]]
/// Non-secret settings read from the environment, as the other Blob SDKs do.
#[derive(Debug, Default, PartialEq, Eq)]
struct EnvConfig {
    api_url: Option<String>,
    api_version: Option<String>,
    retries: Option<u32>,
    proxy_through_alternative_api: Option<String>,
    send_content_length: bool,
}

impl EnvConfig {
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let first_non_empty = |names: [&str; 2]| {
            names
                .into_iter()
                .find_map(|name| get(name).filter(|v| !v.is_empty()))
        };
        Self {
            api_url: first_non_empty(["VERCEL_BLOB_API_URL", "NEXT_PUBLIC_VERCEL_BLOB_API_URL"]),
            api_version: first_non_empty([
                "VERCEL_BLOB_API_VERSION_OVERRIDE",
                "NEXT_PUBLIC_VERCEL_BLOB_API_VERSION_OVERRIDE",
            ]),
            retries: get("VERCEL_BLOB_RETRIES").and_then(|v| v.trim().parse().ok()),
            // Presence, not emptiness, decides: the other SDKs forward "" too.
            proxy_through_alternative_api: get("VERCEL_BLOB_PROXY_THROUGH_ALTERNATIVE_API")
                .or_else(|| get("NEXT_PUBLIC_VERCEL_BLOB_PROXY_THROUGH_ALTERNATIVE_API")),
            send_content_length: get("VERCEL_BLOB_USE_X_CONTENT_LENGTH").as_deref() == Some("1"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(vars: &[(&str, &str)]) -> EnvConfig {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        EnvConfig::from_lookup(|name| vars.get(name).cloned())
    }

    #[test]
    fn reads_env_config() {
        assert_eq!(env(&[]), EnvConfig::default());
        let config = env(&[
            ("VERCEL_BLOB_API_URL", ""),
            (
                "NEXT_PUBLIC_VERCEL_BLOB_API_URL",
                "https://proxy.example/api/blob",
            ),
            ("VERCEL_BLOB_API_VERSION_OVERRIDE", "12"),
            ("VERCEL_BLOB_RETRIES", "3"),
            ("NEXT_PUBLIC_VERCEL_BLOB_PROXY_THROUGH_ALTERNATIVE_API", "1"),
            ("VERCEL_BLOB_USE_X_CONTENT_LENGTH", "1"),
        ]);
        assert_eq!(
            config,
            EnvConfig {
                api_url: Some("https://proxy.example/api/blob".into()),
                api_version: Some("12".into()),
                retries: Some(3),
                proxy_through_alternative_api: Some("1".into()),
                send_content_length: true,
            }
        );
        assert_eq!(env(&[("VERCEL_BLOB_RETRIES", "lots")]).retries, None);
    }

    fn context() -> Context {
        Context::builder()
            .env(vercel_core::env::Env::default())
            .build()
            .unwrap()
    }

    #[test]
    fn debug_redacts_token() {
        let builder = BlobClient::builder(&context()).token("vercel_blob_rw_store_secret");
        let debug = format!("{builder:?}");
        assert!(!debug.contains("secret"), "{debug}");
        let blob = builder.build().unwrap();
        assert!(!format!("{blob:?}").contains("secret"));
    }

    #[test]
    fn rejects_invalid_api_url() {
        let err = BlobClient::builder(&context())
            .token("t")
            .api_url("not a url")
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("invalid Blob API URL"), "{err}");
    }

    #[test]
    fn client_is_send_sync_clone() {
        fn assert_traits<T: Send + Sync + Clone + 'static>() {}
        assert_traits::<BlobClient>();
    }
}
