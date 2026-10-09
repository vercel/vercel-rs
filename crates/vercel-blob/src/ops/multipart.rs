use std::time::Duration;

use http::{HeaderValue, Method, header};
use serde::Deserialize;

use super::{PutOptions, put_option_setters};
use crate::multipart::{MAX_PARTS, PART_NUMBER};
use crate::progress::RequestProgress;
use crate::request::ApiCall;
use crate::{BlobClient, Body, Error, MultipartUpload, Part, PutBlob, Result, pathname};

/// Starts a multipart upload. Created by
/// [`BlobClient::create_multipart_upload`]; the options apply to the final
/// blob.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct CreateMultipartUploadRequest {
    client: BlobClient,
    pathname: String,
    options: PutOptions,
    timeout: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Created {
    upload_id: String,
    key: String,
}

#[derive(Deserialize)]
struct Uploaded {
    etag: String,
}

impl CreateMultipartUploadRequest {
    pub(crate) fn new(client: BlobClient, pathname: String) -> Self {
        Self::with_options(client, pathname, PutOptions::default())
    }

    pub(crate) fn with_options(client: BlobClient, pathname: String, options: PutOptions) -> Self {
        Self {
            client,
            pathname,
            options,
            timeout: None,
        }
    }

    put_option_setters!();

    /// Sends the request and returns the upload handle.
    pub async fn send(self) -> Result<MultipartUpload> {
        pathname::validate(&self.pathname)?;
        let headers = self.options.headers()?;
        let mut create_headers = headers.clone();
        create_headers.insert(crate::multipart::ACTION, HeaderValue::from_static("create"));
        let call = ApiCall::new(Method::POST, "/mpu")
            .query("pathname", self.pathname.clone())
            .headers(create_headers)
            .timeout(self.timeout);
        let created: Created = self.client.call_json(call).await?;
        Ok(MultipartUpload {
            client: self.client,
            pathname: self.pathname,
            upload_id: created.upload_id,
            key: created.key,
            headers,
            timeout: self.timeout,
        })
    }
}

/// Rebuilds the handle of an upload started earlier, possibly in another
/// process. Created by [`BlobClient::resume_multipart_upload`].
///
/// Set the same options as when the upload was created: they are resent with
/// every part and with the completion, which creates the blob.
#[derive(Clone, Debug)]
#[must_use = "call `build` to get the upload handle"]
pub struct ResumeMultipartUploadRequest {
    client: BlobClient,
    pathname: String,
    upload_id: String,
    key: String,
    options: PutOptions,
    timeout: Option<Duration>,
}

impl ResumeMultipartUploadRequest {
    pub(crate) fn new(
        client: BlobClient,
        pathname: String,
        upload_id: String,
        key: String,
    ) -> Self {
        Self {
            client,
            pathname,
            upload_id,
            key,
            options: PutOptions::default(),
            timeout: None,
        }
    }

    put_option_setters!();

    /// Builds the handle; no request is sent.
    pub fn build(self) -> Result<MultipartUpload> {
        pathname::validate(&self.pathname)?;
        if self.upload_id.is_empty() || self.key.is_empty() {
            return Err(Error::invalid_input(
                "upload id and key are required to resume",
            ));
        }
        Ok(MultipartUpload {
            client: self.client,
            pathname: self.pathname,
            upload_id: self.upload_id,
            key: self.key,
            headers: self.options.headers()?,
            timeout: self.timeout,
        })
    }
}

/// Uploads one part. Created by [`MultipartUpload::upload_part`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct UploadPartRequest {
    upload: MultipartUpload,
    part_number: u32,
    body: Body,
    timeout: Option<Duration>,
    progress: Option<RequestProgress>,
}

impl UploadPartRequest {
    pub(crate) fn new(upload: MultipartUpload, part_number: u32, body: Body) -> Self {
        Self {
            upload,
            part_number,
            body,
            timeout: None,
            progress: None,
        }
    }

    /// Counts this part into an automatic upload's progress.
    pub(crate) fn progress(mut self, progress: Option<RequestProgress>) -> Self {
        self.progress = progress;
        self
    }

    /// Overrides the upload's (or else the client's) timeout for this part's
    /// attempts. Sending bytes restarts the inactivity timer; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the part; transient failures are retried with the same bytes.
    ///
    /// Empty parts are rejected before sending: the service refuses them
    /// (`Missing x-content-length header`).
    pub async fn send(self) -> Result<Part> {
        if !(1..=MAX_PARTS).contains(&self.part_number) {
            return Err(Error::invalid_input(format!(
                "part number must be between 1 and {MAX_PARTS}"
            )));
        }
        if self.body.is_empty() {
            return Err(Error::invalid_input("multipart parts cannot be empty"));
        }
        let mut headers = self.upload.headers("upload")?;
        headers.insert(PART_NUMBER, HeaderValue::from(self.part_number));
        let call = ApiCall::new(Method::POST, "/mpu")
            .query("pathname", self.upload.pathname.clone())
            .headers(headers)
            .body(self.body)
            .timeout(self.timeout.or(self.upload.timeout))
            .progress(self.progress);
        let uploaded: Uploaded = self.upload.client.call_json(call).await?;
        Ok(Part::new(self.part_number, uploaded.etag))
    }
}

/// Completes a multipart upload. Created by [`MultipartUpload::complete`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct CompleteMultipartUploadRequest {
    upload: MultipartUpload,
    parts: Vec<Part>,
    timeout: Option<Duration>,
}

impl CompleteMultipartUploadRequest {
    pub(crate) fn new(upload: MultipartUpload, parts: Vec<Part>) -> Self {
        Self {
            upload,
            parts,
            timeout: None,
        }
    }

    /// Overrides the upload's (or else the client's) timeout for completion
    /// attempts. The JSON body makes it an inactivity limit; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request and returns the finished blob.
    pub async fn send(mut self) -> Result<PutBlob> {
        if self.parts.is_empty() {
            return Err(Error::invalid_input(
                "a multipart upload needs at least one part",
            ));
        }
        self.parts.sort_by_key(|part| part.part_number);
        let parts: Vec<_> = self
            .parts
            .iter()
            .map(|part| serde_json::json!({ "partNumber": part.part_number, "etag": part.etag }))
            .collect();
        let mut headers = self.upload.headers("complete")?;
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let call = ApiCall::new(Method::POST, "/mpu")
            .query("pathname", self.upload.pathname.clone())
            .headers(headers)
            .body(Body::from(serde_json::Value::from(parts).to_string()))
            .timeout(self.timeout.or(self.upload.timeout));
        self.upload.client.call_json(call).await
    }
}
