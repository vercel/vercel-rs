//! Synchronous Blob API (feature `blocking`).
//!
//! The same client, builders and names as the async API, but `.send()`
//! returns the result directly. For scripts, CLIs and other code without an
//! async runtime:
//!
//! ```no_run
//! # fn run() -> vercel_blob::Result<()> {
//! use vercel_blob::blocking::BlobClient;
//! use vercel_blob::vercel_core::blocking::Context;
//!
//! let client = BlobClient::new(&Context::from_env()?)?;
//! let put = client.put("notes/today.txt", "hello").send()?;
//! let text = client.get(&put).send()?.bytes()?;
//! for page in client.list().prefix("notes/").pages() {
//!     for item in page?.blobs {
//!         println!("{}", item.pathname);
//!     }
//! }
//! # drop(text); Ok(()) }
//! ```
//!
//! Clients run on a [`vercel_core::blocking::Context`]: one background
//! thread with a `current_thread` tokio runtime and the connection pool it
//! drives, shared by every blocking SDK client built from it. Each call runs
//! the async implementation there and parks the calling thread until the
//! result arrives, as `reqwest::blocking` does; there is one implementation,
//! not two. Works from any thread, including `tokio::task::spawn_blocking`,
//! and never panics.
//!
//! Inside async code, prefer the async API: a blocking call there still
//! completes (the work runs on the context's runtime thread) but holds up the
//! caller's executor thread while it waits.
//!
//! Callbacks and token providers may run on a blocking client's runtime
//! thread. Blocking SDK calls from there fail immediately with a
//! configuration error instead of waiting forever for that same thread. Queue
//! follow-up work outside the callback, or use the async client in async code.
//!
//! The runtime thread exits when the last clone of the context, and of every
//! client and result that uses it, is dropped.

pub mod ops;

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use futures_core::Stream;
use futures_util::StreamExt;

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use vercel_core::{RetryPolicy, Token, TokenProvider};

use crate::{BlobRef, Body, BodyStream, Error, ListBlob, ListPage, Part, Result};

/// A synchronous Vercel Blob client; see the [module docs](self).
///
/// Cheap to clone and `Send + Sync`; clones share one runtime and pool.
#[derive(Clone)]
pub struct BlobClient {
    inner: crate::BlobClient,
    rt: Rt,
}

impl fmt::Debug for BlobClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::BlobClient")
            .field(&self.inner)
            .finish()
    }
}

impl BlobClient {
    /// Starts configuring a client built from `context`: its environment,
    /// runtime and connection pool, shared by every blocking SDK client of
    /// the app. See [`crate::BlobClient::builder`].
    pub fn builder(context: &vercel_core::blocking::Context) -> BlobClientBuilder {
        BlobClientBuilder {
            inner: crate::BlobClient::builder(context.context()),
            rt: context.runtime().clone(),
        }
    }

    /// A client built from `context`, like [`crate::BlobClient::new`].
    pub fn new(context: &vercel_core::blocking::Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// Uploads `body` to `pathname`; see [`crate::BlobClient::put`].
    pub fn put(&self, pathname: impl Into<String>, body: impl Into<Body>) -> ops::PutRequest {
        ops::PutRequest::wrap(self.inner.put(pathname, body), &self.rt)
    }

    /// Uploads a local file, streamed from disk; see
    /// [`crate::BlobClient::put_file`].
    pub fn put_file(
        &self,
        pathname: impl Into<String>,
        path: impl AsRef<std::path::Path>,
    ) -> ops::PutFileRequest {
        ops::PutFileRequest::wrap(self.inner.put_file(pathname, path), &self.rt)
    }

    /// Uploads everything `reader` yields without buffering it whole, the
    /// synchronous counterpart of [`crate::BlobClient::put_stream`]. Reads
    /// run on the client runtime's blocking pool.
    pub fn put_reader(
        &self,
        pathname: impl Into<String>,
        reader: impl io::Read + Send + 'static,
    ) -> ops::PutReaderRequest {
        let request = crate::ops::PutStreamRequest::new(
            self.inner.clone(),
            pathname.into(),
            read_source(reader),
        );
        ops::PutReaderRequest::wrap(request, &self.rt)
    }

    /// Fetches a blob's metadata; see [`crate::BlobClient::head`].
    pub fn head(&self, blob: impl Into<BlobRef>) -> ops::HeadRequest {
        ops::HeadRequest::wrap(self.inner.head(blob), &self.rt)
    }

    /// Lists blobs; see [`crate::BlobClient::list`].
    pub fn list(&self) -> ops::ListRequest {
        ops::ListRequest::wrap(self.inner.list(), &self.rt)
    }

    /// Deletes blobs; see [`crate::BlobClient::delete`].
    pub fn delete<I>(&self, blobs: I) -> ops::DeleteRequest
    where
        I: IntoIterator,
        I::Item: Into<BlobRef>,
    {
        ops::DeleteRequest::wrap(self.inner.delete(blobs), &self.rt)
    }

    /// Copies a blob; see [`crate::BlobClient::copy`].
    pub fn copy(&self, from: impl Into<BlobRef>, to: impl Into<String>) -> ops::CopyRequest {
        ops::CopyRequest::wrap(self.inner.copy(from, to), &self.rt)
    }

    /// Creates a folder entry; see [`crate::BlobClient::create_folder`].
    pub fn create_folder(&self, pathname: impl Into<String>) -> ops::CreateFolderRequest {
        ops::CreateFolderRequest::wrap(self.inner.create_folder(pathname), &self.rt)
    }

    /// Downloads a blob; see [`crate::BlobClient::get`].
    pub fn get(&self, blob: impl Into<BlobRef>) -> ops::GetRequest {
        ops::GetRequest::wrap(self.inner.get(blob), &self.rt)
    }

    /// Rebuilds a multipart upload handle from persisted ids; see
    /// [`crate::BlobClient::resume_multipart_upload`].
    pub fn resume_multipart_upload(
        &self,
        pathname: impl Into<String>,
        upload_id: impl Into<String>,
        key: impl Into<String>,
    ) -> ops::ResumeMultipartUploadRequest {
        ops::ResumeMultipartUploadRequest::wrap(
            self.inner.resume_multipart_upload(pathname, upload_id, key),
            &self.rt,
        )
    }

    /// Starts a multipart upload; see
    /// [`crate::BlobClient::create_multipart_upload`].
    pub fn create_multipart_upload(
        &self,
        pathname: impl Into<String>,
    ) -> ops::CreateMultipartUploadRequest {
        ops::CreateMultipartUploadRequest::wrap(
            self.inner.create_multipart_upload(pathname),
            &self.rt,
        )
    }
}

/// Configures a [`BlobClient`]. Created by [`BlobClient::builder`].
#[derive(Debug)]
#[must_use]
pub struct BlobClientBuilder {
    inner: crate::BlobClientBuilder,
    rt: Rt,
}

impl BlobClientBuilder {
    /// Uses this read-write token instead of the environment.
    pub fn token(mut self, token: impl Into<Token>) -> Self {
        self.inner = self.inner.token(token);
        self
    }

    /// Resolves a read-write token from `provider` before every request
    /// attempt; see [`crate::BlobClientBuilder::token_provider`].
    pub fn token_provider(mut self, provider: impl TokenProvider) -> Self {
        self.inner = self.inner.token_provider(provider);
        self
    }

    /// Asks `provider` for the credentials before every request attempt;
    /// see [`crate::BlobClientBuilder::credentials`].
    pub fn credentials(
        mut self,
        provider: impl crate::credentials::BlobCredentialsProvider,
    ) -> Self {
        self.inner = self.inner.credentials(provider);
        self
    }

    /// Timeout for each request; see [`crate::BlobClientBuilder::timeout`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Retry policy for API requests.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.inner = self.inner.retry(retry);
        self
    }

    /// Overrides the API endpoint.
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.inner = self.inner.api_url(url);
        self
    }

    /// Builds the client.
    pub fn build(self) -> Result<BlobClient> {
        Ok(BlobClient {
            inner: self.inner.build()?,
            rt: self.rt,
        })
    }
}

pub(crate) use vercel_core::blocking::Runtime as Rt;

/// A downloaded blob; the body is read on demand. Implements [`io::Read`],
/// so it can be piped with `std::io::copy`.
pub struct GetBlob {
    /// Metadata only; the body lives in `body` (or, for test doubles, wholly
    /// in `buffered`).
    meta: crate::GetBlob,
    body: Option<(BodyStream, Rt)>,
    buffered: Bytes,
    /// A read failed and dropped the body: later reads fail too, rather than
    /// reporting a truncated blob as complete.
    failed: bool,
}

/// The most `bytes()` reserves up front from an untrusted `Content-Length`.
const MAX_RESERVE: u64 = 64 * 1024 * 1024;

impl GetBlob {
    pub(crate) fn wrap(inner: crate::GetBlob, rt: &Rt) -> Self {
        let (meta, body) = inner.into_parts();
        Self {
            meta,
            body: Some((body, rt.clone())),
            buffered: Bytes::new(),
            failed: false,
        }
    }

    /// Builds a download from an HTTP response, e.g. for a test double that
    /// stands in for [`BlobClient::get`]; see [`crate::GetBlob::from_response`].
    /// The body is served from memory, no runtime involved.
    ///
    /// ```
    /// use std::io::Read;
    ///
    /// let response = http::Response::new(bytes::Bytes::from("hello"));
    /// let mut got = vercel_blob::blocking::GetBlob::from_response(
    ///     "https://store.public.blob.vercel-storage.com/a.txt",
    ///     response,
    /// )?;
    /// let mut text = String::new();
    /// got.read_to_string(&mut text)?;
    /// assert_eq!(text, "hello");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_response(url: &str, response: http::Response<Bytes>) -> Result<Self> {
        let (parts, body) = response.into_parts();
        let meta =
            crate::GetBlob::from_response(url, http::Response::from_parts(parts, Bytes::new()))?;
        Ok(Self {
            meta,
            body: None,
            buffered: body,
            failed: false,
        })
    }

    /// The blob's URL.
    pub fn url(&self) -> &str {
        self.meta.url()
    }

    /// A URL that makes browsers download the blob.
    pub fn download_url(&self) -> &str {
        self.meta.download_url()
    }

    /// The pathname within the store.
    pub fn pathname(&self) -> &str {
        self.meta.pathname()
    }

    /// The HTTP status (`200`, or `304` for a matching `if_none_match`).
    pub fn status(&self) -> StatusCode {
        self.meta.status()
    }

    /// `true` if the blob matched the given ETag; the body is then empty.
    pub fn is_not_modified(&self) -> bool {
        self.meta.is_not_modified()
    }

    /// All response headers.
    pub fn headers(&self) -> &HeaderMap {
        self.meta.headers()
    }

    /// The `Content-Type`.
    pub fn content_type(&self) -> Option<&str> {
        self.meta.content_type()
    }

    /// The body size from `Content-Length`; see [`crate::GetBlob::size`].
    pub fn size(&self) -> Option<u64> {
        self.meta.size()
    }

    /// The `Content-Disposition`.
    pub fn content_disposition(&self) -> Option<&str> {
        self.meta.content_disposition()
    }

    /// The `Cache-Control`.
    pub fn cache_control(&self) -> Option<&str> {
        self.meta.cache_control()
    }

    /// The `ETag`.
    pub fn etag(&self) -> Option<&str> {
        self.meta.etag()
    }

    /// When the blob was uploaded, from `Last-Modified`.
    pub fn uploaded_at(&self) -> Option<SystemTime> {
        self.meta.uploaded_at()
    }

    /// Reads the rest of the body into memory.
    pub fn bytes(mut self) -> Result<Bytes> {
        self.check_failed()?;
        let head = std::mem::take(&mut self.buffered);
        let Some((mut body, rt)) = self.body.take() else {
            return Ok(head);
        };
        // One buffer, filled in place: the body is never held twice.
        let reserve = self.size().unwrap_or(0).min(MAX_RESERVE);
        let mut out = Vec::with_capacity(usize::try_from(reserve).unwrap_or(0));
        out.extend_from_slice(&head);
        let out = rt.block_on(async move {
            while let Some(chunk) = body.next().await {
                out.extend_from_slice(&chunk?);
            }
            Ok::<_, Error>(out)
        })?;
        Ok(out.into())
    }

    fn check_failed(&self) -> Result<()> {
        if self.failed {
            return Err(Error::Io(io::Error::other(
                "an earlier read of this download failed",
            )));
        }
        Ok(())
    }

    /// Streams the rest of the body to the file at `path`; see
    /// [`crate::GetBlob::save_to`].
    pub fn save_to(mut self, path: impl AsRef<std::path::Path>) -> Result<u64> {
        self.check_failed()?;
        if self.is_not_modified() {
            return Ok(0);
        }
        let path = path.as_ref().to_path_buf();
        let head = std::mem::take(&mut self.buffered);
        match self.body.take() {
            Some((body, rt)) => {
                rt.block_on(
                    async move { crate::download::save_stream(&path, head, Some(body)).await },
                )
            }
            // A test double: the whole body is in memory.
            None => crate::download::save_bytes(&path, &head),
        }
    }

    /// Reads the next chunk of the body; `None` at the end.
    pub fn chunk(&mut self) -> Result<Option<Bytes>> {
        self.check_failed()?;
        if !self.buffered.is_empty() {
            return Ok(Some(std::mem::take(&mut self.buffered)));
        }
        let Some((mut body, rt)) = self.body.take() else {
            return Ok(None);
        };
        let run = rt.run(async move {
            let chunk = body.next().await;
            (body, chunk)
        });
        // A failed run (cancelled or panicked) lost the body with it.
        let (body, chunk) = match run {
            Ok(done) => done,
            Err(err) => {
                self.failed = true;
                return Err(err.into());
            }
        };
        match chunk {
            Some(Ok(chunk)) => {
                self.body = Some((body, rt));
                Ok(Some(chunk))
            }
            Some(Err(err)) => {
                self.failed = true;
                Err(err)
            }
            None => Ok(None),
        }
    }
}

impl io::Read for GetBlob {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Nothing fits: return without touching the network, as `Read`
        // expects. Fetching here could stall (and on error drop the body).
        if buf.is_empty() {
            return Ok(0);
        }
        if self.buffered.is_empty() {
            match self.chunk().map_err(io::Error::other)? {
                Some(chunk) => self.buffered = chunk,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.buffered.len());
        let chunk = self.buffered.split_to(n);
        buf.get_mut(..n)
            .ok_or_else(|| io::Error::other("read buffer too small"))?
            .copy_from_slice(&chunk);
        Ok(n)
    }
}

impl fmt::Debug for GetBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::GetBlob")
            .field(&self.meta)
            .finish()
    }
}

/// An iterator over [`ListPage`]s, fetching each page on demand. Created by
/// [`ops::ListRequest::pages`].
pub struct ListPages {
    pub(crate) inner: Option<crate::ListPages>,
    pub(crate) rt: Rt,
}

impl Iterator for ListPages {
    type Item = Result<ListPage>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut pages = self.inner.take()?;
        let (pages, item) = match self.rt.run(async move {
            let item = pages.next_page().await;
            (pages, item)
        }) {
            Ok(result) => result,
            Err(err) => return Some(Err(err.into())),
        };
        if matches!(item, Some(Ok(_))) {
            self.inner = Some(pages);
        }
        item
    }
}

impl fmt::Debug for ListPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::ListPages")
            .field(&self.inner)
            .finish()
    }
}

/// An [`Iterator`] of every blob across pages. Created by
/// [`ops::ListRequest::blobs`]; see [`crate::ops::ListRequest::blobs`].
///
/// Each page is fetched with one blocking call; a failed page is an `Err`
/// item and ends the iterator.
#[must_use = "iterators do nothing unless consumed"]
pub struct ListBlobs {
    pub(crate) pages: ListPages,
    pub(crate) page: std::vec::IntoIter<ListBlob>,
}

impl Iterator for ListBlobs {
    type Item = Result<ListBlob>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(blob) = self.page.next() {
                return Some(Ok(blob));
            }
            match self.pages.next()? {
                Ok(page) => self.page = page.blobs.into_iter(),
                Err(err) => return Some(Err(err)),
            }
        }
    }
}

impl fmt::Debug for ListBlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::ListBlobs")
            .field("pages", &self.pages)
            .field("buffered", &self.page.len())
            .finish()
    }
}

/// An upload in progress; see [`crate::MultipartUpload`]. Cheap to clone, so
/// parts can be uploaded from several threads.
#[derive(Clone)]
pub struct MultipartUpload {
    inner: crate::MultipartUpload,
    rt: Rt,
}

impl MultipartUpload {
    /// The pathname the blob will have.
    pub fn pathname(&self) -> &str {
        self.inner.pathname()
    }

    /// The service's id for this upload.
    pub fn upload_id(&self) -> &str {
        self.inner.upload_id()
    }

    /// The service's storage key for this upload.
    pub fn key(&self) -> &str {
        self.inner.key()
    }

    /// Uploads one part; see [`crate::MultipartUpload::upload_part`].
    pub fn upload_part(&self, part_number: u32, body: impl Into<Body>) -> ops::UploadPartRequest {
        ops::UploadPartRequest::wrap(self.inner.upload_part(part_number, body), &self.rt)
    }

    /// Assembles the uploaded parts into the blob.
    pub fn complete(
        &self,
        parts: impl IntoIterator<Item = Part>,
    ) -> ops::CompleteMultipartUploadRequest {
        ops::CompleteMultipartUploadRequest::wrap(self.inner.complete(parts), &self.rt)
    }
}

impl fmt::Debug for MultipartUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::MultipartUpload")
            .field(&self.inner)
            .finish()
    }
}

/// Adapts a sync reader into an upload source. Each read runs on the
/// runtime's blocking pool, with the reader moved into the task and back:
/// exclusive ownership instead of a lock.
fn read_source<R: io::Read + Send + 'static>(reader: R) -> crate::upload::Source {
    type Read<R> = tokio::task::JoinHandle<((R, Vec<u8>), io::Result<Bytes>)>;

    struct BlockingReads<R> {
        /// The reader and its scratch buffer, moved to each read and back.
        reader: Option<(R, Vec<u8>)>,
        pending: Option<Read<R>>,
    }

    // The reader is only ever moved, never pinned.
    impl<R> Unpin for BlockingReads<R> {}

    impl<R: io::Read + Send + 'static> Stream for BlockingReads<R> {
        type Item = Result<Bytes>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            use std::task::Poll;
            let this = &mut *self;
            loop {
                if this.pending.is_none() {
                    let Some((mut reader, mut buf)) = this.reader.take() else {
                        return Poll::Ready(None); // finished or failed
                    };
                    this.pending = Some(tokio::task::spawn_blocking(move || {
                        // One zeroed buffer for every read; each chunk copies only
                        // what was read, so a short read keeps no spare capacity.
                        let read = reader
                            .read(&mut buf)
                            .map(|n| Bytes::copy_from_slice(buf.get(..n).unwrap_or_default()));
                        ((reader, buf), read)
                    }));
                }
                let Some(pending) = this.pending.as_mut() else {
                    return Poll::Ready(None);
                };
                let (reader, read) = match Pin::new(pending).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(done)) => done,
                    Poll::Ready(Err(join)) => {
                        this.pending = None;
                        return Poll::Ready(Some(Err(Error::Body(Box::new(join)))));
                    }
                };
                this.pending = None;
                match read {
                    Ok(chunk) if chunk.is_empty() => return Poll::Ready(None),
                    Ok(chunk) => {
                        this.reader = Some(reader);
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                        this.reader = Some(reader); // read again
                    }
                    Err(err) => return Poll::Ready(Some(Err(Error::Body(Box::new(err))))),
                }
            }
        }
    }

    Box::pin(BlockingReads {
        reader: Some((reader, vec![0; crate::upload::READ_CHUNK])),
        pending: None,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)] // a panicking body is the point

    use super::*;

    /// A body whose first poll panics, failing the runtime call reading it.
    struct Panics;

    impl http_body::Body for Panics {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, io::Error>>>
        {
            panic!("the body failed");
        }
    }

    fn runtime() -> Rt {
        vercel_core::blocking::Context::builder()
            .env(vercel_core::env::Env::default())
            .build()
            .unwrap()
            .runtime()
            .clone()
    }

    // @lat: [[tests#vercel-blob#Blocking reads stay failed after a failed call]]
    #[test]
    fn blocking_reads_stay_failed_after_a_failed_call() {
        let url = "https://store.public.blob.vercel-storage.com/a.txt";
        let meta = crate::GetBlob::from_response(url, http::Response::new(Bytes::new())).unwrap();
        let body = BodyStream::new(reqwest::Body::wrap(Panics), Duration::from_secs(5));
        let mut download = GetBlob {
            meta,
            body: Some((body, runtime())),
            buffered: Bytes::new(),
            failed: false,
        };
        let mut buf = [0u8; 8];
        assert!(io::Read::read(&mut download, &mut buf).is_err());
        // The body went down with the call: a later read must not report a
        // clean end of the blob.
        assert!(io::Read::read(&mut download, &mut buf).is_err());
    }
}
