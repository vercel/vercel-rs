use std::time::Duration;

use http::Method;

use crate::request::ApiCall;
use crate::{BlobClient, ListBlobs, ListMode, ListPage, ListPages, Result};

/// Lists blobs. Created by [`BlobClient::list`].
///
/// [`send`](Self::send) fetches one page; [`pages`](Self::pages) follows the
/// cursor through every page.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send`, `pages` or `.await` them"]
pub struct ListRequest {
    pub(crate) client: BlobClient,
    prefix: Option<String>,
    limit: Option<u32>,
    pub(crate) cursor: Option<String>,
    mode: Option<ListMode>,
    timeout: Option<Duration>,
}

impl ListRequest {
    pub(crate) fn new(client: BlobClient) -> Self {
        Self {
            client,
            prefix: None,
            limit: None,
            cursor: None,
            mode: None,
            timeout: None,
        }
    }

    /// Only lists pathnames starting with `prefix`.
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Maximum blobs per page (the service default is 1000).
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues from a previous page's [`ListPage::cursor`].
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Flat (default) or folder-style listing.
    pub fn mode(mut self, mode: ListMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Overrides the client's timeout for each page request attempt. Retries,
    /// backoff and later pages are additional time; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Fetches one page.
    pub async fn send(self) -> Result<ListPage> {
        let mut call = ApiCall::new(Method::GET, "").timeout(self.timeout);
        if let Some(limit) = self.limit {
            call = call.query("limit", limit.to_string());
        }
        if let Some(prefix) = self.prefix {
            call = call.query("prefix", prefix);
        }
        if let Some(cursor) = self.cursor {
            call = call.query("cursor", cursor);
        }
        if let Some(mode) = self.mode {
            call = call.query("mode", mode.as_str());
        }
        self.client.call_json(call).await
    }

    /// Every page, starting at [`cursor`](Self::cursor) (or the beginning),
    /// fetched lazily one request at a time. Ends after the last page or the
    /// first error.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
    /// let mut pages = client.list().prefix("reports/").pages();
    /// while let Some(page) = pages.next_page().await {
    ///     for item in page?.blobs {
    ///         println!("{} ({} bytes)", item.pathname, item.size);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    pub fn pages(self) -> ListPages {
        ListPages::new(self)
    }

    /// Every blob across pages, starting at [`cursor`](Self::cursor) (or the
    /// beginning), fetched lazily one page at a time. A failed page is an
    /// `Err` item and ends the stream. In [`ListMode::Folded`] only blobs
    /// are returned; [`pages`](Self::pages) also has the folders.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
    /// let mut blobs = client.list().prefix("reports/").blobs();
    /// while let Some(item) = blobs.next_blob().await {
    ///     let item = item?;
    ///     println!("{} ({} bytes)", item.pathname, item.size);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn blobs(self) -> ListBlobs {
        ListBlobs::new(self.pages())
    }
}
