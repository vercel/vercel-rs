use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::request::ApiCall;
use crate::{BlobClient, Body, PutBlob, Result, multipart, pathname};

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

    /// Sends the upload. The body is retained, so transient failures are
    /// retried with the same bytes.
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.pathname)?;
        if self.multipart && !self.body.is_empty() {
            return multipart::upload_body(
                &self.client,
                self.pathname,
                self.options,
                self.body,
                self.timeout,
            )
            .await;
        }
        put_single(
            &self.client,
            self.pathname,
            &self.options,
            self.body,
            self.timeout,
        )
        .await
    }
}

/// One `PUT` with the whole body (the pathname is already validated).
pub(crate) async fn put_single(
    client: &BlobClient,
    pathname: String,
    options: &PutOptions,
    body: Body,
    timeout: Option<Duration>,
) -> Result<PutBlob> {
    let call = ApiCall::new(Method::PUT, "")
        .query("pathname", pathname)
        .headers(options.headers()?)
        .body(body)
        .timeout(timeout);
    client.call_json(call).await
}
