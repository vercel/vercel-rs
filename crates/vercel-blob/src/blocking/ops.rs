//! Blocking request builders: the same setters as [`crate::ops`], with a
//! synchronous `send()`.

use std::time::Duration;

use super::{GetBlob, ListBlobs, ListPages, MultipartUpload, Rt};
use crate::{Access, Folder, HeadBlob, ListMode, ListPage, Part, PutBlob, Result, UploadProgress};

/// Defines a blocking builder wrapping an async one: forwards the listed
/// setters and runs `send()` on the client's runtime, converting the output
/// with `$wrap`.
macro_rules! blocking_request {
    (
        $(#[$doc:meta])*
        $name:ident($async:ty) -> $output:ty, wrap = $wrap:expr;
        $(options = $options:ident;)?
        $( $(#[$setter_doc:meta])* fn $setter:ident($($arg:ident: $ty:ty),*); )*
    ) => {
        $(#[$doc])*
        #[must_use = "requests do nothing until you call `send`"]
        pub struct $name {
            inner: $async,
            rt: Rt,
        }

        impl $name {
            pub(crate) fn wrap(inner: $async, rt: &Rt) -> Self {
                Self { inner, rt: rt.clone() }
            }

            $(crate::ops::put_option_setters!($options);)?

            $(
                $(#[$setter_doc])*
                pub fn $setter(self, $($arg: $ty),*) -> Self {
                    Self { inner: self.inner.$setter($($arg),*), rt: self.rt }
                }
            )*

            /// Sends the request and waits for the result.
            pub fn send(self) -> Result<$output> {
                let wrap: fn(_, &Rt) -> $output = $wrap;
                let output = self.rt.block_on(self.inner.send())?;
                Ok(wrap(output, &self.rt))
            }
        }
    };
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Uploads a blob; see [`crate::ops::PutRequest`].
    PutRequest(crate::ops::PutRequest) -> PutBlob, wrap = |put, _| put;
    options = forward;
    /// Uploads in parallel parts; see [`crate::ops::PutRequest::multipart`].
    fn multipart(multipart: bool);
    /// Reports upload progress; see [`crate::ops::PutRequest::on_progress`].
    fn on_progress(on_progress: impl Fn(UploadProgress) + Send + Sync + 'static);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Fetches blob metadata; see [`crate::ops::HeadRequest`].
    HeadRequest(crate::ops::HeadRequest) -> HeadBlob, wrap = |head, _| head;
    /// Overrides the client's per-attempt timeout; see
    /// [`crate::ops::HeadRequest::timeout`].
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Lists one page of blobs; see [`crate::ops::ListRequest`].
    ListRequest(crate::ops::ListRequest) -> ListPage, wrap = |page, _| page;
    /// Only lists pathnames starting with `prefix`.
    fn prefix(prefix: impl Into<String>);
    /// Maximum blobs per page.
    fn limit(limit: u32);
    /// Continues from a previous page's cursor.
    fn cursor(cursor: impl Into<String>);
    /// Flat or folder-style listing.
    fn mode(mode: ListMode);
    /// Overrides the client's per-page attempt timeout; see
    /// [`crate::ops::ListRequest::timeout`].
    fn timeout(timeout: Duration);
}

impl ListRequest {
    /// Every page, as an iterator that fetches each page on demand.
    pub fn pages(self) -> ListPages {
        ListPages {
            inner: Some(self.inner.pages()),
            rt: self.rt,
        }
    }

    /// Every blob across pages, fetching each page on demand; see
    /// [`crate::ops::ListRequest::blobs`].
    pub fn blobs(self) -> ListBlobs {
        ListBlobs {
            pages: self.pages(),
            page: Vec::new().into_iter(),
        }
    }
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Deletes blobs; see [`crate::ops::DeleteRequest`].
    DeleteRequest(crate::ops::DeleteRequest) -> (), wrap = |(), _| ();
    /// Overrides the client's per-attempt inactivity timeout; see
    /// [`crate::ops::DeleteRequest::timeout`].
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Copies a blob; see [`crate::ops::CopyRequest`].
    CopyRequest(crate::ops::CopyRequest) -> PutBlob, wrap = |put, _| put;
    options = forward;
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Creates a folder entry; see [`crate::ops::CreateFolderRequest`].
    CreateFolderRequest(crate::ops::CreateFolderRequest) -> Folder, wrap = |folder, _| folder;
    /// The store's access level (default public).
    fn access(access: Access);
    /// Succeeds even if the folder already exists.
    fn allow_overwrite(allow_overwrite: bool);
    /// Overrides the client's per-attempt timeout; see
    /// [`crate::ops::CreateFolderRequest::timeout`].
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Downloads a blob; see [`crate::ops::GetRequest`].
    GetRequest(crate::ops::GetRequest) -> GetBlob, wrap = GetBlob::wrap;
    /// The blob's access level (default: from the URL, else public).
    fn access(access: Access);
    /// `false` bypasses the CDN cache (private blobs only).
    fn use_cache(use_cache: bool);
    /// Sends `If-None-Match`.
    fn if_none_match(etag: impl Into<String>);
    /// Overrides the client's response and body-chunk wait; see
    /// [`crate::ops::GetRequest::timeout`] for lookup behavior.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Starts a multipart upload; see
    /// [`crate::ops::CreateMultipartUploadRequest`].
    CreateMultipartUploadRequest(crate::ops::CreateMultipartUploadRequest) -> MultipartUpload,
        wrap = |inner, rt| MultipartUpload { inner, rt: rt.clone() };
    options = forward;
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Uploads one part; see [`crate::ops::UploadPartRequest`].
    UploadPartRequest(crate::ops::UploadPartRequest) -> Part, wrap = |part, _| part;
    /// Overrides this part's per-attempt inactivity timeout; see
    /// [`crate::ops::UploadPartRequest::timeout`].
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Completes a multipart upload; see
    /// [`crate::ops::CompleteMultipartUploadRequest`].
    CompleteMultipartUploadRequest(crate::ops::CompleteMultipartUploadRequest) -> PutBlob,
        wrap = |put, _| put;
    /// Overrides the completion's per-attempt inactivity timeout; see
    /// [`crate::ops::CompleteMultipartUploadRequest::timeout`].
    fn timeout(timeout: Duration);
}

/// Rebuilds an upload handle from persisted ids; see
/// [`crate::ops::ResumeMultipartUploadRequest`]. Set the same options used
/// when creating the upload; they are resent with each part and completion.
#[derive(Clone, Debug)]
#[must_use = "call `build` to get the upload handle"]
pub struct ResumeMultipartUploadRequest {
    inner: crate::ops::ResumeMultipartUploadRequest,
    rt: Rt,
}

impl ResumeMultipartUploadRequest {
    pub(crate) fn wrap(inner: crate::ops::ResumeMultipartUploadRequest, rt: &Rt) -> Self {
        Self {
            inner,
            rt: rt.clone(),
        }
    }

    crate::ops::put_option_setters!(forward);

    /// Builds the handle; no request is sent.
    pub fn build(self) -> Result<MultipartUpload> {
        Ok(MultipartUpload {
            inner: self.inner.build()?,
            rt: self.rt,
        })
    }
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Uploads a local file; see [`crate::ops::PutFileRequest`].
    PutFileRequest(crate::ops::PutFileRequest) -> PutBlob, wrap = |put, _| put;
    options = forward;
    /// Uploads in parts, each retried on its own.
    fn multipart(multipart: bool);
    /// Reports upload progress; see [`crate::ops::PutFileRequest::on_progress`].
    fn on_progress(on_progress: impl Fn(UploadProgress) + Send + Sync + 'static);
}

blocking_request! {
    #[derive(Debug)]
    /// Uploads everything a reader yields; see
    /// [`crate::ops::PutStreamRequest`]. One request that is not retried,
    /// unless [`multipart`](Self::multipart) is set. Waiting for the next read
    /// can time out; a `read()` already in progress may finish afterward.
    PutReaderRequest(crate::ops::PutStreamRequest) -> PutBlob, wrap = |put, _| put;
    options = forward;
    /// Uploads in parts so a failed part can be retried.
    fn multipart(multipart: bool);
    /// Reports upload progress (`total` is unknown until the reader ends);
    /// see [`crate::ops::PutStreamRequest::on_progress`].
    fn on_progress(on_progress: impl Fn(UploadProgress) + Send + Sync + 'static);
}
