//! Request builders, one per operation.
//!
//! Each is created by a [`RuntimeCacheClient`] method, configured with
//! chained setters and finished with `.send().await`. Every builder also
//! implements [`IntoFuture`], so `.send()` may be left out:
//! `cache.delete("key").await?`.
//!
//! Only builders live here; everything they return is at the crate root.

use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use serde::de::DeserializeOwned;
use vercel_core::into_future;
use vercel_core::retry::{self, RetryDecision};
use vercel_core::token::BoxFuture;

use crate::{Error, Result, RuntimeCacheClient};

const CACHE_STATE: &str = "x-vercel-cache-state";
const REVALIDATE: &str = "x-vercel-revalidate";
const CACHE_TAGS: &str = "x-vercel-cache-tags";
const ITEM_NAME: &str = "x-vercel-cache-item-name";

/// Reads a value. Created by [`RuntimeCacheClient::get`].
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetRequest<T> {
    client: RuntimeCacheClient,
    key: String,
    value: PhantomData<fn() -> T>,
}

impl<T> Clone for GetRequest<T> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            key: self.key.clone(),
            value: PhantomData,
        }
    }
}

impl<T> fmt::Debug for GetRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GetRequest")
            .field("client", &self.client)
            .field("key", &self.key)
            .finish()
    }
}

impl<T: DeserializeOwned> GetRequest<T> {
    pub(crate) fn new(client: RuntimeCacheClient, key: String) -> Self {
        Self {
            client,
            key,
            value: PhantomData,
        }
    }

    // @lat: [[runtime-cache#Operations#Get]]
    /// Sends the request. `Ok(None)` is a miss: no entry, or one that is not
    /// fresh.
    pub async fn send(self) -> Result<Option<T>> {
        let client = self.client;
        let mut response = client
            .send(
                Method::GET,
                &client.item_key(&self.key),
                None,
                HeaderMap::new(),
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        check_status(&response)?;
        let fresh = response
            .headers()
            .get(CACHE_STATE)
            .is_some_and(|state| state.as_bytes().eq_ignore_ascii_case(b"fresh"));
        if !fresh {
            return Ok(None);
        }
        let limit = client.inner.max_entry_size;
        let mut body = Vec::new();
        let complete = vercel_core::http::read_capped(&mut response, limit, &mut body)
            .await
            .map_err(|err| Error::Http(err.without_url()))?;
        if !complete {
            return Err(Error::ResponseTooLarge { limit });
        }
        serde_json::from_slice(&body).map(Some).map_err(Error::Json)
    }
}

impl<T: DeserializeOwned + Send + 'static> IntoFuture for GetRequest<T> {
    type Output = Result<Option<T>>;
    type IntoFuture = BoxFuture<'static, Result<Option<T>>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// Stores a value. Created by [`RuntimeCacheClient::set`].
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct SetRequest {
    client: RuntimeCacheClient,
    key: String,
    body: serde_json::Result<Vec<u8>>,
    ttl: Option<Duration>,
    tags: Vec<String>,
    name: Option<String>,
}

impl fmt::Debug for SetRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The value may hold personal data; its size is enough to debug with.
        let body = self.body.as_ref().map(Vec::len);
        f.debug_struct("SetRequest")
            .field("client", &self.client)
            .field("key", &self.key)
            .field("body_len", &body)
            .field("ttl", &self.ttl)
            .field("tags", &self.tags)
            .field("name", &self.name)
            .finish()
    }
}

impl SetRequest {
    pub(crate) fn new(
        client: RuntimeCacheClient,
        key: String,
        body: serde_json::Result<Vec<u8>>,
    ) -> Self {
        Self {
            client,
            key,
            body,
            ttl: None,
            tags: Vec::new(),
            name: None,
        }
    }

    /// How long the entry stays fresh, sent in whole seconds (rounded up).
    /// Without it, or with zero, the service's default applies.
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// Adds a tag, for [`expire_tags`](RuntimeCacheClient::expire_tags).
    /// Tags are shared across namespaces and must not contain commas.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Adds several tags; see [`tag`](Self::tag).
    pub fn tags<I>(mut self, tags: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.tags.extend(tags.into_iter().map(Into::into));
        self
    }

    /// The entry's display name in Vercel's cache observability. Without
    /// one, none is sent: the key is never sent, only its hash.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    // @lat: [[runtime-cache#Operations#Set]]
    /// Sends the request.
    pub async fn send(self) -> Result<()> {
        let key = self.client.item_key(&self.key);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(ttl) = self.ttl {
            let seconds = ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0);
            if seconds > 0 {
                headers.insert(REVALIDATE, HeaderValue::from(seconds));
            }
        }
        if !self.tags.is_empty() {
            let tags = HeaderValue::try_from(joined_tags(&self.tags)?)
                .map_err(|_| Error::invalid_input("tags must not contain control characters"))?;
            headers.insert(CACHE_TAGS, tags);
        }
        if let Some(name) = self.name.filter(|name| !name.is_empty()) {
            let name = HeaderValue::from_bytes(name.as_bytes()).map_err(|_| {
                Error::invalid_input("the display name must not contain control characters")
            })?;
            headers.insert(ITEM_NAME, name);
        }
        let body = self.body.map_err(Error::Json)?;
        let response = self
            .client
            .send(Method::POST, &key, None, headers, Some(body))
            .await?;
        check_status(&response)
    }
}

into_future!(SetRequest => ());

/// Removes an entry. Created by [`RuntimeCacheClient::delete`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct DeleteRequest {
    client: RuntimeCacheClient,
    key: String,
}

impl DeleteRequest {
    pub(crate) fn new(client: RuntimeCacheClient, key: String) -> Self {
        Self { client, key }
    }

    /// Sends the request.
    pub async fn send(self) -> Result<()> {
        let response = self
            .client
            .send(
                Method::DELETE,
                &self.client.item_key(&self.key),
                None,
                HeaderMap::new(),
                None,
            )
            .await?;
        check_status(&response)
    }
}

into_future!(DeleteRequest => ());

/// Expires entries by tag. Created by [`RuntimeCacheClient::expire_tags`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct ExpireTagsRequest {
    client: RuntimeCacheClient,
    tags: Vec<String>,
}

impl ExpireTagsRequest {
    pub(crate) fn new(client: RuntimeCacheClient, tags: Vec<String>) -> Self {
        Self { client, tags }
    }

    // @lat: [[runtime-cache#Operations#Expire tags]]
    /// Sends the request.
    pub async fn send(self) -> Result<()> {
        let tags = joined_tags(&self.tags)?;
        let response = self
            .client
            .send(
                Method::POST,
                "revalidate",
                Some(("tags", &tags)),
                HeaderMap::new(),
                None,
            )
            .await?;
        check_status(&response)
    }
}

into_future!(ExpireTagsRequest => ());

/// The tags comma-separated, refusing any that would split on the way.
fn joined_tags(tags: &[String]) -> Result<String> {
    if let Some(tag) = tags.iter().find(|tag| tag.contains(',')) {
        return Err(Error::invalid_input(format!(
            "tag {tag:?} must not contain commas"
        )));
    }
    Ok(tags.join(","))
}

/// Only `200` is success, as in Vercel's other SDKs.
fn check_status(response: &reqwest::Response) -> Result<()> {
    match response.status() {
        StatusCode::OK => Ok(()),
        status => Err(Error::Status { status }),
    }
}

impl RuntimeCacheClient {
    // @lat: [[runtime-cache#Client#Retries]]
    /// Sends a request for `segment` with the platform's headers, then
    /// `headers`, and the client's timeout per attempt, retrying transport
    /// failures, `429` and `5xx` as the client's retry policy allows.
    async fn send(
        &self,
        method: Method,
        segment: &str,
        query: Option<(&str, &str)>,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response> {
        let inner = &self.inner;
        let mut url = inner.url(segment);
        if let Some((name, value)) = query {
            url.query_pairs_mut().append_pair(name, value);
        }
        let mut all = inner.headers.clone();
        if let Some(user_agent) = &inner.user_agent {
            all.entry(header::USER_AGENT)
                .or_insert_with(|| user_agent.clone());
        }
        all.extend(headers);
        let body = body.map(Bytes::from);
        inner
            .retry
            .run(
                |_attempt| {
                    let mut request = inner
                        .http
                        .request(method.clone(), url.clone())
                        .headers(all.clone())
                        .timeout(inner.timeout);
                    if let Some(body) = &body {
                        request = request.body(body.clone());
                    }
                    send_once(request)
                },
                |failure: &Failure| failure.decision,
            )
            .await
            .map_err(|failure| failure.error)
    }
}

/// A failed attempt and whether to retry it.
struct Failure {
    error: Error,
    decision: RetryDecision,
}

async fn send_once(request: reqwest::RequestBuilder) -> Result<reqwest::Response, Failure> {
    // The URL may carry routing data, so errors leave it out.
    let response = request.send().await.map_err(|err| Failure {
        decision: match retry::is_transient(&err) {
            true => RetryDecision::Retry,
            false => RetryDecision::Stop,
        },
        error: Error::Http(err.without_url()),
    })?;
    let status = response.status();
    let decision = match status {
        StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(response.headers()) {
            Some(delay) if !delay.is_zero() => RetryDecision::RetryAfter(delay),
            _ => RetryDecision::Retry,
        },
        _ if status.is_server_error() => RetryDecision::Retry,
        _ => return Ok(response),
    };
    Err(Failure {
        error: Error::Status { status },
        decision,
    })
}
