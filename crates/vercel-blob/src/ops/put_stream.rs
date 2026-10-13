use std::fmt;
use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::progress::{OnProgress, Tracker};
use crate::request::{ApiCall, RequestBody};
use crate::upload::{self, Source};
use crate::{BlobClient, PutBlob, Result, UploadProgress, pathname};

/// Uploads a stream of byte chunks. Created by [`BlobClient::put_stream`].
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct PutStreamRequest {
    client: BlobClient,
    pathname: String,
    chunks: Source,
    options: PutOptions,
    timeout: Option<Duration>,
    multipart: bool,
    on_progress: Option<OnProgress>,
}

impl fmt::Debug for PutStreamRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PutStreamRequest")
            .field("pathname", &self.pathname)
            .field("options", &self.options)
            .field("timeout", &self.timeout)
            .field("multipart", &self.multipart)
            .field("on_progress", &self.on_progress)
            .finish_non_exhaustive()
    }
}

impl PutStreamRequest {
    pub(crate) fn new(client: BlobClient, pathname: String, chunks: Source) -> Self {
        Self {
            client,
            pathname,
            chunks,
            options: PutOptions::default(),
            timeout: None,
            multipart: false,
            on_progress: None,
        }
    }

    put_option_setters!();

    /// Uploads in parts so failures can be retried: chunks are regrouped into
    /// [`BlobClient::MULTIPART_PART_SIZE`] parts, read only as upload slots
    /// free up, and each part is retried from its buffered bytes (default
    /// `false`). An empty stream is then sent as an ordinary empty put.
    pub fn multipart(mut self, multipart: bool) -> Self {
        self.multipart = multipart;
        self
    }

    /// Calls `on_progress` as the upload goes out: at the start, after each
    /// 64 KiB, and once the blob is stored; see [`UploadProgress`]. It runs
    /// on the task sending the body, so keep it quick.
    pub fn on_progress(
        mut self,
        on_progress: impl Fn(UploadProgress) + Send + Sync + 'static,
    ) -> Self {
        self.on_progress = Some(OnProgress::new(on_progress));
        self
    }

    /// Sends the stream without buffering it whole.
    ///
    /// Without [`multipart`](Self::multipart) it is one chunked request that
    /// is **not retried**: a stream cannot be replayed from the start. An
    /// error from the stream is returned as [`Error::Body`](crate::Error::Body).
    /// Waiting too long for the next chunk is a timeout, with or without
    /// multipart. A blocking reader already inside `read()` may finish later
    /// in the background.
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.pathname)?;
        let tracker = self.on_progress.as_ref().map(|p| p.start(None));
        let put = if self.multipart {
            // Between part requests nothing else would notice a stalled
            // source, so its reads get the same inactivity bound.
            let idle = self.timeout.unwrap_or(self.client.inner.timeout);
            let parts = upload::parts(crate::idle::stalls(self.chunks, idle));
            upload::upload_parts(
                &self.client,
                self.pathname,
                self.options,
                self.timeout,
                parts,
                tracker.clone(),
            )
            .await?
        } else {
            let call = ApiCall::new(Method::PUT, "")
                .query("pathname", self.pathname)
                .headers(self.options.headers()?)
                .request_body(RequestBody::Stream(self.chunks))
                .timeout(self.timeout)
                .progress(tracker.as_ref().map(Tracker::request));
            self.client.call_json(call).await?
        };
        if let Some(tracker) = tracker {
            tracker.finish();
        }
        Ok(put)
    }
}
