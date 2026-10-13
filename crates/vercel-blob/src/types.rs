//! Options and response types.

use std::fmt;
use std::time::SystemTime;

use serde::Deserialize;

use crate::timefmt;

/// Who can read a blob.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Access {
    /// Anyone with the URL can read the blob (the default).
    #[default]
    Public,
    /// Reads require the store's token.
    Private,
}

impl Access {
    /// The wire value: `"public"` or `"private"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How [`list`](crate::BlobClient::list) treats `/`-separated pathnames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ListMode {
    /// Every blob under the prefix, at any depth (the default).
    #[default]
    Expanded,
    /// Only blobs directly under the prefix; deeper paths are returned as
    /// [`ListPage::folders`].
    Folded,
}

impl ListMode {
    /// The wire value: `"expanded"` or `"folded"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Folded => "folded",
        }
    }
}

/// The result of an upload ([`put`](crate::BlobClient::put),
/// [`copy`](crate::BlobClient::copy)).
///
/// Fields are public to read; `#[non_exhaustive]` lets new ones be added.
/// Use [`PutBlob::new`] to supply the metadata explicitly, including in test
/// doubles. There is no `Default` that invents empty URLs or content headers.
///
/// ```compile_fail
/// let put = vercel_blob::PutBlob::default();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PutBlob {
    /// The blob's URL.
    pub url: String,
    /// A URL that makes browsers download the blob instead of displaying it.
    pub download_url: String,
    /// The pathname within the store (including any random suffix).
    pub pathname: String,
    /// The stored content type.
    pub content_type: String,
    /// The stored `Content-Disposition`.
    pub content_disposition: String,
    /// The blob's ETag, when the service returns one.
    #[serde(default)]
    pub etag: Option<String>,
}

/// Blob metadata returned by [`head`](crate::BlobClient::head).
///
/// Use [`HeadBlob::new`] to construct one with explicit metadata, for example
/// in a test double. There is no `Default`: an unknown size or upload time
/// must not silently become zero or the Unix epoch.
///
/// ```compile_fail
/// let head = vercel_blob::HeadBlob::default();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct HeadBlob {
    /// The blob's URL.
    pub url: String,
    /// A URL that makes browsers download the blob instead of displaying it.
    pub download_url: String,
    /// The pathname within the store.
    pub pathname: String,
    /// Size in bytes.
    pub size: u64,
    /// When the blob was uploaded.
    #[serde(deserialize_with = "timefmt::deserialize_rfc3339")]
    pub uploaded_at: SystemTime,
    /// The stored content type.
    pub content_type: String,
    /// The stored `Content-Disposition`.
    pub content_disposition: String,
    /// The stored `Cache-Control`.
    pub cache_control: String,
    /// The blob's ETag, when the service returns one.
    #[serde(default)]
    pub etag: Option<String>,
}

/// One blob in a [`ListPage`].
///
/// Use [`ListBlob::new`] to construct one with explicit metadata. Like
/// [`HeadBlob`], this type has no `Default`.
///
/// ```compile_fail
/// let blob = vercel_blob::ListBlob::default();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ListBlob {
    /// The blob's URL.
    pub url: String,
    /// A URL that makes browsers download the blob instead of displaying it.
    pub download_url: String,
    /// The pathname within the store.
    pub pathname: String,
    /// Size in bytes.
    pub size: u64,
    /// When the blob was uploaded.
    #[serde(deserialize_with = "timefmt::deserialize_rfc3339")]
    pub uploaded_at: SystemTime,
    /// The blob's ETag, when the service returns one.
    #[serde(default)]
    pub etag: Option<String>,
}

/// One page of [`list`](crate::BlobClient::list) results.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ListPage {
    /// The blobs on this page.
    #[serde(default)]
    pub blobs: Vec<ListBlob>,
    /// Pass to [`ListRequest::cursor`](crate::ops::ListRequest::cursor) to
    /// fetch the next page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// `true` if there are more pages.
    #[serde(default)]
    pub has_more: bool,
    /// Folder pathnames, in [`ListMode::Folded`] only.
    #[serde(default)]
    pub folders: Vec<String>,
}

/// Stored content headers required when constructing a [`HeadBlob`].
///
/// These are grouped to keep its constructor's argument list short; they do
/// not convert or normalize another Blob response type.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeadBlobHeaders {
    /// The stored content type.
    pub content_type: String,
    /// The stored `Content-Disposition`.
    pub content_disposition: String,
    /// The stored `Cache-Control`.
    pub cache_control: String,
}

impl PutBlob {
    /// Constructs an upload result with every required field supplied.
    ///
    /// `etag` starts as `None`; assign it when known. Neither size nor upload
    /// time is inferred from this result: those belong to other response types.
    ///
    /// ```
    /// let put = vercel_blob::PutBlob::new(
    ///     "https://store.public.blob.vercel-storage.com/a.txt",
    ///     "https://store.public.blob.vercel-storage.com/a.txt?download=1",
    ///     "a.txt",
    ///     "text/plain",
    ///     "inline",
    /// );
    /// assert_eq!(put.pathname, "a.txt");
    /// ```
    pub fn new(
        url: impl Into<String>,
        download_url: impl Into<String>,
        pathname: impl Into<String>,
        content_type: impl Into<String>,
        content_disposition: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            download_url: download_url.into(),
            pathname: pathname.into(),
            content_type: content_type.into(),
            content_disposition: content_disposition.into(),
            etag: None,
        }
    }
}

impl HeadBlobHeaders {
    /// Supplies all stored content headers without inventing missing values.
    pub fn new(
        content_type: impl Into<String>,
        content_disposition: impl Into<String>,
        cache_control: impl Into<String>,
    ) -> Self {
        Self {
            content_type: content_type.into(),
            content_disposition: content_disposition.into(),
            cache_control: cache_control.into(),
        }
    }
}

impl HeadBlob {
    /// Constructs metadata with every required field supplied by the caller.
    ///
    /// A zero size is valid for an empty blob, but must be chosen explicitly.
    /// `etag` starts as `None`; assign it when an ETag is known.
    ///
    /// ```
    /// use std::time::{Duration, UNIX_EPOCH};
    /// use vercel_blob::{HeadBlob, HeadBlobHeaders};
    ///
    /// let head = HeadBlob::new(
    ///     "https://store.public.blob.vercel-storage.com/a.txt",
    ///     "https://store.public.blob.vercel-storage.com/a.txt?download=1",
    ///     "a.txt",
    ///     5,
    ///     UNIX_EPOCH + Duration::from_secs(1_705_314_600),
    ///     HeadBlobHeaders::new("text/plain", "inline", "max-age=60"),
    /// );
    /// assert_eq!(head.size, 5);
    /// ```
    pub fn new(
        url: impl Into<String>,
        download_url: impl Into<String>,
        pathname: impl Into<String>,
        size: u64,
        uploaded_at: SystemTime,
        headers: HeadBlobHeaders,
    ) -> Self {
        Self {
            url: url.into(),
            download_url: download_url.into(),
            pathname: pathname.into(),
            size,
            uploaded_at,
            content_type: headers.content_type,
            content_disposition: headers.content_disposition,
            cache_control: headers.cache_control,
            etag: None,
        }
    }
}

impl ListBlob {
    /// Constructs a list item with every required field supplied by the caller.
    ///
    /// `etag` starts as `None`; assign it when an ETag is known. No size or
    /// upload timestamp is inferred from another result type.
    ///
    /// ```
    /// use std::time::{Duration, UNIX_EPOCH};
    ///
    /// let blob = vercel_blob::ListBlob::new(
    ///     "https://store.public.blob.vercel-storage.com/a.txt",
    ///     "https://store.public.blob.vercel-storage.com/a.txt?download=1",
    ///     "a.txt",
    ///     5,
    ///     UNIX_EPOCH + Duration::from_secs(1_705_314_600),
    /// );
    /// assert_eq!(blob.pathname, "a.txt");
    /// ```
    pub fn new(
        url: impl Into<String>,
        download_url: impl Into<String>,
        pathname: impl Into<String>,
        size: u64,
        uploaded_at: SystemTime,
    ) -> Self {
        Self {
            url: url.into(),
            download_url: download_url.into(),
            pathname: pathname.into(),
            size,
            uploaded_at,
            etag: None,
        }
    }
}

impl ListPage {
    /// The cursor for the next page, or `None` on the last page.
    pub fn next_cursor(&self) -> Option<&str> {
        self.cursor
            .as_deref()
            .filter(|cursor| self.has_more && !cursor.is_empty())
    }
}

/// The result of [`create_folder`](crate::BlobClient::create_folder).
///
/// [`Folder::new`] requires the returned pathname and URL explicitly.
///
/// ```compile_fail
/// let folder = vercel_blob::Folder::default();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Folder {
    /// The folder pathname, ending in `/`.
    pub pathname: String,
    /// The folder's URL.
    pub url: String,
}

impl Folder {
    /// Constructs a folder result with its actual pathname (ending in `/`)
    /// and URL; neither is synthesized from missing data.
    pub fn new(pathname: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            pathname: pathname.into(),
            url: url.into(),
        }
    }
}

/// An uploaded part of a multipart upload, passed to
/// [`MultipartUpload::complete`](crate::MultipartUpload::complete).
///
/// Use [`Part::new`]; there is no default part numbered zero with an empty ETag.
///
/// ```compile_fail
/// let part = vercel_blob::Part::default();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Part {
    /// The part's position, starting at 1.
    pub part_number: u32,
    /// The ETag the service returned for the part.
    pub etag: String,
}

impl Part {
    /// A part recorded earlier, e.g. to complete an upload from another process.
    pub fn new(part_number: u32, etag: impl Into<String>) -> Self {
        Self {
            part_number,
            etag: etag.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn decodes_head_response() {
        let head: HeadBlob = serde_json::from_str(
            r#"{"url":"https://s.public.blob.vercel-storage.com/a.txt",
                "downloadUrl":"https://s.public.blob.vercel-storage.com/a.txt?download=1",
                "pathname":"a.txt","contentType":"text/plain",
                "contentDisposition":"inline; filename=\"a.txt\"","size":13,
                "uploadedAt":"2024-01-15T10:30:00.000Z","cacheControl":"max-age=31536000",
                "somethingNew":true}"#,
        )
        .unwrap();
        assert_eq!(head.size, 13);
        assert_eq!(
            head.uploaded_at,
            UNIX_EPOCH + Duration::from_secs(1_705_314_600)
        );
    }

    // @lat: [[tests#vercel-blob#Metadata responses reject missing required fields]]
    #[test]
    fn metadata_responses_reject_missing_required_fields() {
        let payload = serde_json::json!({
            "url": "https://s.public.blob.vercel-storage.com/a.txt",
            "downloadUrl": "https://s.public.blob.vercel-storage.com/a.txt?download=1",
            "pathname": "a.txt",
            "size": 0,
            "uploadedAt": "2024-01-15T10:30:00.000Z",
            "contentType": "text/plain",
            "contentDisposition": "inline",
            "cacheControl": "max-age=60"
        });
        let head: HeadBlob = serde_json::from_value(payload.clone()).unwrap();
        let listed: ListBlob = serde_json::from_value(payload.clone()).unwrap();
        // Zero is real data for an empty blob, not a substitute for missing size.
        assert_eq!(head.size, 0);
        assert_eq!(listed.size, 0);
        assert_eq!(head.uploaded_at, listed.uploaded_at);
        assert_ne!(head.uploaded_at, UNIX_EPOCH);

        for field in ["url", "downloadUrl", "pathname", "size", "uploadedAt"] {
            let mut incomplete = payload.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<HeadBlob>(incomplete.clone()).is_err());
            assert!(serde_json::from_value::<ListBlob>(incomplete).is_err());
        }
        let mut list_payload = payload.clone();
        for field in ["contentType", "contentDisposition", "cacheControl"] {
            let mut incomplete = payload.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<HeadBlob>(incomplete).is_err());
            list_payload.as_object_mut().unwrap().remove(field);
        }
        // List results omit head-only metadata; they remain a distinct shape.
        assert!(serde_json::from_value::<ListBlob>(list_payload.clone()).is_ok());
        assert!(serde_json::from_value::<HeadBlob>(list_payload).is_err());
    }

    #[test]
    fn next_cursor_requires_has_more() {
        let mut page = ListPage {
            cursor: Some("c".into()),
            ..ListPage::default()
        };
        assert_eq!(page.next_cursor(), None);
        page.has_more = true;
        assert_eq!(page.next_cursor(), Some("c"));
        page.cursor = Some(String::new());
        assert_eq!(page.next_cursor(), None);
    }
}
