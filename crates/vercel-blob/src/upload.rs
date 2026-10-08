//! The multipart upload engine shared by in-memory bodies, files and streams.
//!
//! A source is a stream of parts; [`upload_parts`] starts an upload, keeps at
//! most [`CONCURRENCY`] parts in flight and completes it. Reading the next
//! part and driving in-flight uploads are polled together in the caller's
//! task (no spawning), and a part is read only when a slot is free, so memory
//! stays near `(CONCURRENCY + 1) * PART_SIZE` however large the source.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::io::AsyncRead;
use tokio_util::io::ReaderStream;
use vercel_core::token::BoxFuture;

use crate::idle::Progress;
use crate::multipart::{CONCURRENCY, MAX_PARTS, PART_SIZE};
use crate::ops::{CreateMultipartUploadRequest, PutOptions, put_single};
use crate::progress::{RequestProgress, Tracker};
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
    tracker: Option<Arc<Tracker>>,
) -> Result<PutBlob> {
    // Peek before creating the upload: the service refuses empty parts.
    let Some(first) = parts.next().await else {
        let progress = tracker.as_ref().map(Tracker::request);
        return put_single(client, pathname, &options, Body::empty(), timeout, progress).await;
    };
    let first = first?;

    let mut create = CreateMultipartUploadRequest::with_options(client.clone(), pathname, options);
    if let Some(timeout) = timeout {
        create = create.timeout(timeout);
    }
    let upload = create.send().await?;

    let source = stream::once(std::future::ready(Ok(first))).chain(parts);
    let parts = drive_bounded(
        source,
        |number, bytes| {
            // Parts and completion inherit the upload's timeout.
            let progress = tracker.as_ref().map(Tracker::request);
            Box::pin(upload.upload_part(number, bytes).progress(progress).send())
        },
        CONCURRENCY,
    )
    .await?;

    upload.complete(parts).send().await
}

/// Pulls items from `source` while fewer than `limit` futures are in flight,
/// numbering them from 1, and collects every output. Returns the first error
/// (from the source or a future), dropping and so cancelling the rest.
pub(crate) async fn drive_bounded<T, R>(
    source: impl Stream<Item = Result<T>> + Unpin,
    mut start: impl FnMut(u32, T) -> BoxFuture<'static, Result<R>>,
    limit: usize,
) -> Result<Vec<R>> {
    source
        .enumerate()
        .map(|(index, item)| {
            let item = item?;
            if index >= MAX_PARTS as usize {
                return Err(Error::invalid_input("body needs more than 10,000 parts"));
            }
            Ok(start(index as u32 + 1, item))
        })
        .try_buffer_unordered(limit.max(1))
        .try_collect()
        .await
}

/// The most bytes handed to the connection at once, so progress follows the
/// network rather than the size of the source's chunks.
const FRAME: usize = 64 * 1024;

/// A streaming request body. reqwest requires `Sync`; `SyncWrapper` provides
/// it by permitting only `&mut` access (which `poll_frame` has), so no lock is
/// needed. A known length becomes the `Content-Length`; otherwise the body is
/// sent chunked.
///
/// reqwest wraps body errors in its own transport error, which would turn a
/// source failure into a retryable `Error::Http`. So the original error goes
/// through a oneshot to the request (an atomic hand-off, no lock) and reqwest
/// only sees [`SourceFailed`]; see [`source_failure`].
///
/// Bytes go out in frames of at most [`FRAME`], each counting as
/// [`Progress`]. A body of known length must yield exactly that many bytes.
/// hyper stops polling such a body once the declared length is written, so
/// its final frame is held back until the source confirms its end: a file
/// that grew fails rather than being cut short, and only then does the body
/// count as sent (which starts the storage allowance).
pub(crate) struct StreamBody {
    inner: sync_wrapper::SyncWrapper<Inner>,
    len: Option<u64>,
    /// Bytes handed to the connection.
    sent: u64,
    /// The unsent rest of the current chunk.
    pending: Bytes,
    /// The source has ended.
    ended: bool,
    progress: Progress,
    /// The caller's `on_progress`, if any.
    upload: Option<RequestProgress>,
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

type Frame = Poll<Option<std::result::Result<http_body::Frame<Bytes>, SourceFailed>>>;

impl StreamBody {
    /// The request body, and where its source's error (if any) arrives.
    pub(crate) fn wrap(
        chunks: Source,
        len: Option<u64>,
        progress: Progress,
        upload: Option<RequestProgress>,
    ) -> (reqwest::Body, tokio::sync::oneshot::Receiver<Error>) {
        let (mut body, failed) = Self::new(chunks, len, progress);
        body.upload = upload;
        (reqwest::Body::wrap(body), failed)
    }

    fn new(
        chunks: Source,
        len: Option<u64>,
        progress: Progress,
    ) -> (Self, tokio::sync::oneshot::Receiver<Error>) {
        let (failure, failed) = tokio::sync::oneshot::channel();
        let body = Self {
            inner: sync_wrapper::SyncWrapper::new(Inner {
                chunks,
                failure: Some(failure),
            }),
            len,
            sent: 0,
            pending: Bytes::new(),
            ended: false,
            progress,
            upload: None,
        };
        (body, failed)
    }

    /// Hands `err` to the request and tells reqwest the body failed.
    fn fail(&mut self, err: Error) -> Frame {
        if let Some(failure) = self.inner.get_mut().failure.take() {
            let _ = failure.send(err);
        }
        Poll::Ready(Some(Err(SourceFailed)))
    }

    /// Reads the source's next chunk into `pending` (which is empty, or holds
    /// a known-length body's final bytes), or notes its end.
    fn poll_source(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        loop {
            match self.inner.get_mut().chunks.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => {}
                Poll::Ready(Some(Ok(chunk))) => {
                    let received = self.sent + (self.pending.len() + chunk.len()) as u64;
                    if let Some(len) = self.len
                        && received > len
                    {
                        return Poll::Ready(Err(changed_size(len)));
                    }
                    self.pending = chunk;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Err(err)),
                Poll::Ready(None) => {
                    self.ended = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// The error for a file that changed size between being measured and sent.
pub(crate) fn changed_size(len: u64) -> Error {
    Error::Body(Box::new(std::io::Error::other(format!(
        "the file changed size during the upload (expected {len} bytes)"
    ))))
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

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Frame {
        let this = self.get_mut();
        loop {
            if this.pending.is_empty() {
                if this.ended {
                    if let Some(len) = this.len
                        && this.sent != len
                    {
                        return this.fail(changed_size(len));
                    }
                    this.progress.sent(this.sent);
                    return Poll::Ready(None);
                }
                match this.poll_source(cx) {
                    Poll::Ready(Ok(())) => continue,
                    Poll::Ready(Err(err)) => return this.fail(err),
                    Poll::Pending => return Poll::Pending,
                }
            }
            let n = this.pending.len().min(FRAME);
            let last = this.len == Some(this.sent + n as u64);
            if last && !this.ended {
                // hyper will not poll again: confirm the end first.
                match this.poll_source(cx) {
                    Poll::Ready(Ok(())) => continue,
                    Poll::Ready(Err(err)) => return this.fail(err),
                    Poll::Pending => return Poll::Pending,
                }
            }
            let frame = this.pending.split_to(n);
            this.sent += n as u64;
            if let Some(upload) = &this.upload {
                upload.sent(n as u64);
            }
            if last {
                this.progress.sent(this.sent);
            } else {
                this.progress.touch();
            }
            return Poll::Ready(Some(Ok(http_body::Frame::data(frame))));
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.len
            .map(http_body::SizeHint::with_exact)
            .unwrap_or_default()
    }
}

/// Zero-copy [`PART_SIZE`] slices of an in-memory body.
pub(crate) fn slices(bytes: Bytes) -> Source {
    Box::pin(stream::unfold(bytes, |mut bytes| async move {
        if bytes.is_empty() {
            None
        } else {
            let len = bytes.len().min(PART_SIZE);
            Some((Ok(bytes.split_to(len)), bytes))
        }
    }))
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
    from_stream(ReaderStream::with_capacity(reader, READ_CHUNK))
}

/// Adapts a caller's stream (any chunk and error types) into a [`Source`].
pub(crate) fn from_stream<S, B, E>(stream: S) -> Source
where
    S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
    B: Into<Bytes>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    Box::pin(stream.map(|chunk| chunk.map(Into::into).map_err(|err| Error::Body(err.into()))))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn poll(body: &mut StreamBody) -> Frame {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        http_body::Body::poll_frame(Pin::new(body), &mut cx)
    }

    /// The size of a data frame; panics on anything else.
    fn frame_len(frame: Frame) -> usize {
        match frame {
            Poll::Ready(Some(Ok(frame))) => frame.into_data().unwrap().len(),
            other => panic!(
                "expected a data frame, got {:?}",
                other.map(|f| f.map(|r| r.is_ok()))
            ),
        }
    }

    fn source(chunks: Vec<Bytes>) -> Source {
        Box::pin(stream::iter(chunks.into_iter().map(Ok)))
    }

    // @lat: [[tests#vercel-blob#Bodies go out in small frames]]
    #[test]
    fn bodies_go_out_in_small_frames() {
        let chunk = Bytes::from(vec![0u8; 3 * FRAME + 8]);
        let (mut body, _) = StreamBody::new(source(vec![chunk]), None, Progress::new());
        let frames: Vec<usize> = (0..4).map(|_| frame_len(poll(&mut body))).collect();
        assert_eq!(frames, [FRAME, FRAME, FRAME, 8]);
        assert!(matches!(poll(&mut body), Poll::Ready(None)));
    }

    // @lat: [[tests#vercel-blob#Known lengths hold the last frame until the end]]
    #[test]
    fn known_lengths_hold_the_last_frame_until_the_end() {
        let exact = || Bytes::from(vec![0u8; 1024]);
        // The source has not said it ended: the final bytes wait.
        let waiting = Box::pin(stream::iter([Ok(exact())]).chain(stream::pending()));
        let (mut body, _) = StreamBody::new(waiting, Some(1024), Progress::new());
        assert!(poll(&mut body).is_pending());

        // It ended: the final frame goes, and hyper need not poll again.
        let (mut body, _) = StreamBody::new(source(vec![exact()]), Some(1024), Progress::new());
        assert_eq!(frame_len(poll(&mut body)), 1024);

        // It grew right at the declared length: the body fails instead of
        // stopping there.
        let grown = source(vec![exact(), Bytes::from_static(b"!")]);
        let (mut body, mut failed) = StreamBody::new(grown, Some(1024), Progress::new());
        assert!(matches!(
            poll(&mut body),
            Poll::Ready(Some(Err(SourceFailed)))
        ));
        let err = failed.try_recv().unwrap();
        assert!(err.to_string().contains("changed size"), "{err}");
    }

    /// A stream over a fixed list of items.
    fn items<T: Send + Unpin + 'static>(
        items: Vec<Result<T>>,
    ) -> impl Stream<Item = Result<T>> + Unpin {
        stream::iter(items)
    }

    async fn collect(mut source: Source) -> Vec<Bytes> {
        let mut out = Vec::new();
        while let Some(item) = source.next().await {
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
    async fn part_failure_is_observed_while_source_is_pending() {
        let source = stream::iter([Ok(1)]).chain(stream::pending());
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            drive_bounded(
                source,
                |_, _: i32| Box::pin(async { Err::<(), _>(Error::invalid_input("part failed")) }),
                8,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(Error::InvalidInput(_))));
    }

    #[tokio::test]
    async fn driver_preserves_part_limit_and_zero_concurrency_behavior() {
        let source = stream::iter((0..MAX_PARTS).map(Ok));
        let outputs = drive_bounded(
            source,
            |number, _: u32| Box::pin(async move { Ok(number) }),
            0,
        )
        .await
        .unwrap();
        assert_eq!(outputs.len(), MAX_PARTS as usize);
        assert_eq!(outputs.last(), Some(&MAX_PARTS));
        let too_many = stream::iter((0..=MAX_PARTS).map(Ok));
        assert!(matches!(
            drive_bounded(too_many, |_, _: u32| Box::pin(async { Ok(()) }), 8).await,
            Err(Error::InvalidInput(_))
        ));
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
