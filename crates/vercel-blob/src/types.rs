//! Options and response types.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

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
/// Fields are public to read; `#[non_exhaustive]` lets new ones be added. To
/// build one (e.g. for a test double), start from [`Default`]:
///
/// ```
/// let mut put = vercel_blob::PutBlob::default();
/// put.pathname = "a.txt".into();
/// put.url = "https://store.public.blob.vercel-storage.com/a.txt".into();
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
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

/// Blob metadata returned by [`head`](crate::BlobClient::head). Build one
/// from [`Default`] like [`PutBlob`].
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

macro_rules! default_with_epoch {
    ($($ty:ident { $($field:ident),* }),*) => {$(
        impl Default for $ty {
            /// Empty strings, zero size and `uploaded_at` at the Unix epoch.
            fn default() -> Self {
                Self { uploaded_at: UNIX_EPOCH, $($field: Default::default()),* }
            }
        }
    )*};
}
default_with_epoch!(
    HeadBlob {
        url,
        download_url,
        pathname,
        size,
        content_type,
        content_disposition,
        cache_control,
        etag
    },
    ListBlob {
        url,
        download_url,
        pathname,
        size,
        etag
    }
);

impl ListPage {
    /// The cursor for the next page, or `None` on the last page.
    pub fn next_cursor(&self) -> Option<&str> {
        self.cursor
            .as_deref()
            .filter(|cursor| self.has_more && !cursor.is_empty())
    }
}

/// The result of [`create_folder`](crate::BlobClient::create_folder).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Folder {
    /// The folder pathname, ending in `/`.
    pub pathname: String,
    /// The folder's URL.
    pub url: String,
}

/// An uploaded part of a multipart upload, passed to
/// [`MultipartUpload::complete`](crate::MultipartUpload::complete).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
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
