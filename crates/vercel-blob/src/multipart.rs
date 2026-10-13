//! Multipart uploads: the [`MultipartUpload`] handle and the automatic
//! uploader behind [`PutRequest::multipart`](crate::ops::PutRequest::multipart).
//!
//! Wire protocol (as `@vercel/blob`): `POST /mpu?pathname=` with the put
//! headers plus `x-mpu-action` of `create`, `upload` (with `x-mpu-key`,
//! `x-mpu-upload-id`, `x-mpu-part-number`) and `complete` (JSON list of
//! `{partNumber, etag}`).

use std::fmt;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use percent_encoding::utf8_percent_encode;

use crate::ops::{CompleteMultipartUploadRequest, PutOptions, UploadPartRequest};
use crate::pathname::URI_COMPONENT;
use crate::{BlobClient, Body, Error, Part, PutBlob, Result};

/// Part size for automatic multipart uploads, as in `@vercel/blob`.
pub(crate) const PART_SIZE: usize = 8 * 1024 * 1024;
/// The service's minimum part size, except for the last part.
pub(crate) const MIN_PART_SIZE: usize = 5 * 1024 * 1024;
/// Parts in flight at once; `@vercel/blob` uses 8 outside browsers.
pub(crate) const CONCURRENCY: usize = 8;
/// Highest part number the service accepts.
pub(crate) const MAX_PARTS: u32 = 10_000;

pub(crate) const ACTION: HeaderName = HeaderName::from_static("x-mpu-action");
pub(crate) const KEY: HeaderName = HeaderName::from_static("x-mpu-key");
pub(crate) const UPLOAD_ID: HeaderName = HeaderName::from_static("x-mpu-upload-id");
pub(crate) const PART_NUMBER: HeaderName = HeaderName::from_static("x-mpu-part-number");

/// An upload in progress, created by
/// [`BlobClient::create_multipart_upload`] or rebuilt with
/// [`BlobClient::resume_multipart_upload`].
///
/// Cheap to clone and `Send + Sync`, so parts can be uploaded from several
/// tasks at once. Upload parts with [`upload_part`](Self::upload_part), then
/// finish with [`complete`](Self::complete).
///
/// # Lifecycle
///
/// - **Nothing is visible until [`complete`](Self::complete) succeeds.** An
///   upload that is never completed (an error, a dropped handle, a cancelled
///   `put(..).multipart(true)` future) creates no blob.
/// - **There is no abort.** The service offers only create, upload and
///   complete (as in `@vercel/blob`): parts of an abandoned upload cannot be
///   listed or deleted through the API, and what happens to them is up to the
///   service.
/// - **Resuming:** the handle is plain data. Persist [`pathname`](Self::pathname),
///   [`upload_id`](Self::upload_id), [`key`](Self::key), every returned
///   [`Part`] and the creation options (access, content type, random suffix,
///   overwrite and cache max age). Later, even in another process, rebuild the
///   handle with [`BlobClient::resume_multipart_upload`], set the same options,
///   upload missing parts and complete with all of them.
/// - Misuse such as completing twice or uploading after completion is not
///   prevented statically; the service rejects it.
#[derive(Clone)]
pub struct MultipartUpload {
    pub(crate) client: BlobClient,
    pub(crate) pathname: String,
    pub(crate) upload_id: String,
    pub(crate) key: String,
    /// The put headers (access, content type, ...), resent with every call.
    pub(crate) headers: HeaderMap,
    /// Default timeout for this upload's part and complete requests.
    pub(crate) timeout: Option<Duration>,
}

impl MultipartUpload {
    /// The pathname the blob will have.
    pub fn pathname(&self) -> &str {
        &self.pathname
    }

    /// The service's id for this upload.
    pub fn upload_id(&self) -> &str {
        &self.upload_id
    }

    /// The service's storage key for this upload.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Uploads one part. Part numbers start at 1 and set the order in the
    /// final blob; every part but the last must be at least
    /// [`BlobClient::MULTIPART_MIN_PART_SIZE`].
    pub fn upload_part(&self, part_number: u32, body: impl Into<Body>) -> UploadPartRequest {
        UploadPartRequest::new(self.clone(), part_number, body.into())
    }

    /// Assembles the uploaded parts (in any order) into the blob.
    pub fn complete(
        &self,
        parts: impl IntoIterator<Item = Part>,
    ) -> CompleteMultipartUploadRequest {
        CompleteMultipartUploadRequest::new(self.clone(), parts.into_iter().collect())
    }

    /// The put headers plus the multipart headers for `action`.
    pub(crate) fn headers(&self, action: &'static str) -> Result<HeaderMap> {
        let mut headers = self.headers.clone();
        headers.insert(ACTION, HeaderValue::from_static(action));
        let key = utf8_percent_encode(&self.key, URI_COMPONENT).to_string();
        headers.insert(KEY, header_value(&key)?);
        headers.insert(UPLOAD_ID, header_value(&self.upload_id)?);
        Ok(headers)
    }
}

fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::try_from(value)
        .map_err(|_| Error::invalid_input("multipart upload id or key is not a valid header value"))
}

impl fmt::Debug for MultipartUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultipartUpload")
            .field("pathname", &self.pathname)
            .field("upload_id", &self.upload_id)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Refuses a body of `len` bytes that needs more than [`MAX_PARTS`] parts.
pub(crate) fn check_part_count(len: u64) -> Result<()> {
    if len.div_ceil(PART_SIZE as u64) > u64::from(MAX_PARTS) {
        return Err(Error::invalid_input("body needs more than 10,000 parts"));
    }
    Ok(())
}

/// Uploads an in-memory body in zero-copy [`PART_SIZE`] slices,
/// [`CONCURRENCY`] at a time, then completes the upload.
pub(crate) async fn upload_body(
    client: &BlobClient,
    pathname: String,
    options: PutOptions,
    body: Body,
    timeout: Option<Duration>,
    tracker: Option<std::sync::Arc<crate::progress::Tracker>>,
) -> Result<PutBlob> {
    let bytes = body.as_bytes().clone();
    check_part_count(bytes.len() as u64)?;
    crate::upload::upload_parts(
        client,
        pathname,
        options,
        timeout,
        crate::upload::slices(bytes),
        tracker,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_keys_like_encode_uri_component() {
        let key = utf8_percent_encode("a b/ü-_.!~*'()", URI_COMPONENT).to_string();
        assert_eq!(key, "a%20b%2F%C3%BC-_.!~*'()");
    }
}
