use std::path::PathBuf;
use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::progress::{OnProgress, Tracker};
use crate::request::{ApiCall, RequestBody};
use crate::{BlobClient, Error, PutBlob, Result, UploadProgress, pathname, upload};

/// Uploads a local file. Created by [`BlobClient::put_file`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct PutFileRequest {
    client: BlobClient,
    pathname: String,
    path: PathBuf,
    options: PutOptions,
    timeout: Option<Duration>,
    multipart: bool,
    on_progress: Option<OnProgress>,
}

impl PutFileRequest {
    pub(crate) fn new(client: BlobClient, pathname: String, path: PathBuf) -> Self {
        Self {
            client,
            pathname,
            path,
            options: PutOptions::default(),
            timeout: None,
            multipart: false,
            on_progress: None,
        }
    }

    put_option_setters!();

    /// Uploads in parts: [`BlobClient::MULTIPART_PART_SIZE`] bytes each, read
    /// from disk as upload slots free up, each retried on its own (default
    /// `false`, as for [`put`](BlobClient::put)).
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

    /// Sends the file, streamed from disk either way, so memory use does not
    /// grow with its size. Without multipart it is one request with an exact
    /// `Content-Length`; a retry reopens the file and sends it again.
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.pathname)?;
        let metadata = tokio::fs::metadata(&self.path).await.map_err(read_error)?;
        if !metadata.is_file() {
            return Err(Error::invalid_input(format!(
                "{} is not a file",
                self.path.display()
            )));
        }
        let tracker = self
            .on_progress
            .as_ref()
            .map(|p| p.start(Some(metadata.len())));
        let put = if self.multipart {
            // The size is known: refuse before uploading anything.
            crate::multipart::check_part_count(metadata.len())?;
            let file = tokio::fs::File::open(&self.path)
                .await
                .map_err(read_error)?;
            let parts = upload::parts(upload::read_chunks(file));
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
                .request_body(RequestBody::File {
                    path: self.path,
                    len: metadata.len(),
                })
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

fn read_error(err: std::io::Error) -> Error {
    Error::Body(Box::new(err))
}
