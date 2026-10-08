use std::fmt;
use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::request::{ApiCall, RequestBody};
use crate::upload::{self, Source};
use crate::{BlobClient, PutBlob, Result, pathname};

/// Uploads a stream of byte chunks. Created by [`BlobClient::put_stream`].
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct PutStreamRequest {
    client: BlobClient,
    pathname: String,
    chunks: Source,
    options: PutOptions,
    timeout: Option<Duration>,
    multipart: bool,
}

impl fmt::Debug for PutStreamRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PutStreamRequest")
            .field("pathname", &self.pathname)
            .field("options", &self.options)
            .field("timeout", &self.timeout)
            .field("multipart", &self.multipart)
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

    /// Sends the stream without buffering it whole.
    ///
    /// Without [`multipart`](Self::multipart) it is one chunked request that
    /// is **not retried**: a stream cannot be replayed from the start. An
    /// error from the stream is returned as [`Error::Body`](crate::Error::Body).
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.pathname)?;
        if self.multipart {
            // Between part requests nothing else would notice a stalled
            // source, so its reads get the same inactivity bound.
            let idle = self.timeout.unwrap_or(self.client.inner.timeout);
            let parts = upload::parts(crate::idle::stalls(self.chunks, idle));
            return upload::upload_parts(
                &self.client,
                self.pathname,
                self.options,
                self.timeout,
                parts,
            )
            .await;
        }
        let call = ApiCall::new(Method::PUT, "")
            .query("pathname", self.pathname)
            .headers(self.options.headers()?)
            .request_body(RequestBody::Stream(self.chunks))
            .timeout(self.timeout);
        self.client.call_json(call).await
    }
}
