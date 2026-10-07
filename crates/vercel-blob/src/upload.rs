//! The multipart upload engine shared by in-memory bodies, files and streams.
//!
//! A source is a stream of parts; [`upload_parts`] starts an upload, keeps at
//! most [`CONCURRENCY`] parts in flight and completes it. Reading the next
//! part and driving in-flight uploads are polled together in the caller's
//! task (no spawning), and a part is read only when a slot is free, so memory
//! stays near `(CONCURRENCY + 1) * PART_SIZE` however large the source.

use std::future::poll_fn;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use tokio::io::{AsyncRead, ReadBuf};
use vercel_core::token::BoxFuture;

use crate::multipart::{CONCURRENCY, MAX_PARTS, PART_SIZE};
use crate::ops::{CreateMultipartUploadRequest, PutOptions, put_single};
use crate::{BlobClient, Body, Error, PutBlob, Result};

/// Chunk size when reading files and readers.
pub(crate) const READ_CHUNK: usize = 1024 * 1024;

/// A boxed source of upload chunks or parts.
pub(crate) type Source = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Uploads every part of `parts` (each non-empty, at most [`PART_SIZE`])
/// and completes the upload. An empty source is sent as an ordinary empty
/// put, so no upload session is started for it.
pub(crate) async fn upload_parts(
    client: &BlobClient,
    pathname: String,
    options: PutOptions,
    timeout: Option<Duration>,
    mut parts: Source,
) -> Result<PutBlob> {
    // Peek before creating the upload: the service refuses empty parts.
    let Some(first) = next(&mut parts).await else {
        return put_single(client, pathname, &options, Body::empty(), timeout).await;
    };
    let first = first?;

    let mut create = CreateMultipartUploadRequest::with_options(client.clone(), pathname, options);
    if let Some(timeout) = timeout {
        create = create.timeout(timeout);
    }
    let upload = create.send().await?;

    let source = Prepend {
        first: Some(first),
        rest: parts,
    };
    let parts = drive_bounded(
        source,
        |number, bytes| {
            let mut request = upload.upload_part(number, bytes);
            if let Some(timeout) = timeout {
                request = request.timeout(timeout);
            }
            Box::pin(request.send())
        },
        CONCURRENCY,
    )
    .await?;

    let mut complete = upload.complete(parts);
    if let Some(timeout) = timeout {
        complete = complete.timeout(timeout);
    }
    complete.send().await
}

async fn next(source: &mut Source) -> Option<Result<Bytes>> {
    poll_fn(|cx| source.as_mut().poll_next(cx)).await
}

/// Pulls items from `source` while fewer than `limit` futures are in flight,
/// numbering them from 1, and collects every output. Returns the first error
/// (from the source or a future), dropping and so cancelling the rest.
pub(crate) async fn drive_bounded<T, R>(
    mut source: impl Stream<Item = Result<T>> + Unpin,
    mut start: impl FnMut(u32, T) -> BoxFuture<'static, Result<R>>,
    limit: usize,
) -> Result<Vec<R>> {
    let limit = limit.max(1);
    let mut in_flight: Vec<BoxFuture<'static, Result<R>>> = Vec::with_capacity(limit);
    let mut outputs = Vec::new();
    let mut number: u32 = 1;
    let mut source_done = false;
    poll_fn(|cx| {
        loop {
            let mut progressed = false;
            while !source_done && in_flight.len() < limit {
                match Pin::new(&mut source).poll_next(cx) {
                    Poll::Ready(Some(Ok(item))) => {
                        if number > MAX_PARTS {
                            return Poll::Ready(Err(Error::invalid_input(
                                "body needs more than 10,000 parts",
                            )));
                        }
                        in_flight.push(start(number, item));
                        number += 1;
                        progressed = true;
                    }
                    Poll::Ready(Some(Err(err))) => return Poll::Ready(Err(err)),
                    Poll::Ready(None) => source_done = true,
                    Poll::Pending => break,
                }
            }
            let mut i = 0;
            while let Some(future) = in_flight.get_mut(i) {
                match future.as_mut().poll(cx) {
                    Poll::Ready(Ok(output)) => {
                        outputs.push(output);
                        drop(in_flight.swap_remove(i));
                        progressed = true;
                    }
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Pending => i += 1,
                }
            }
            if source_done && in_flight.is_empty() {
                return Poll::Ready(Ok(()));
            }
            // Otherwise the source or an in-flight future will wake us.
            if !progressed {
                return Poll::Pending;
            }
        }
    })
    .await?;
    Ok(outputs)
}

/// A streaming request body. reqwest requires `Sync`; `SyncWrapper` provides
/// it by permitting only `&mut` access (which `poll_frame` has), so no lock is
/// needed. A known length becomes the `Content-Length`; otherwise the body is
/// sent chunked.
///
/// reqwest wraps body errors in its own transport error, which would turn a
/// source failure into a retryable `Error::Http`. So the original error goes
/// through a oneshot to the request (an atomic hand-off, no lock) and reqwest
/// only sees [`SourceFailed`]; see [`source_failure`].
pub(crate) struct StreamBody {
    inner: sync_wrapper::SyncWrapper<Inner>,
    len: Option<u64>,
}

struct Inner {
    chunks: Source,
    failure: Option<tokio::sync::oneshot::Sender<Error>>,
}

/// What reqwest sees when the upload source fails; the real error is
/// delivered through the oneshot.
#[derive(Debug, thiserror::Error)]
#[error("the upload source failed")]
pub(crate) struct SourceFailed;

impl StreamBody {
    /// The request body, and where its source's error (if any) arrives.
    pub(crate) fn wrap(
        chunks: Source,
        len: Option<u64>,
    ) -> (reqwest::Body, tokio::sync::oneshot::Receiver<Error>) {
        let (failure, failed) = tokio::sync::oneshot::channel();
        let body = Self {
            inner: sync_wrapper::SyncWrapper::new(Inner {
                chunks,
                failure: Some(failure),
            }),
            len,
        };
        (reqwest::Body::wrap(body), failed)
    }
}

/// The error for a failed send: the source's own error if the body failed,
/// otherwise the transport error.
pub(crate) fn source_failure(
    failed: Option<tokio::sync::oneshot::Receiver<Error>>,
    err: reqwest::Error,
) -> Error {
    match failed.map(|mut failed| failed.try_recv()) {
        Some(Ok(source)) => source,
        _ => Error::Http(err),
    }
}

impl http_body::Body for StreamBody {
    type Data = Bytes;
    type Error = SourceFailed;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Bytes>, SourceFailed>>> {
        let inner = self.get_mut().inner.get_mut();
        match inner.chunks.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => Poll::Ready(Some(Ok(http_body::Frame::data(chunk)))),
            Poll::Ready(Some(Err(err))) => {
                if let Some(failure) = inner.failure.take() {
                    let _ = failure.send(err);
                }
                Poll::Ready(Some(Err(SourceFailed)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.len
            .map(http_body::SizeHint::with_exact)
            .unwrap_or_default()
    }
}

/// `first`, then everything from `rest`.
struct Prepend {
    first: Option<Bytes>,
    rest: Source,
}

impl Stream for Prepend {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.first.take() {
            Some(first) => Poll::Ready(Some(Ok(first))),
            None => self.rest.as_mut().poll_next(cx),
        }
    }
}

/// Zero-copy [`PART_SIZE`] slices of an in-memory body.
pub(crate) fn slices(bytes: Bytes) -> Source {
    struct Slices(Bytes);
    impl Stream for Slices {
        type Item = Result<Bytes>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.0.is_empty() {
                return Poll::Ready(None);
            }
            let len = self.0.len().min(PART_SIZE);
            Poll::Ready(Some(Ok(self.0.split_to(len))))
        }
    }
    Box::pin(Slices(bytes))
}

/// Regroups arbitrary chunks into parts of exactly [`PART_SIZE`] bytes (the
/// last one shorter). Large chunks are cut into parts without copying (the
/// unread rest stays a zero-copy remainder); only bytes topping up a partly
/// filled part are copied, so at most one part is buffered.
pub(crate) fn parts(chunks: Source) -> Source {
    struct Parts {
        chunks: Source,
        /// The unread rest of the last chunk.
        remainder: Bytes,
        /// A partly filled part, assembled from small chunks.
        buffer: BytesMut,
        done: bool,
    }
    impl Stream for Parts {
        type Item = Result<Bytes>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = &mut *self;
            loop {
                if !this.remainder.is_empty() {
                    if this.buffer.is_empty() && this.remainder.len() >= PART_SIZE {
                        return Poll::Ready(Some(Ok(this.remainder.split_to(PART_SIZE))));
                    }
                    let take = (PART_SIZE - this.buffer.len()).min(this.remainder.len());
                    this.buffer
                        .extend_from_slice(&this.remainder.split_to(take));
                    if this.buffer.len() == PART_SIZE {
                        return Poll::Ready(Some(Ok(this.buffer.split().freeze())));
                    }
                    continue;
                }
                if this.done {
                    if this.buffer.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(this.buffer.split().freeze())));
                }
                match this.chunks.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(chunk))) => this.remainder = chunk,
                    Poll::Ready(Some(Err(err))) => {
                        this.done = true;
                        this.buffer.clear();
                        return Poll::Ready(Some(Err(err)));
                    }
                    Poll::Ready(None) => this.done = true,
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
    }
    Box::pin(Parts {
        chunks,
        remainder: Bytes::new(),
        buffer: BytesMut::new(),
        done: false,
    })
}

/// Chunks read from an async reader (e.g. a file).
pub(crate) fn read_chunks(reader: impl AsyncRead + Send + Unpin + 'static) -> Source {
    struct ReadChunks<R> {
        reader: R,
        scratch: Vec<u8>,
        done: bool,
    }
    impl<R: AsyncRead + Unpin> Stream for ReadChunks<R> {
        type Item = Result<Bytes>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = &mut *self;
            if this.done {
                return Poll::Ready(None);
            }
            let mut buf = ReadBuf::new(&mut this.scratch);
            match Pin::new(&mut this.reader).poll_read(cx, &mut buf) {
                Poll::Ready(Ok(())) if buf.filled().is_empty() => {
                    this.done = true;
                    Poll::Ready(None)
                }
                Poll::Ready(Ok(())) => Poll::Ready(Some(Ok(Bytes::copy_from_slice(buf.filled())))),
                Poll::Ready(Err(err)) => {
                    this.done = true;
                    Poll::Ready(Some(Err(Error::Body(Box::new(err)))))
                }
                Poll::Pending => Poll::Pending,
            }
        }
    }
    Box::pin(ReadChunks {
        reader,
        scratch: vec![0; READ_CHUNK],
        done: false,
    })
}

/// Adapts a caller's stream (any chunk and error types) into a [`Source`].
pub(crate) fn from_stream<S, B, E>(stream: S) -> Source
where
    S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
    B: Into<Bytes>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    struct Mapped<S>(Pin<Box<S>>);
    impl<S, B, E> Stream for Mapped<S>
    where
        S: Stream<Item = std::result::Result<B, E>>,
        B: Into<Bytes>,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        type Item = Result<Bytes>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.0.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => Poll::Ready(Some(Ok(chunk.into()))),
                Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(Error::Body(err.into())))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }
    Box::pin(Mapped(Box::pin(stream)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A stream over a fixed list of items.
    fn items<T: Send + Unpin + 'static>(
        items: Vec<Result<T>>,
    ) -> impl Stream<Item = Result<T>> + Unpin {
        struct Items<T>(std::vec::IntoIter<Result<T>>);
        impl<T: Unpin> Stream for Items<T> {
            type Item = Result<T>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                Poll::Ready(self.0.next())
            }
        }
        Items(items.into_iter())
    }

    async fn collect(mut source: Source) -> Vec<Bytes> {
        let mut out = Vec::new();
        while let Some(item) = next(&mut source).await {
            out.push(item.unwrap());
        }
        out
    }

    // @lat: [[tests#vercel-blob#Multipart concurrency is bounded without spawning]]
    #[tokio::test]
    async fn drive_bounded_limits_concurrency_and_numbers_parts() {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let source = items((0..20).map(Ok).collect());
        let mut outputs = drive_bounded(
            source,
            |number, item: i32| {
                let (running, peak) = (running.clone(), peak.clone());
                Box::pin(async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok((number, item))
                })
            },
            3,
        )
        .await
        .unwrap();
        outputs.sort();
        let expected: Vec<_> = (0..20).map(|i| (i as u32 + 1, i)).collect();
        assert_eq!(outputs, expected);
        assert_eq!(peak.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn drive_bounded_stops_at_first_error() {
        let started = Arc::new(AtomicUsize::new(0));
        let failing = drive_bounded(
            items((0..10).map(Ok).collect()),
            |_, item: i32| {
                let started = started.clone();
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    if item == 1 {
                        return Err(Error::invalid_input("boom"));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(item)
                })
            },
            2,
        );
        assert!(matches!(failing.await, Err(Error::InvalidInput(_))));
        assert!(started.load(Ordering::SeqCst) < 10, "stopped early");

        // A source error stops it as well.
        let source = items(vec![Ok(1), Err(Error::invalid_input("read failed"))]);
        let result =
            drive_bounded(source, |_, item: i32| Box::pin(async move { Ok(item) }), 2).await;
        assert!(matches!(result, Err(Error::InvalidInput(_))));
    }

    #[tokio::test]
    async fn regroups_chunks_into_full_parts() {
        let chunk = Bytes::from(vec![7u8; PART_SIZE / 3 + 1]);
        let chunks: Vec<_> = (0..7).map(|_| Ok(chunk.clone())).collect();
        let total = (PART_SIZE / 3 + 1) * 7;
        let out = collect(parts(Box::pin(items(chunks)))).await;
        let sizes: Vec<_> = out.iter().map(Bytes::len).collect();
        assert_eq!(sizes, [PART_SIZE, PART_SIZE, total - 2 * PART_SIZE]);
        assert!(collect(parts(Box::pin(items(vec![])))).await.is_empty());
    }

    // @lat: [[tests#vercel-blob#Large chunks become parts without copying]]
    #[tokio::test]
    async fn large_chunks_become_parts_without_copying() {
        let big = Bytes::from(vec![3u8; 3 * PART_SIZE + 5]);
        let range = big.as_ptr() as usize..big.as_ptr() as usize + big.len();
        // A small chunk first, so one part must be topped up from the big one.
        let source = items(vec![Ok(Bytes::from_static(b"head")), Ok(big.clone())]);
        let out = collect(parts(Box::pin(source))).await;
        let sizes: Vec<_> = out.iter().map(Bytes::len).collect();
        assert_eq!(sizes, [PART_SIZE, PART_SIZE, PART_SIZE, 9]);
        // Only the topped-up first part was copied; the full parts cut from the
        // big chunk point into its memory.
        assert!(
            !range.contains(&(out[0].as_ptr() as usize)),
            "first part is assembled"
        );
        for part in &out[1..3] {
            assert!(
                range.contains(&(part.as_ptr() as usize)),
                "full part was copied"
            );
        }
        assert_eq!(out.concat(), [&b"head"[..], &big[..]].concat());
    }

    #[tokio::test]
    async fn slices_and_reads_are_lossless() {
        let data: Vec<u8> = (0..PART_SIZE + 10).map(|i| (i % 251) as u8).collect();
        let sliced = collect(slices(Bytes::from(data.clone()))).await;
        assert_eq!(
            sliced.iter().map(Bytes::len).collect::<Vec<_>>(),
            [PART_SIZE, 10]
        );
        let read = collect(parts(read_chunks(std::io::Cursor::new(data.clone())))).await;
        assert_eq!(read.concat(), data);
    }
}
