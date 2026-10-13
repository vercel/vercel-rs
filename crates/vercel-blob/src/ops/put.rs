use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::progress::{OnProgress, RequestProgress, Tracker};
use crate::request::ApiCall;
use crate::{BlobClient, Body, PutBlob, Result, UploadProgress, multipart, pathname};

/// Uploads a blob. Created by [`BlobClient::put`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct PutRequest {
    client: BlobClient,
    pathname: String,
    body: Body,
    options: PutOptions,
    timeout: Option<Duration>,
    multipart: bool,
    on_progress: Option<OnProgress>,
}

impl PutRequest {
    pub(crate) fn new(client: BlobClient, pathname: String, body: Body) -> Self {
        Self {
            client,
            pathname,
            body,
            options: PutOptions::default(),
            timeout: None,
            multipart: false,
            on_progress: None,
        }
    }

    put_option_setters!();

    /// Uploads in parts: [`BlobClient::MULTIPART_PART_SIZE`] bytes each,
    /// [`BlobClient::MULTIPART_CONCURRENCY`] in flight, each retried on its
    /// own (default `false`, as in the other SDKs).
    ///
    /// Worth it for large bodies (tens of MiB and up): parts upload in
    /// parallel and a failure only resends one part. The parts are
    /// zero-copy slices of the body.
    ///
    /// The mode never changes what is accepted: an empty body (which the
    /// service refuses as a part) is sent as an ordinary put.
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

    /// Sends the upload. The body is retained, so transient failures are
    /// retried with the same bytes.
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.pathname)?;
        let tracker = self
            .on_progress
            .as_ref()
            .map(|p| p.start(Some(self.body.len() as u64)));
        let put = if self.multipart && !self.body.is_empty() {
            multipart::upload_body(
                &self.client,
                self.pathname,
                self.options,
                self.body,
                self.timeout,
                tracker.clone(),
            )
            .await
        } else {
            let progress = tracker.as_ref().map(Tracker::request);
            put_single(
                &self.client,
                self.pathname,
                &self.options,
                self.body,
                self.timeout,
                progress,
            )
            .await
        }?;
        if let Some(tracker) = tracker {
            tracker.finish();
        }
        Ok(put)
    }
}

/// One `PUT` with the whole body (the pathname is already validated).
pub(crate) async fn put_single(
    client: &BlobClient,
    pathname: String,
    options: &PutOptions,
    body: Body,
    timeout: Option<Duration>,
    progress: Option<RequestProgress>,
) -> Result<PutBlob> {
    let call = ApiCall::new(Method::PUT, "")
        .query("pathname", pathname)
        .headers(options.headers()?)
        .body(body)
        .timeout(timeout)
        .progress(progress);
    client.call_json(call).await
}
