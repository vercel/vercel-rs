//! The [`RuntimeCacheClient`], its builder and its configuration.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use vercel_core::env::Env;
use vercel_core::{Context, RetryPolicy};

use crate::Result;
use crate::ops::{DeleteRequest, ExpireTagsRequest, GetRequest, SetRequest};

/// Where the cache service is, set by the platform.
pub(crate) const ENDPOINT_VAR: &str = "RUNTIME_CACHE_ENDPOINT";
/// A JSON object of headers sent with every request, set by the platform.
pub(crate) const HEADERS_VAR: &str = "RUNTIME_CACHE_HEADERS";
/// The default request timeout in milliseconds.
pub(crate) const TIMEOUT_VAR: &str = "RUNTIME_CACHE_TIMEOUT";
/// `true` turns Runtime Cache off.
pub(crate) const DISABLE_VAR: &str = "RUNTIME_CACHE_DISABLE_BUILD_CACHE";

type KeyHash = Arc<dyn Fn(&str) -> String + Send + Sync>;

// @lat: [[runtime-cache#Client]]
/// A Vercel Runtime Cache client: JSON values by key, with a TTL and tags.
///
/// Cheap to clone (an `Arc` inside) and `Send + Sync`, so one client can be
/// shared across tasks, e.g. as axum `State`. Every operation returns a
/// request builder: set options, then `.send().await` (or just `.await`).
///
/// ```no_run
/// # async fn run() -> vercel_runtime_cache::Result<()> {
/// use std::time::Duration;
/// use vercel_runtime_cache::RuntimeCacheClient;
/// use vercel_runtime_cache::vercel_core::Context;
///
/// let ctx = Context::from_env()?; // once, shared by every SDK client
/// let cache = RuntimeCacheClient::builder(&ctx).namespace("products").build()?;
///
/// cache
///     .set("product:123", &["notebook", "pen"])
///     .ttl(Duration::from_secs(60))
///     .tag("catalog")
///     .await?;
/// let hit: Option<Vec<String>> = cache.get("product:123").await?;
/// cache.expire_tags(["catalog"]).await?;
/// # drop(hit); Ok(()) }
/// ```
#[derive(Clone)]
pub struct RuntimeCacheClient {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    /// With a trailing empty segment removed.
    endpoint: reqwest::Url,
    /// Every value marked sensitive.
    pub(crate) headers: HeaderMap,
    pub(crate) user_agent: Option<HeaderValue>,
    pub(crate) namespace: String,
    pub(crate) separator: String,
    pub(crate) hash: KeyHash,
    pub(crate) timeout: Duration,
    pub(crate) retry: RetryPolicy,
    pub(crate) max_entry_size: usize,
}

impl fmt::Debug for RuntimeCacheClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        // The endpoint and headers may carry routing data or credentials.
        f.debug_struct("RuntimeCacheClient")
            .field("namespace", &inner.namespace)
            .field("separator", &inner.separator)
            .field("timeout", &inner.timeout)
            .field("retry", &inner.retry)
            .field("max_entry_size", &inner.max_entry_size)
            .finish_non_exhaustive()
    }
}

impl Inner {
    pub(crate) fn url(&self, segment: &str) -> reqwest::Url {
        let mut url = self.endpoint.clone();
        // A cannot-be-a-base endpoint is refused when the client is built.
        if let Ok(mut path) = url.path_segments_mut() {
            path.push(segment);
        }
        url
    }
}

impl RuntimeCacheClient {
    /// The request timeout when neither the builder nor
    /// `RUNTIME_CACHE_TIMEOUT` sets one, as in Vercel's other SDKs.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

    /// The separator between a namespace and a hashed key.
    pub const DEFAULT_NAMESPACE_SEPARATOR: &'static str = "$";

    /// The largest cached value [`get`](Self::get) reads by default. The
    /// service stores at most 2 MB per entry.
    pub const DEFAULT_MAX_ENTRY_SIZE: usize = 4 * 1024 * 1024;

    /// Starts configuring a client built from `context`: its environment
    /// and connection pool, shared by every SDK client of the app.
    pub fn builder(context: &Context) -> RuntimeCacheClientBuilder {
        RuntimeCacheClientBuilder {
            context: context.clone(),
            namespace: String::new(),
            separator: String::new(),
            hash: None,
            timeout: None,
            retry: RetryPolicy::none(),
            max_entry_size: Self::DEFAULT_MAX_ENTRY_SIZE,
        }
    }

    /// A client built from `context` with every default. Same as
    /// `RuntimeCacheClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// Reads the value at `key`, decoded as `T`. A missing, stale or expired
    /// entry is `Ok(None)`; a cached JSON `null` is a hit (`Some` of `T`'s
    /// null, e.g. `Some(None)` for `T = Option<_>`).
    pub fn get<T: DeserializeOwned>(&self, key: impl Into<String>) -> GetRequest<T> {
        GetRequest::new(self.clone(), key.into())
    }

    /// Stores `value`, encoded as JSON, at `key`, replacing any entry there.
    pub fn set(&self, key: impl Into<String>, value: impl Serialize) -> SetRequest {
        SetRequest::new(self.clone(), key.into(), serde_json::to_vec(&value))
    }

    /// Removes the entry at `key`.
    pub fn delete(&self, key: impl Into<String>) -> DeleteRequest {
        DeleteRequest::new(self.clone(), key.into())
    }

    /// Expires every entry with any of `tags`, in every namespace. Success
    /// means the service accepted the request, not that every region has
    /// applied it yet.
    pub fn expire_tags<I>(&self, tags: I) -> ExpireTagsRequest
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        ExpireTagsRequest::new(self.clone(), tags.into_iter().map(Into::into).collect())
    }

    // @lat: [[runtime-cache#Keys]]
    /// The path segment of `key`'s entry: the namespace, its separator and
    /// the hashed key.
    pub(crate) fn item_key(&self, key: &str) -> String {
        let inner = &self.inner;
        let hashed = (inner.hash)(key);
        match inner.namespace.is_empty() {
            true => hashed,
            false => format!("{}{}{hashed}", inner.namespace, inner.separator),
        }
    }
}

/// The lowercase hex SHA-256 of the key's UTF-8 bytes, as in
/// `@vercel/functions` and `vercel-cache`.
pub(crate) fn default_key_hash(key: &str) -> String {
    use std::fmt::Write;

    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Configures a [`RuntimeCacheClient`]. Created by
/// [`RuntimeCacheClient::builder`].
#[must_use]
pub struct RuntimeCacheClientBuilder {
    context: Context,
    namespace: String,
    separator: String,
    hash: Option<KeyHash>,
    timeout: Option<Duration>,
    retry: RetryPolicy,
    max_entry_size: usize,
}

impl fmt::Debug for RuntimeCacheClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeCacheClientBuilder")
            .field("context", &self.context)
            .field("namespace", &self.namespace)
            .field("separator", &self.separator)
            .field("hash", &self.hash.as_ref().map(|_| "custom"))
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .field("max_entry_size", &self.max_entry_size)
            .finish()
    }
}

impl RuntimeCacheClientBuilder {
    /// Prefixes every hashed key with `namespace` and the
    /// [`namespace_separator`](Self::namespace_separator), keeping the keys
    /// of different parts of an app apart. Clients of Vercel's other SDKs
    /// with the same namespace share entries with this one.
    ///
    /// A namespace is not an access-control boundary: tags are shared
    /// across namespaces.
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// The separator between the namespace and the hashed key, instead of
    /// [`RuntimeCacheClient::DEFAULT_NAMESPACE_SEPARATOR`]. An empty one
    /// keeps the default, as in Vercel's other SDKs.
    pub fn namespace_separator(mut self, separator: impl Into<String>) -> Self {
        self.separator = separator.into();
        self
    }

    /// Hashes keys with `hash` instead of the lowercase hex SHA-256 of their
    /// UTF-8 bytes. Entries are then shared only with clients that hash the
    /// same way.
    pub fn key_hash(mut self, hash: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        self.hash = Some(Arc::new(hash));
        self
    }

    /// Total timeout for each request attempt, response body included,
    /// instead of `RUNTIME_CACHE_TIMEOUT` (milliseconds) or
    /// [`RuntimeCacheClient::DEFAULT_TIMEOUT`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Retries transport failures, `429` and `5xx` with `retry`. The default
    /// is [`RetryPolicy::none`], to match Vercel's other Runtime Cache SDKs,
    /// none of which retry. Every operation is idempotent, so retrying
    /// is safe; it is most useful for `set` and `expire_tags`, whose failure
    /// otherwise leaves stale data behind. Each attempt has the client's
    /// [`timeout`](Self::timeout); for a deadline on the whole operation,
    /// wrap its future in `tokio::time::timeout`.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// The largest cached value [`get`](RuntimeCacheClient::get) reads,
    /// instead of [`RuntimeCacheClient::DEFAULT_MAX_ENTRY_SIZE`]; a larger
    /// one is [`Error::ResponseTooLarge`](crate::Error::ResponseTooLarge).
    pub fn max_entry_size(mut self, bytes: usize) -> Self {
        self.max_entry_size = bytes;
        self
    }

    // @lat: [[runtime-cache#Configuration]]
    /// Builds the client. Fails as [`Error::Core`](crate::Error::Core) when Runtime Cache is not
    /// available in this environment (its variables are missing or invalid,
    /// or `RUNTIME_CACHE_DISABLE_BUILD_CACHE` is `true`), or the context's
    /// pool cannot be built.
    pub fn build(self) -> Result<RuntimeCacheClient> {
        let env = self.context.env();
        let timeout = match self.timeout {
            Some(timeout) => timeout,
            None => timeout_from_env(env)?,
        };
        if env.get(DISABLE_VAR) == Some("true") {
            return Err(vercel_core::Error::config(format!(
                "Runtime Cache is disabled: {DISABLE_VAR} is true"
            ))
            .into());
        }
        let endpoint = env
            .get(ENDPOINT_VAR)
            .ok_or_else(|| unavailable(ENDPOINT_VAR, "is not set"))?;
        // The headers may hold credentials, so the errors should never include them.
        let headers = env
            .token(HEADERS_VAR)?
            .ok_or_else(|| unavailable(HEADERS_VAR, "is not set"))?;
        let endpoint = parse_endpoint(endpoint)?;
        let headers = parse_headers(headers.expose())?;
        let http = self.context.http_client()?;
        let separator = match self.separator.is_empty() {
            true => RuntimeCacheClient::DEFAULT_NAMESPACE_SEPARATOR.to_owned(),
            false => self.separator,
        };
        let user_agent = vercel_core::http::user_agent("runtime-cache", env!("CARGO_PKG_VERSION"));
        Ok(RuntimeCacheClient {
            inner: Arc::new(Inner {
                http,
                endpoint,
                headers,
                user_agent: HeaderValue::try_from(user_agent).ok(),
                namespace: self.namespace,
                separator,
                hash: self.hash.unwrap_or_else(|| Arc::new(default_key_hash)),
                timeout,
                retry: self.retry,
                max_entry_size: self.max_entry_size,
            }),
        })
    }
}

fn timeout_from_env(env: &Env) -> Result<Duration, vercel_core::Error> {
    let Some(raw) = env.get(TIMEOUT_VAR) else {
        return Ok(RuntimeCacheClient::DEFAULT_TIMEOUT);
    };
    match raw.parse::<u64>() {
        Ok(ms) if ms > 0 => Ok(Duration::from_millis(ms)),
        _ => Err(unavailable(
            TIMEOUT_VAR,
            "must be a positive whole number of milliseconds",
        )),
    }
}

fn unavailable(name: &str, problem: &str) -> vercel_core::Error {
    vercel_core::Error::config(format!("Runtime Cache is not available: {name} {problem}"))
}

fn parse_endpoint(raw: &str) -> Result<reqwest::Url, vercel_core::Error> {
    let invalid = || unavailable(ENDPOINT_VAR, "must be an absolute HTTP(S) URL");
    let mut endpoint = reqwest::Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(endpoint.scheme(), "http" | "https") {
        return Err(invalid());
    }
    endpoint
        .path_segments_mut()
        .map_err(|_| invalid())?
        .pop_if_empty();
    Ok(endpoint)
}

/// A JSON object of string headers, every value marked sensitive.
fn parse_headers(raw: &str) -> Result<HeaderMap, vercel_core::Error> {
    let invalid = || unavailable(HEADERS_VAR, "must be a JSON object of HTTP headers");
    let object: HashMap<String, String> = serde_json::from_str(raw).map_err(|_| invalid())?;
    let mut headers = HeaderMap::with_capacity(object.len());
    for (name, value) in object {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        let mut value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| invalid())?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(vars: &[(&str, &str)]) -> Context {
        let mut all = vec![
            (ENDPOINT_VAR, "https://cache.test/v1/suspense-cache/"),
            (HEADERS_VAR, "{}"),
        ];
        all.extend_from_slice(vars);
        Context::builder()
            .env(all.into_iter().collect())
            .build()
            .unwrap()
    }

    // @lat: [[tests#vercel-runtime-cache#Invalid configuration names the variable]]
    #[test]
    fn invalid_configuration_names_the_variable() {
        for (name, value) in [
            (ENDPOINT_VAR, ""),
            (ENDPOINT_VAR, "ftp://cache.test"),
            (ENDPOINT_VAR, "/relative"),
            (HEADERS_VAR, ""),
            (HEADERS_VAR, "null"),
            (HEADERS_VAR, "[]"),
            (HEADERS_VAR, r#"{"a":null}"#),
            (HEADERS_VAR, r#"{"a":1}"#),
            (HEADERS_VAR, r#"{"a":"x\r\ny"}"#),
            (HEADERS_VAR, r#"{"bad name":"secret"}"#),
            (TIMEOUT_VAR, "0"),
            (TIMEOUT_VAR, "-1"),
            (TIMEOUT_VAR, "soon"),
            (DISABLE_VAR, "true"),
        ] {
            let err = match RuntimeCacheClient::new(&context(&[(name, value)])) {
                Ok(_) => panic!("{name}={value:?} was accepted"),
                Err(err) => err.to_string(),
            };
            assert!(err.contains(name), "{name}={value:?}: {err}");
            assert!(!err.contains("secret"), "{name}={value:?} leaked: {err}");
        }
    }

    #[test]
    fn configuration_is_read_from_the_environment() {
        let client = RuntimeCacheClient::new(&context(&[
            (HEADERS_VAR, r#"{"x-runtime-routing":"route"}"#),
            (TIMEOUT_VAR, "1500"),
        ]))
        .unwrap();
        let inner = &client.inner;
        assert_eq!(
            inner.endpoint.as_str(),
            "https://cache.test/v1/suspense-cache"
        );
        assert_eq!(inner.headers["x-runtime-routing"], "route");
        assert!(inner.headers["x-runtime-routing"].is_sensitive());
        assert_eq!(inner.timeout, Duration::from_millis(1500));

        // A timeout given to the builder wins, so the variable is not read.
        let client = RuntimeCacheClient::builder(&context(&[(TIMEOUT_VAR, "soon")]))
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert_eq!(client.inner.timeout, Duration::from_secs(1));
    }

    // @lat: [[tests#vercel-runtime-cache#Keys hash like the other SDKs]]
    #[test]
    fn keys_hash_like_the_other_sdks() {
        #[derive(serde::Deserialize)]
        struct Vector {
            key: String,
            namespace: String,
            separator: String,
            wire: String,
        }
        let vectors: Vec<Vector> =
            serde_json::from_str(include_str!("../tests/data/wire-keys.json")).unwrap();
        assert!(!vectors.is_empty());
        let ctx = context(&[]);
        for vector in vectors {
            let client = RuntimeCacheClient::builder(&ctx)
                .namespace(&vector.namespace)
                .namespace_separator(&vector.separator)
                .build()
                .unwrap();
            assert_eq!(client.item_key(&vector.key), vector.wire);
        }
    }

    #[test]
    fn keys_are_one_escaped_path_segment() {
        let ctx = context(&[]);
        let client = RuntimeCacheClient::builder(&ctx)
            .key_hash(str::to_owned)
            .build()
            .unwrap();
        let url = client.inner.url(&client.item_key("a/b?c#d%e f"));
        assert_eq!(
            url.as_str(),
            "https://cache.test/v1/suspense-cache/a%2Fb%3Fc%23d%25e%20f"
        );
    }
}
