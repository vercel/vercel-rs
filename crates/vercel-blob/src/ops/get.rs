use std::time::Duration;

use http::{HeaderValue, StatusCode, header};
use reqwest::Url;
use vercel_core::ApiError;

use crate::blob_ref::Target;
use crate::idle;
use crate::request::read_error_body;
use crate::{Access, BlobClient, BlobRef, Error, GetBlob, Result, pathname};

/// Downloads a blob. Created by [`BlobClient::get`].
///
/// Unlike API calls, downloads are not retried, matching Vercel's other Blob
/// SDKs: the body is streamed to the caller as it arrives.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetRequest {
    client: BlobClient,
    blob: BlobRef,
    access: Option<Access>,
    use_cache: bool,
    if_none_match: Option<String>,
    timeout: Option<Duration>,
}

impl GetRequest {
    pub(crate) fn new(client: BlobClient, blob: BlobRef) -> Self {
        Self {
            client,
            blob,
            access: None,
            use_cache: true,
            if_none_match: None,
            timeout: None,
        }
    }

    /// The blob's access level. Private blobs are fetched with the store
    /// token.
    ///
    /// By default it is read from the URL's host
    /// (`<store>.private.blob.vercel-storage.com`), and is
    /// [`Access::Public`] for pathnames. Setting it overrides both.
    pub fn access(mut self, access: Access) -> Self {
        self.access = Some(access);
        self
    }

    /// `false` bypasses the CDN cache (`?cache=0`) to read the latest version.
    /// Only private blobs support this; it is ignored for public ones.
    ///
    /// The CDN also caches misses: if a pathname was requested before it
    /// existed, reads may keep returning [`Error::NotFound`] for a while after
    /// it is uploaded. Bypass the cache when reading right after a write.
    pub fn use_cache(mut self, use_cache: bool) -> Self {
        self.use_cache = use_cache;
        self
    }

    /// Sends `If-None-Match`; a matching ETag yields a response where
    /// [`GetBlob::is_not_modified`] is `true` and the body is empty.
    pub fn if_none_match(mut self, etag: impl Into<String>) -> Self {
        self.if_none_match = Some(etag.into());
        self
    }

    /// Overrides the client's timeout. It bounds the wait for the response
    /// and then each wait for more of the body, not the whole download, so a
    /// large blob that keeps arriving needs no longer timeout. A pathname
    /// lookup for a token without a store id is a separate `head` request
    /// with the same duration; see [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request and returns once the response headers arrive. A
    /// missing blob is [`Error::NotFound`].
    pub async fn send(self) -> Result<GetBlob> {
        let inner = &self.client.inner;
        // Tokens are resolved only where used, as late as possible: a provider
        // may rotate credentials (and a `head` lookup takes a round trip), and
        // public downloads need none at all.
        let mut token = None;

        let (url, pathname, download_url) = match self.blob.target()? {
            Target::Url(url) => {
                if !pathname::is_blob_host(url) {
                    return Err(Error::invalid_input(
                        "the URL does not point to a Vercel Blob store; use a pathname instead",
                    ));
                }
                (
                    url.clone(),
                    pathname::pathname_of(url),
                    pathname::download_url(url),
                )
            }
            Target::Pathname(path) => {
                let resolved = self.client.credentials().await?;
                match resolved.store_id() {
                    Some(store_id) => {
                        let access = self.access.unwrap_or_default();
                        let url = pathname::blob_url(store_id, path, access)?;
                        let download_url = pathname::download_url(&url);
                        // No network call before the download: still fresh.
                        token = Some(resolved.token().clone());
                        (url, path.trim_start_matches('/').to_owned(), download_url)
                    }
                    None => {
                        // Tokens without a store id cannot build URLs: ask the API,
                        // within the same timeout as the download.
                        let mut head = self.client.head(self.blob.clone());
                        if let Some(timeout) = self.timeout {
                            head = head.timeout(timeout);
                        }
                        let head = head.send().await?;
                        let url = Url::parse(&head.url)
                            .map_err(|_| Error::invalid_input("invalid blob URL"))?;
                        // Like a URL argument, the service's answer must name a
                        // Blob store before any token can be sent to it.
                        if !pathname::is_blob_host(&url) {
                            return Err(Error::invalid_input(
                                "the blob's URL does not point to a Vercel Blob store",
                            ));
                        }
                        // `resolved` predates the lookup; the download resolves anew.
                        (url, head.pathname, head.download_url)
                    }
                }
            }
        };
        let access = self
            .access
            .or_else(|| pathname::access_from_url(&url))
            .unwrap_or_default();
        // The token only travels over HTTPS: an `http://` blob URL, given or
        // resolved by `head`, would expose it to anyone on the network path.
        if access == Access::Private && url.scheme() != "https" {
            return Err(Error::invalid_input(
                "refusing to send the Blob token over plain HTTP: fetch private blobs by their https:// URL",
            ));
        }

        let mut request_url = url.clone();
        // The CDN accepts `cache=0` only for private stores.
        if !self.use_cache && access == Access::Private {
            pathname::set_query(&mut request_url, "cache", "0");
        }
        // The timeout bounds the wait for the response and then each wait for
        // more of the body, not the whole download (see `idle`).
        let timeout = self.timeout.unwrap_or(inner.timeout);
        let mut request = inner
            .http
            .get(request_url)
            .timeout(idle::NO_TOTAL_TIMEOUT)
            .header(header::USER_AGENT, inner.user_agent.clone());
        if access == Access::Private {
            let token = match token {
                Some(token) => token,
                None => self.client.credentials().await?.token().clone(),
            };
            request = request.bearer_auth(token.expose());
        }
        if let Some(etag) = &self.if_none_match {
            let etag = HeaderValue::try_from(etag.as_str())
                .map_err(|_| Error::invalid_input("ETag is not a valid header value"))?;
            request = request.header(header::IF_NONE_MATCH, etag);
        }

        let response = idle::within(timeout, async {
            let response = request.send().await?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                let headers = response.headers().clone();
                let body = read_error_body(response).await?;
                return Err(Error::NotFound(Box::new(ApiError::from_parts(
                    status, &headers, &body,
                ))));
            }
            if !status.is_success() && status != StatusCode::NOT_MODIFIED {
                let headers = response.headers().clone();
                let body = read_error_body(response).await?;
                return Err(Error::from_response(status, &headers, &body));
            }
            Ok(response)
        })
        .await?;
        Ok(GetBlob::new(
            &url,
            pathname,
            download_url,
            response,
            timeout,
        ))
    }
}
