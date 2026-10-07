//! Blocking request builders: the same setters as [`crate::ops`], with a
//! synchronous `send()`.

use std::time::Duration;

use super::{GetBlob, ListPages, MultipartUpload, Rt};
use crate::{Access, Folder, HeadBlob, ListMode, ListPage, Part, PutBlob, Result};

/// Defines a blocking builder wrapping an async one: forwards the listed
/// setters and runs `send()` on the client's runtime, converting the output
/// with `$wrap`.
macro_rules! blocking_request {
    (
        $(#[$doc:meta])*
        $name:ident($async:ty) -> $output:ty, wrap = $wrap:expr;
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
    /// Who can read the blob (default public).
    fn access(access: Access);
    /// The stored content type.
    fn content_type(content_type: impl Into<String>);
    /// Appends a random suffix to the pathname.
    fn add_random_suffix(add_random_suffix: bool);
    /// Replaces an existing blob at the pathname.
    fn allow_overwrite(allow_overwrite: bool);
    /// How long browsers and the CDN may cache the blob.
    fn cache_control_max_age(max_age: Duration);
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
    /// Uploads in parallel parts; see [`crate::ops::PutRequest::multipart`].
    fn multipart(multipart: bool);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Fetches blob metadata; see [`crate::ops::HeadRequest`].
    HeadRequest(crate::ops::HeadRequest) -> HeadBlob, wrap = |head, _| head;
    /// Overrides the client's request timeout.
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
    /// Overrides the client's request timeout for each page.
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
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Deletes blobs; see [`crate::ops::DeleteRequest`].
    DeleteRequest(crate::ops::DeleteRequest) -> (), wrap = |(), _| ();
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Copies a blob; see [`crate::ops::CopyRequest`].
    CopyRequest(crate::ops::CopyRequest) -> PutBlob, wrap = |put, _| put;
    /// Who can read the copy (default public).
    fn access(access: Access);
    /// The stored content type.
    fn content_type(content_type: impl Into<String>);
    /// Appends a random suffix to the pathname.
    fn add_random_suffix(add_random_suffix: bool);
    /// Replaces an existing blob at the pathname.
    fn allow_overwrite(allow_overwrite: bool);
    /// How long browsers and the CDN may cache the blob.
    fn cache_control_max_age(max_age: Duration);
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Creates a folder entry; see [`crate::ops::CreateFolderRequest`].
    CreateFolderRequest(crate::ops::CreateFolderRequest) -> Folder, wrap = |folder, _| folder;
    /// Succeeds even if the folder already exists.
    fn allow_overwrite(allow_overwrite: bool);
    /// Overrides the client's request timeout.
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
    /// Overrides the client's timeout for the whole download.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Starts a multipart upload; see
    /// [`crate::ops::CreateMultipartUploadRequest`].
    CreateMultipartUploadRequest(crate::ops::CreateMultipartUploadRequest) -> MultipartUpload,
        wrap = |inner, rt| MultipartUpload { inner, rt: rt.clone() };
    /// Who can read the blob (default public).
    fn access(access: Access);
    /// The stored content type.
    fn content_type(content_type: impl Into<String>);
    /// Appends a random suffix to the pathname.
    fn add_random_suffix(add_random_suffix: bool);
    /// Replaces an existing blob at the pathname.
    fn allow_overwrite(allow_overwrite: bool);
    /// How long browsers and the CDN may cache the blob.
    fn cache_control_max_age(max_age: Duration);
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Uploads one part; see [`crate::ops::UploadPartRequest`].
    UploadPartRequest(crate::ops::UploadPartRequest) -> Part, wrap = |part, _| part;
    /// Overrides the client's request timeout for this part.
    fn timeout(timeout: Duration);
}

blocking_request! {
    #[derive(Clone, Debug)]
    /// Completes a multipart upload; see
    /// [`crate::ops::CompleteMultipartUploadRequest`].
    CompleteMultipartUploadRequest(crate::ops::CompleteMultipartUploadRequest) -> PutBlob,
        wrap = |put, _| put;
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
}

/// Rebuilds an upload handle from persisted ids; see
/// [`crate::ops::ResumeMultipartUploadRequest`].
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

    /// Who can read the blob (default public); use the value from creation.
    pub fn access(self, access: Access) -> Self {
        Self {
            inner: self.inner.access(access),
            rt: self.rt,
        }
    }

    /// The stored content type; use the value from creation.
    pub fn content_type(self, content_type: impl Into<String>) -> Self {
        Self {
            inner: self.inner.content_type(content_type),
            rt: self.rt,
        }
    }

    /// Appends a random suffix to the pathname; use the value from creation.
    pub fn add_random_suffix(self, add_random_suffix: bool) -> Self {
        Self {
            inner: self.inner.add_random_suffix(add_random_suffix),
            rt: self.rt,
        }
    }

    /// Replaces an existing blob; use the value from creation.
    pub fn allow_overwrite(self, allow_overwrite: bool) -> Self {
        Self {
            inner: self.inner.allow_overwrite(allow_overwrite),
            rt: self.rt,
        }
    }

    /// How long browsers and the CDN may cache the blob.
    pub fn cache_control_max_age(self, max_age: Duration) -> Self {
        Self {
            inner: self.inner.cache_control_max_age(max_age),
            rt: self.rt,
        }
    }

    /// Default timeout for this upload's part and complete requests.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            inner: self.inner.timeout(timeout),
            rt: self.rt,
        }
    }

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
    /// Who can read the blob (default public).
    fn access(access: Access);
    /// The stored content type.
    fn content_type(content_type: impl Into<String>);
    /// Appends a random suffix to the pathname.
    fn add_random_suffix(add_random_suffix: bool);
    /// Replaces an existing blob at the pathname.
    fn allow_overwrite(allow_overwrite: bool);
    /// How long browsers and the CDN may cache the blob.
    fn cache_control_max_age(max_age: Duration);
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
    /// Uploads in parts, each retried on its own.
    fn multipart(multipart: bool);
}

blocking_request! {
    #[derive(Debug)]
    /// Uploads everything a reader yields; see
    /// [`crate::ops::PutStreamRequest`]. One request that is not retried,
    /// unless [`multipart`](Self::multipart) is set.
    PutReaderRequest(crate::ops::PutStreamRequest) -> PutBlob, wrap = |put, _| put;
    /// Who can read the blob (default public).
    fn access(access: Access);
    /// The stored content type.
    fn content_type(content_type: impl Into<String>);
    /// Appends a random suffix to the pathname.
    fn add_random_suffix(add_random_suffix: bool);
    /// Replaces an existing blob at the pathname.
    fn allow_overwrite(allow_overwrite: bool);
    /// How long browsers and the CDN may cache the blob.
    fn cache_control_max_age(max_age: Duration);
    /// Overrides the client's request timeout.
    fn timeout(timeout: Duration);
    /// Uploads in parts so a failed part can be retried.
    fn multipart(multipart: bool);
}
