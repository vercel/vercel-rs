//! Shared request plumbing for Blob API calls: headers, request ids, retries,
//! bounded body reads and JSON decoding.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use reqwest::Url;
use serde::de::DeserializeOwned;

use vercel_core::RetryPolicy;

use crate::client::{BlobClient, Inner};
use crate::idle::{self, Progress};
use crate::progress::RequestProgress;
use crate::upload::{Source, StreamBody, changed_size, read_chunks, source_failure};
use crate::{Body, Error, Result};

/// Largest successful API response buffered (list pages are well below this).
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Error bodies are truncated to this size before parsing.
const MAX_ERROR_BYTES: usize = 64 * 1024;

const STORE_ID: HeaderName = HeaderName::from_static("x-vercel-blob-store-id");
const REQUEST_ID: HeaderName = HeaderName::from_static("x-api-blob-request-id");
const REQUEST_ATTEMPT: HeaderName = HeaderName::from_static("x-api-blob-request-attempt");
const API_VERSION: HeaderName = HeaderName::from_static("x-api-version");
const PROXY_THROUGH_ALTERNATIVE_API: HeaderName =
    HeaderName::from_static("x-proxy-through-alternative-api");
const CONTENT_LENGTH: HeaderName = HeaderName::from_static("x-content-length");

/// The body of an API call, chosen so every retryable kind can be resent.
pub(crate) enum RequestBody {
    /// In memory: each attempt sends a cheap clone.
    Bytes(Body),
    /// A file of known length: each attempt reopens and streams it.
    File { path: PathBuf, len: u64 },
    /// A caller's stream: sent once, so calls with it are not retried.
    Stream(Source),
}

impl RequestBody {
    fn len(&self) -> Option<u64> {
        match self {
            Self::Bytes(body) => Some(body.len() as u64),
            Self::File { len, .. } => Some(*len),
            Self::Stream(_) => None,
        }
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(body) => body.fmt(f),
            Self::File { path, len } => f
                .debug_struct("File")
                .field("path", path)
                .field("len", len)
                .finish(),
            Self::Stream(_) => f.write_str("Stream"),
        }
    }
}

/// One logical Blob API call; retried as a whole.
#[derive(Debug)]
pub(crate) struct ApiCall {
    pub(crate) method: Method,
    /// Appended to the API URL: `""`, `"/delete"` or `"/mpu"`.
    pub(crate) path: &'static str,
    pub(crate) query: Vec<(&'static str, String)>,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Option<RequestBody>,
    pub(crate) timeout: Option<Duration>,
    /// Counts the body's bytes for the caller's `on_progress`.
    pub(crate) progress: Option<RequestProgress>,
}

impl ApiCall {
    pub(crate) fn new(method: Method, path: &'static str) -> Self {
        Self {
            method,
            path,
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
            progress: None,
        }
    }

    pub(crate) fn query(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.query.push((key, value.into()));
        self
    }

    pub(crate) fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers.extend(headers);
        self
    }

    pub(crate) fn body(mut self, body: Body) -> Self {
        self.body = Some(RequestBody::Bytes(body));
        self
    }

    pub(crate) fn request_body(mut self, body: RequestBody) -> Self {
        self.body = Some(body);
        self
    }

    pub(crate) fn progress(mut self, progress: Option<RequestProgress>) -> Self {
        self.progress = progress;
        self
    }

    pub(crate) fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }
}

impl BlobClient {
    /// Sends `call` and decodes the JSON response.
    pub(crate) async fn call_json<T: DeserializeOwned>(&self, call: ApiCall) -> Result<T> {
        let (headers, body) = self.call(call).await?;
        decode_json(&headers, &body)
    }

    // @lat: [[blob#Request Headers]]
    /// Sends `call` with retries; returns the headers and body of the first
    /// successful response.
    pub(crate) async fn call(&self, call: ApiCall) -> Result<(HeaderMap, Bytes)> {
        let inner = Arc::clone(&self.inner);
        let url = api_url(&inner, &call);

        // The request id is fixed for the whole call (it lets the service
        // correlate retries); the attempt header counts them.
        let first = self.credentials().await?;
        let store_id = first.store_id().unwrap_or_default();
        let request_id = HeaderValue::try_from(request_id(store_id, SystemTime::now()))
            .map_err(|_| Error::invalid_input("invalid store id in token"))?;
        let mut headers = base_headers(&inner, request_id, &call);
        if !store_id.is_empty()
            && let Ok(store_id) = HeaderValue::try_from(store_id)
        {
            headers.insert(STORE_ID, store_id);
        }
        let first_token = first.token().clone();
        let client = self.clone();
        let timeout = call.timeout.unwrap_or(inner.timeout);
        let method = call.method;
        let upload = call.progress;
        let (mut body, mut stream) = match call.body {
            Some(RequestBody::Stream(source)) => (None, Some(source)),
            other => (other, None),
        };
        // Requests with a body are bounded by inactivity, not total time, so
        // a steady upload (a part on a slow link, a large file) may take
        // longer than the timeout (see `idle`).
        let streamed = stream.is_some()
            || match &body {
                Some(RequestBody::Bytes(bytes)) => !bytes.is_empty(),
                Some(RequestBody::File { .. }) => true,
                Some(RequestBody::Stream(_)) | None => false,
            };
        // A stream cannot be replayed: one attempt only.
        let policy = if stream.is_some() {
            RetryPolicy::none()
        } else {
            inner.retry.clone()
        };

        let mut first_token = Some(first_token);
        policy
            .run(
                |attempt| {
                    // The first attempt reuses the token resolved above; retries
                    // resolve a fresh one.
                    let token = first_token.take();
                    let inner = Arc::clone(&inner);
                    let client = client.clone();
                    let progress = Progress::new();
                    // A retry counts its body again from the start.
                    if let Some(upload) = &upload {
                        upload.restart();
                    }
                    let total = if streamed {
                        idle::NO_TOTAL_TIMEOUT
                    } else {
                        timeout
                    };
                    let mut request = inner
                        .http
                        .request(method.clone(), url.clone())
                        .timeout(total)
                        .headers(headers.clone())
                        .header(REQUEST_ATTEMPT, attempt);
                    let mut failed = None;
                    let file = match &mut body {
                        Some(RequestBody::Bytes(bytes)) if bytes.is_empty() => {
                            request = request.body(bytes.to_reqwest());
                            None
                        }
                        Some(RequestBody::Bytes(bytes)) => {
                            // Zero-copy: the body is cut into frames as it is sent.
                            let chunk = Ok(bytes.as_bytes().clone());
                            let (body, source_failed) = StreamBody::wrap(
                                Box::pin(futures_util::stream::iter([chunk])),
                                Some(bytes.len() as u64),
                                progress.clone(),
                                upload.clone(),
                            );
                            request = request.body(body);
                            failed = Some(source_failed);
                            None
                        }
                        Some(RequestBody::File { path, len }) => Some((path.clone(), *len)),
                        Some(RequestBody::Stream(_)) | None => None,
                    };
                    if let Some(chunks) = stream.take() {
                        let (body, source_failed) =
                            StreamBody::wrap(chunks, None, progress.clone(), upload.clone());
                        request = request.body(body);
                        failed = Some(source_failed);
                    }
                    let body_progress = progress.clone();
                    let file_upload = upload.clone();
                    let attempt = async move {
                        if let Some((path, len)) = file {
                            let file = tokio::fs::File::open(&path)
                                .await
                                .map_err(|err| Error::Body(Box::new(err)))?;
                            // A file that changed size since `len` was read fails
                            // before anything is sent (the body checks the rest).
                            let now = file
                                .metadata()
                                .await
                                .map_err(|err| Error::Body(Box::new(err)))?
                                .len();
                            if now != len {
                                return Err(changed_size(len));
                            }
                            let (body, source_failed) = StreamBody::wrap(
                                read_chunks(file),
                                Some(len),
                                body_progress.clone(),
                                file_upload,
                            );
                            request = request.body(body);
                            failed = Some(source_failed);
                        }
                        let token = match token {
                            Some(token) => token,
                            None => client.credentials().await?.token().clone(),
                        };
                        // A failing upload source must stay `Error::Body` (not
                        // retried), not become a retryable transport error.
                        let response = match request.bearer_auth(token.expose()).send().await {
                            Ok(response) => response,
                            Err(err) => return Err(source_failure(failed, err)),
                        };
                        body_progress.touch(); // the response arrived, ending any allowance

                        let status = response.status();
                        let headers = response.headers().clone();
                        if status.is_success() {
                            let body = read_body(response, MAX_RESPONSE_BYTES).await?;
                            Ok((headers, body))
                        } else {
                            let body = read_error_body(response).await?;
                            Err(Error::from_response(status, &headers, &body))
                        }
                    };
                    async move {
                        if streamed {
                            idle::watch(timeout, &progress, attempt).await
                        } else {
                            attempt.await
                        }
                    }
                },
                Error::retry_decision,
            )
            .await
    }
}

/// The configured API URL with the operation's suffix appended to its path
/// (not its query) and the operation's query pairs after any configured ones.
fn api_url(inner: &Inner, call: &ApiCall) -> Url {
    let mut url = inner.api_url.clone();
    if !call.path.is_empty() {
        let path = format!("{}{}", url.path().trim_end_matches('/'), call.path);
        url.set_path(&path);
    }
    if !call.query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in &call.query {
            pairs.append_pair(key, value);
        }
    }
    url
}

fn base_headers(inner: &Inner, request_id: HeaderValue, call: &ApiCall) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::USER_AGENT, inner.user_agent.clone());
    headers.insert(REQUEST_ID, request_id);
    headers.insert(API_VERSION, inner.api_version.clone());
    if let Some(value) = &inner.proxy_through_alternative_api {
        headers.insert(PROXY_THROUGH_ALTERNATIVE_API, value.clone());
    }
    headers.extend(call.headers.clone());
    if inner.send_content_length
        && let Some(len) = call
            .body
            .as_ref()
            .and_then(RequestBody::len)
            .filter(|len| *len > 0)
    {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    headers
}

/// `<storeId>:<unix ms>:<8 hex>`, as the other Blob SDKs send it.
fn request_id(store_id: &str, now: SystemTime) -> String {
    let millis = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!("{store_id}:{millis}:{:08x}", fastrand::u32(..))
}

/// Reads a whole response body, failing if it exceeds `limit` bytes.
pub(crate) async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Bytes> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(Error::ResponseTooLarge { limit });
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if buf.len() + chunk.len() > limit {
            return Err(Error::ResponseTooLarge { limit });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.into())
}

/// Reads at most [`MAX_ERROR_BYTES`] of an error body; the rest is dropped.
pub(crate) async fn read_error_body(mut response: reqwest::Response) -> Result<Bytes> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = MAX_ERROR_BYTES - buf.len();
        buf.extend_from_slice(chunk.get(..room.min(chunk.len())).unwrap_or_default());
        if buf.len() >= MAX_ERROR_BYTES {
            break;
        }
    }
    Ok(buf.into())
}

fn decode_json<T: DeserializeOwned>(headers: &HeaderMap, body: &[u8]) -> Result<T> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if !content_type.is_some_and(is_json) {
        return Err(Error::UnexpectedContentType(
            content_type.map(str::to_owned),
        ));
    }
    serde_json::from_slice(body).map_err(Error::Decode)
}

fn is_json(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type.ends_with("+json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_id_format() {
        let now = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
        let id = request_id("store1", now);
        let parts: Vec<&str> = id.split(':').collect();
        assert_eq!(parts.len(), 3, "{id}");
        assert_eq!(parts[0], "store1");
        assert_eq!(parts[1], "1700000000123");
        assert_eq!(parts[2].len(), 8);
        assert!(parts[2].bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn recognises_json_content_types() {
        assert!(is_json("application/json"));
        assert!(is_json("Application/JSON; charset=utf-8"));
        assert!(is_json("application/problem+json"));
        assert!(!is_json("text/plain"));
        assert!(!is_json(""));
    }
}
