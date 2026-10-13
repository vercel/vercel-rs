//! [`GetBlob`] and [`BodyStream`]: a downloaded blob and its body.

use std::fmt;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;
use http::{HeaderMap, StatusCode, header};
use reqwest::Url;

use crate::{Error, Result, idle, pathname, timefmt};

/// A downloaded blob: metadata from the response headers, plus the body,
/// which is read on demand.
pub struct GetBlob {
    url: String,
    download_url: String,
    pathname: String,
    response: reqwest::Response,
    /// The longest wait for the next chunk of the body.
    idle: Duration,
}

impl GetBlob {
    pub(crate) fn new(
        url: &Url,
        pathname: String,
        download_url: String,
        response: reqwest::Response,
        idle: Duration,
    ) -> Self {
        Self {
            url: url.as_str().to_owned(),
            download_url,
            pathname,
            response,
            idle,
        }
    }

    /// Splits off the body; the remaining metadata keeps status and headers.
    #[cfg(feature = "blocking")]
    pub(crate) fn into_parts(self) -> (Self, BodyStream) {
        let mut meta = http::Response::new(reqwest::Body::from(Bytes::new()));
        *meta.status_mut() = self.response.status();
        *meta.headers_mut() = self.response.headers().clone();
        let stream = BodyStream::new(reqwest::Body::from(self.response), self.idle);
        let meta = Self {
            url: self.url,
            download_url: self.download_url,
            pathname: self.pathname,
            response: reqwest::Response::from(meta),
            idle: self.idle,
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
            crate::BlobClient::DEFAULT_TIMEOUT,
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
        let mut body = self.into_stream();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out.into())
    }

    /// Streams the body to the file at `path`, replacing it, and returns the
    /// bytes written. The download goes to a unique temporary file beside
    /// `path` and is atomically persisted when complete, so `path` never holds
    /// a partial file. Failure or cancellation removes the temporary file.
    /// The parent directory must exist. A `304 Not Modified` answer (see
    /// [`if_none_match`](crate::ops::GetRequest::if_none_match)) has no body:
    /// `path` is left as it is and `0` returned.
    ///
    /// On Unix, temporary files stay owner-only while writing. New files use
    /// `0600` (restricted by umask); replacing an existing regular file keeps
    /// its read/write/execute permission bits. Symlinks are replaced without
    /// following them.
    ///
    /// ```no_run
    /// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
    /// let written = client.get("videos/talk.mp4").send().await?.save_to("talk.mp4").await?;
    /// # drop(written); Ok(()) }
    /// ```
    pub async fn save_to(self, path: impl AsRef<Path>) -> Result<u64> {
        if self.is_not_modified() {
            return Ok(0);
        }
        let path = path.as_ref();
        save_stream(path, Bytes::new(), Some(self.into_stream())).await
    }

    /// Reads the next chunk of the body; `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        idle::within(self.idle, async { Ok(self.response.chunk().await?) }).await
    }

    /// The body as a [`Stream`] of chunks, e.g. for
    /// `axum::body::Body::from_stream`, without buffering the whole blob.
    pub fn into_stream(self) -> BodyStream {
        BodyStream::new(reqwest::Body::from(self.response), self.idle)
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
///
/// Waiting longer than the request's timeout for the next chunk fails with
/// [`Error::Timeout`]; a body that keeps arriving may take longer overall.
#[must_use = "streams do nothing unless polled"]
pub struct BodyStream {
    body: reqwest::Body,
    idle: Duration,
    /// Armed while waiting for a chunk, so time the consumer spends between
    /// polls never counts.
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl BodyStream {
    pub(crate) fn new(body: reqwest::Body, idle: Duration) -> Self {
        Self {
            body,
            idle,
            stalled: None,
        }
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let frame = match http_body::Body::poll_frame(Pin::new(&mut this.body), cx) {
                Poll::Ready(Some(Ok(frame))) => frame,
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err.into()))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {
                    let idle = this.idle;
                    let stalled = this
                        .stalled
                        .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
                    if stalled.as_mut().poll(cx).is_ready() {
                        this.stalled = None;
                        return Poll::Ready(Some(Err(Error::Timeout(idle))));
                    }
                    return Poll::Pending;
                }
            };
            this.stalled = None; // progress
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

/// The most of the destination's name a temporary name repeats.
const MAX_PREFIX_BYTES: usize = 100;

/// Creates an exclusively owned file beside the destination. Creation is
/// synchronous so cancellation cannot leave a late-created, ownerless file.
fn create_part(path: &Path) -> Result<(tempfile::TempPath, std::fs::File)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // `<name>.<16 random>.part` must fit the common 255-byte name limit
    // wherever `<name>` does, so only the start of a long name is used.
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut end = name.len().min(MAX_PREFIX_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = format!("{}.", name.get(..end).unwrap_or_default());
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(".part").rand_bytes(16);
    // tempfile's default Unix mode is owner-only, including while downloading.
    let (file, part) = builder.tempfile_in(parent).map_err(Error::Io)?.into_parts();
    // Declare the owner before the file, so the file closes before cleanup.
    Ok((part, file))
}

/// Read permissions at completion, so changes made during the download are
/// respected. Only copy ordinary permission bits from regular files: symlinks
/// are replaced rather than followed, and special bits do not suit new content.
#[cfg(unix)]
fn replacement_permissions(path: &Path) -> Result<Option<std::fs::Permissions>> {
    use std::os::unix::fs::PermissionsExt;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(std::fs::Permissions::from_mode(
            metadata.permissions().mode() & 0o777,
        ))),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::Io(err)),
    }
}

/// Both async downloads and blocking test doubles use the same persistence
/// and ownership rules. On error the returned TempPath is dropped and cleaned.
fn persist_part(part: tempfile::TempPath, path: &Path) -> Result<()> {
    part.persist(path).map_err(|err| Error::Io(err.error))
}

/// Saves a buffered blocking test double without requiring a runtime.
#[cfg(feature = "blocking")]
pub(crate) fn save_bytes(path: &Path, bytes: &[u8]) -> Result<u64> {
    use std::io::Write;

    let (part, mut file) = create_part(path)?;
    file.write_all(bytes).map_err(Error::Io)?;
    #[cfg(unix)]
    if let Some(permissions) = replacement_permissions(path)? {
        file.set_permissions(permissions).map_err(Error::Io)?;
    }
    file.sync_all().map_err(Error::Io)?;
    drop(file);
    persist_part(part, path)?;
    Ok(bytes.len() as u64)
}

/// Writes `head` and then `body` to a temporary file of its own, then renames
/// it over `path`. However this ends (error, or the future being dropped), the
/// temporary file is removed unless the rename succeeded.
pub(crate) async fn save_stream(path: &Path, head: Bytes, body: Option<BodyStream>) -> Result<u64> {
    use tokio::io::AsyncWriteExt;

    // `part` is declared before `file`, so on drop the handle closes first
    // and the removal also works where open files cannot be deleted (Windows).
    let (part, file) = create_part(path)?;
    let mut file = tokio::fs::File::from_std(file);
    file.write_all(&head).await.map_err(Error::Io)?;
    let mut written = head.len() as u64;
    if let Some(mut body) = body {
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await.map_err(Error::Io)?;
            written += chunk.len() as u64;
        }
    }
    file.flush().await.map_err(Error::Io)?;
    #[cfg(unix)]
    if let Some(permissions) = replacement_permissions(path)? {
        // Apply permissions through the owned handle only after all bytes
        // have been written, never by reopening the temporary pathname.
        file.set_permissions(permissions).await.map_err(Error::Io)?;
    }
    file.sync_all().await.map_err(Error::Io)?;
    drop(file);
    // Synchronous persistence cannot outlive a cancelled future, as a
    // background rename could. TempPath handles replacement on each OS.
    persist_part(part, path)?;
    Ok(written)
}
