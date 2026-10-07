//! [`GetBlob`] and [`BodyStream`]: a downloaded blob and its body.

use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use bytes::Bytes;
use futures_core::Stream;
use http::{HeaderMap, StatusCode, header};
use reqwest::Url;

use crate::{Error, Result, pathname, timefmt};

/// A downloaded blob: metadata from the response headers, plus the body,
/// which is read on demand.
pub struct GetBlob {
    url: String,
    download_url: String,
    pathname: String,
    response: reqwest::Response,
}

impl GetBlob {
    pub(crate) fn new(
        url: &Url,
        pathname: String,
        download_url: String,
        response: reqwest::Response,
    ) -> Self {
        Self {
            url: url.as_str().to_owned(),
            download_url,
            pathname,
            response,
        }
    }

    /// Splits off the body; the remaining metadata keeps status and headers.
    #[cfg(feature = "blocking")]
    pub(crate) fn into_parts(self) -> (Self, BodyStream) {
        let mut meta = http::Response::new(reqwest::Body::from(Bytes::new()));
        *meta.status_mut() = self.response.status();
        *meta.headers_mut() = self.response.headers().clone();
        let stream = BodyStream {
            body: reqwest::Body::from(self.response),
        };
        let meta = Self {
            url: self.url,
            download_url: self.download_url,
            pathname: self.pathname,
            response: reqwest::Response::from(meta),
        };
        (meta, stream)
    }

    /// Builds a download from an HTTP response, e.g. for a test double that
    /// stands in for [`BlobClient::get`](crate::BlobClient::get). The
    /// pathname and download URL are derived from `url`.
    ///
    /// ```
    /// # async fn run() -> vercel_blob::Result<()> {
    /// let response = http::Response::builder()
    ///     .header("content-type", "text/plain")
    ///     .body(bytes::Bytes::from("hello"))
    ///     .unwrap();
    /// let got = vercel_blob::GetBlob::from_response(
    ///     "https://store.public.blob.vercel-storage.com/a.txt",
    ///     response,
    /// )?;
    /// assert_eq!(got.pathname(), "a.txt");
    /// assert_eq!(got.bytes().await?, "hello");
    /// # Ok(()) }
    /// ```
    pub fn from_response(url: &str, response: http::Response<Bytes>) -> Result<Self> {
        let url = Url::parse(url).map_err(|_| Error::invalid_input("invalid blob URL"))?;
        let pathname = pathname::pathname_of(&url);
        let download_url = pathname::download_url(&url);
        Ok(Self::new(
            &url,
            pathname,
            download_url,
            reqwest::Response::from(response),
        ))
    }

    /// The blob's URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// A URL that makes browsers download the blob instead of displaying it.
    pub fn download_url(&self) -> &str {
        &self.download_url
    }

    /// The pathname within the store.
    pub fn pathname(&self) -> &str {
        &self.pathname
    }

    /// The HTTP status: `200 OK`, or `304 Not Modified` for a matching
    /// [`if_none_match`](crate::ops::GetRequest::if_none_match).
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    /// `true` if the blob matched the given ETag; the body is then empty.
    pub fn is_not_modified(&self) -> bool {
        self.status() == StatusCode::NOT_MODIFIED
    }

    /// All response headers.
    pub fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    /// The `Content-Type`.
    pub fn content_type(&self) -> Option<&str> {
        self.header(header::CONTENT_TYPE)
    }

    /// The body size from `Content-Length`, when the server sent it.
    ///
    /// `None` for responses compressed in transit (the CDN brotli-encodes
    /// compressible blobs): the decoded size is only known once read. Use
    /// [`HeadBlob::size`](crate::HeadBlob::size) for the stored size.
    pub fn size(&self) -> Option<u64> {
        self.header(header::CONTENT_LENGTH)?.parse().ok()
    }

    /// The `Content-Disposition`.
    pub fn content_disposition(&self) -> Option<&str> {
        self.header(header::CONTENT_DISPOSITION)
    }

    /// The `Cache-Control`.
    pub fn cache_control(&self) -> Option<&str> {
        self.header(header::CACHE_CONTROL)
    }

    /// The `ETag`, for conditional requests with
    /// [`if_none_match`](crate::ops::GetRequest::if_none_match).
    pub fn etag(&self) -> Option<&str> {
        self.header(header::ETAG)
    }

    /// When the blob was uploaded, from `Last-Modified`.
    pub fn uploaded_at(&self) -> Option<SystemTime> {
        timefmt::parse_http_date(self.header(header::LAST_MODIFIED)?)
    }

    fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.response.headers().get(name)?.to_str().ok()
    }

    /// Reads the whole body into memory, decoded if it was compressed in transit.
    pub async fn bytes(self) -> Result<Bytes> {
        Ok(self.response.bytes().await?)
    }

    /// Streams the body to the file at `path`, replacing it, and returns the
    /// bytes written. The download goes to `<path>.part` first and is renamed
    /// when complete, so `path` never holds a partial file; on failure the
    /// partial file is removed. The parent directory must exist.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
    /// let written = client.get("videos/talk.mp4").send().await?.save_to("talk.mp4").await?;
    /// # drop(written); Ok(()) }
    /// ```
    pub async fn save_to(self, path: impl AsRef<Path>) -> Result<u64> {
        let path = path.as_ref();
        save_stream(path, Bytes::new(), Some(self.into_stream())).await
    }

    /// Reads the next chunk of the body; `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        Ok(self.response.chunk().await?)
    }

    /// The body as a [`Stream`] of chunks, e.g. for
    /// `axum::body::Body::from_stream`, without buffering the whole blob.
    pub fn into_stream(self) -> BodyStream {
        BodyStream {
            body: reqwest::Body::from(self.response),
        }
    }
}

impl fmt::Debug for GetBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GetBlob")
            .field("url", &self.url)
            .field("pathname", &self.pathname)
            .field("status", &self.status())
            .field("content_type", &self.content_type())
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

/// A blob body as a [`Stream`] of byte chunks. Created by
/// [`GetBlob::into_stream`].
#[must_use = "streams do nothing unless polled"]
pub struct BodyStream {
    body: reqwest::Body,
}

impl Stream for BodyStream {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            let frame = match http_body::Body::poll_frame(Pin::new(&mut self.body), cx) {
                Poll::Ready(Some(Ok(frame))) => frame,
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err.into()))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            };
            // Skip trailers and empty frames.
            if let Ok(data) = frame.into_data()
                && !data.is_empty()
            {
                return Poll::Ready(Some(Ok(data)));
            }
        }
    }
}

impl fmt::Debug for BodyStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BodyStream").finish_non_exhaustive()
    }
}

/// A fresh `<name>.<random>.part` next to `path`. Each call gets its own,
/// so concurrent saves to one target never share a temporary file.
pub(crate) fn part_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{:016x}.part", fastrand::u64(..)));
    path.with_file_name(name)
}

/// How often to draw a new temporary name if one already exists.
const CREATE_ATTEMPTS: usize = 16;

/// Owns a temporary file: removes it when dropped unless [`keep`](Self::keep)
/// was called. This makes cleanup cancellation-safe: a `save_to` future that
/// is dropped (timeout, `select!`, abort) still removes its file.
struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    /// The file was renamed into place: nothing to clean up.
    fn keep(mut self) {
        self.path = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // A quick synchronous unlink, as the `tempfile` crate does; there is
        // no async drop, and spawning a task for it would be a hidden spawn.
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Creates a temporary file next to `path` that did not exist before
/// (`create_new`), so it belongs to this call alone.
///
/// Created synchronously: an async open cancelled midway could still create
/// the file after its owner is gone, leaking it.
fn create_part(path: &Path) -> Result<(TempFile, tokio::fs::File)> {
    let mut last = None;
    for _ in 0..CREATE_ATTEMPTS {
        let part = part_path(path);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(file) => {
                return Ok((
                    TempFile { path: Some(part) },
                    tokio::fs::File::from_std(file),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => last = Some(err),
            Err(err) => return Err(Error::Io(err)),
        }
    }
    Err(Error::Io(last.unwrap_or_else(|| {
        std::io::Error::other("no temporary file name")
    })))
}

/// Writes `head` and then `body` to a temporary file of its own, then renames
/// it over `path`. However this ends (error, or the future being dropped), the
/// temporary file is removed unless the rename succeeded.
pub(crate) async fn save_stream(path: &Path, head: Bytes, body: Option<BodyStream>) -> Result<u64> {
    use tokio::io::AsyncWriteExt;

    // `part` is declared before `file`, so on drop the handle closes first
    // and the removal also works where open files cannot be deleted (Windows).
    let (part, file) = create_part(path)?;
    let mut file = file;
    file.write_all(&head).await.map_err(Error::Io)?;
    let mut written = head.len() as u64;
    if let Some(mut body) = body {
        while let Some(chunk) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            let chunk = chunk?;
            file.write_all(&chunk).await.map_err(Error::Io)?;
            written += chunk.len() as u64;
        }
    }
    file.flush().await.map_err(Error::Io)?;
    file.sync_all().await.map_err(Error::Io)?;
    drop(file);
    // Atomic: the target is either the old file or this complete one.
    tokio::fs::rename(part.path(), path)
        .await
        .map_err(Error::Io)?;
    part.keep();
    Ok(written)
}
