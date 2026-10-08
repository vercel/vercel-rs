use std::path::PathBuf;
use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::request::{ApiCall, RequestBody};
use crate::{BlobClient, Error, PutBlob, Result, pathname, upload};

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
        if self.multipart {
            // The size is known: refuse before uploading anything.
            crate::multipart::check_part_count(metadata.len())?;
            let file = tokio::fs::File::open(&self.path)
                .await
                .map_err(read_error)?;
            let parts = upload::parts(upload::read_chunks(file));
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
            .request_body(RequestBody::File {
                path: self.path,
                len: metadata.len(),
            })
            .timeout(self.timeout);
        self.client.call_json(call).await
    }
}

fn read_error(err: std::io::Error) -> Error {
    Error::Body(Box::new(err))
}
