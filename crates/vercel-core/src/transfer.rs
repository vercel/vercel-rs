//! Streamed request and response bodies bounded by inactivity.
//!
//! A total timeout would fail any upload or download that takes longer than
//! it, however steadily it progresses. Streamed transfers are instead bounded
//! by inactivity: the timeout restarts whenever bytes move. Errors are the
//! caller's own type, built from [`Stalled`] and [`SizeChanged`].
//!
//! Not a stable API: this is plumbing for the Vercel service crates, hidden
//! from the docs, and may change in any release without a semver bump.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// reqwest's total timeout can only be replaced, not removed (a pool may set
/// one); streamed transfers replace it with this and bound inactivity instead.
pub const NO_TOTAL_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// No bytes moved for the inactivity timeout it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no progress for {0:?}")]
pub struct Stalled(pub Duration);

/// A body of declared length yielded a different number of bytes, e.g. a
/// file that changed size between being measured and sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the file changed size during the upload (expected {expected} bytes)")]
pub struct SizeChanged {
    /// The declared length.
    pub expected: u64,
}

/// When a transfer last made progress, and how much longer than the timeout
/// the wait after it may take. Shared by the body that moves the bytes and the
/// watchdog that waits on them, through atomics (no lock).
#[derive(Clone, Debug)]
pub struct Activity {
    start: Instant,
    /// Bytes per second the service is assumed to process a whole body at,
    /// silently, before it answers; `0` for none.
    processing_rate: u64,
    state: Arc<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Milliseconds after `start`.
    last: AtomicU64,
    /// Milliseconds added to the timeout.
    allowance: AtomicU64,
}

impl Activity {
    /// Starts counting now.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            processing_rate: 0,
            state: Arc::default(),
        }
    }

    /// After a whole request body is sent, allows the wait for the response
    /// an extra second per `bytes_per_sec` sent, for services that process
    /// the body before answering.
    pub fn with_processing_rate(mut self, bytes_per_sec: u64) -> Self {
        self.processing_rate = bytes_per_sec;
        self
    }

    /// Records progress now. Any progress after the body was sent (the
    /// response arriving) ends the processing allowance.
    pub fn touch(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.state.last.store(elapsed, Ordering::Relaxed);
        self.state.allowance.store(0, Ordering::Relaxed);
    }

    /// Records that the whole `len`-byte request body was sent, starting the
    /// processing allowance.
    pub fn body_sent(&self, len: u64) {
        self.touch();
        if let Some(allowance) = len.saturating_mul(1000).checked_div(self.processing_rate) {
            self.state.allowance.store(allowance, Ordering::Relaxed);
        }
    }

    fn deadline(&self, idle: Duration) -> Instant {
        self.wake_at(idle, None)
    }

    /// When `watch` should next look at the deadline. While the processing
    /// allowance is active, a response can shorten the deadline without
    /// waking the timer; rechecking within `idle` catches that exactly in time.
    fn wake_at(&self, idle: Duration, now: Option<Instant>) -> Instant {
        let last = self.state.last.load(Ordering::Relaxed);
        let allowance = self.state.allowance.load(Ordering::Relaxed);
        let deadline = self.start + Duration::from_millis(last.saturating_add(allowance)) + idle;
        match now {
            Some(now) if allowance > 0 => deadline.min(now + idle),
            _ => deadline,
        }
    }
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

/// Runs `fut`, failing with [`Stalled`] once `idle` passes without
/// `activity` being touched.
pub async fn watch<T, E: From<Stalled>>(
    idle: Duration,
    activity: &Activity,
    fut: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let mut fut = std::pin::pin!(fut);
    loop {
        let wake = activity.wake_at(idle, Some(Instant::now()));
        if let Ok(result) = tokio::time::timeout_at(wake, &mut fut).await {
            return result;
        }
        // Progress may have moved the deadline later, or a response may have
        // ended the processing allowance and moved it earlier.
        if activity.deadline(idle) <= Instant::now() {
            return Err(Stalled(idle).into());
        }
    }
}

/// Runs `fut`, failing with [`Stalled`] after `timeout`.
pub async fn within<T, E: From<Stalled>>(
    timeout: Duration,
    fut: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::time::timeout(timeout, fut)
        .await
        .unwrap_or_else(|_| Err(Stalled(timeout).into()))
}

/// A stream that fails with [`Stalled`] when its source keeps a poll waiting
/// longer than `idle` for its next item. The timer runs only while waiting,
/// so time the consumer spends between polls never counts.
pub struct Stalls<S> {
    source: S,
    idle: Duration,
    waiting: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> Stalls<S> {
    /// Wraps `source`.
    pub fn new(source: S, idle: Duration) -> Self {
        Self {
            source,
            idle,
            waiting: None,
        }
    }
}

impl<S, T, E> Stream for Stalls<S>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    E: From<Stalled>,
{
    type Item = Result<T, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match Pin::new(&mut this.source).poll_next(cx) {
            Poll::Ready(item) => {
                this.waiting = None;
                Poll::Ready(item)
            }
            Poll::Pending => {
                let idle = this.idle;
                let waiting = this
                    .waiting
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
                if waiting.as_mut().poll(cx).is_ready() {
                    this.waiting = None;
                    return Poll::Ready(Some(Err(Stalled(idle).into())));
                }
                Poll::Pending
            }
        }
    }
}

impl<S> fmt::Debug for Stalls<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stalls")
            .field("idle", &self.idle)
            .finish_non_exhaustive()
    }
}

/// A boxed source of request body chunks.
pub type Source<E> = Pin<Box<dyn Stream<Item = Result<Bytes, E>> + Send>>;

/// The most bytes handed to the connection at once, so progress follows the
/// network rather than the size of the source's chunks.
pub const FRAME: usize = 64 * 1024;

/// A streaming request body. reqwest requires `Sync`; `SyncWrapper` provides
/// it by permitting only `&mut` access (which `poll_frame` has), so no lock is
/// needed. A known length becomes the `Content-Length`; otherwise the body is
/// sent chunked.
///
/// reqwest wraps body errors in its own transport error, which would turn a
/// source failure into a retryable transport error. So the original error
/// goes through a oneshot to the request (an atomic hand-off, no lock) and
/// reqwest only sees [`SourceFailed`].
///
/// Bytes go out in frames of at most [`FRAME`], each counting as
/// [`Activity`]. A body of known length must yield exactly that many bytes.
/// hyper stops polling such a body once the declared length is written, so
/// its final frame is held back until the source confirms its end: a file
/// that grew fails rather than being cut short, and only then does the body
/// count as sent (which starts the processing allowance).
pub struct RequestBody<E> {
    inner: sync_wrapper::SyncWrapper<Inner<E>>,
    len: Option<u64>,
    /// Bytes handed to the connection.
    sent: u64,
    /// The unsent rest of the current chunk.
    pending: Bytes,
    /// The source has ended.
    ended: bool,
    activity: Activity,
}

/// Called with each frame's size as it is handed to the connection.
pub type OnFrame = Box<dyn FnMut(u64) + Send>;

struct Inner<E> {
    chunks: Source<E>,
    failure: Option<oneshot::Sender<E>>,
    on_frame: Option<OnFrame>,
}

/// What reqwest sees when a request body's source fails; the real error is
/// delivered through the oneshot from [`RequestBody::wrap`].
#[derive(Debug, thiserror::Error)]
#[error("the request body's source failed")]
pub struct SourceFailed;

type Frame = Poll<Option<Result<http_body::Frame<Bytes>, SourceFailed>>>;

impl<E: From<SizeChanged> + Send + 'static> RequestBody<E> {
    /// The request body, and where its source's error (if any) arrives.
    /// `on_frame` sees each frame as it goes out.
    pub fn wrap(
        chunks: Source<E>,
        len: Option<u64>,
        activity: Activity,
        on_frame: Option<OnFrame>,
    ) -> (reqwest::Body, oneshot::Receiver<E>) {
        let (mut body, failed) = Self::new(chunks, len, activity);
        body.inner.get_mut().on_frame = on_frame;
        (reqwest::Body::wrap(body), failed)
    }

    fn new(
        chunks: Source<E>,
        len: Option<u64>,
        activity: Activity,
    ) -> (Self, oneshot::Receiver<E>) {
        let (failure, failed) = oneshot::channel();
        let body = Self {
            inner: sync_wrapper::SyncWrapper::new(Inner {
                chunks,
                failure: Some(failure),
                on_frame: None,
            }),
            len,
            sent: 0,
            pending: Bytes::new(),
            ended: false,
            activity,
        };
        (body, failed)
    }

    /// Hands `err` to the request and tells reqwest the body failed.
    fn fail(&mut self, err: E) -> Frame {
        if let Some(failure) = self.inner.get_mut().failure.take() {
            let _ = failure.send(err);
        }
        Poll::Ready(Some(Err(SourceFailed)))
    }

    /// Reads the source's next chunk into `pending` (which is empty, or holds
    /// a known-length body's final bytes), or notes its end.
    fn poll_source(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), E>> {
        loop {
            match self.inner.get_mut().chunks.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => {}
                Poll::Ready(Some(Ok(chunk))) => {
                    let received = self.sent + (self.pending.len() + chunk.len()) as u64;
                    if let Some(len) = self.len
                        && received > len
                    {
                        return Poll::Ready(Err(SizeChanged { expected: len }.into()));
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

impl<E: From<SizeChanged> + Send + 'static> http_body::Body for RequestBody<E> {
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
                        return this.fail(SizeChanged { expected: len }.into());
                    }
                    this.activity.body_sent(this.sent);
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
            if let Some(on_frame) = &mut this.inner.get_mut().on_frame {
                on_frame(n as u64);
            }
            if last {
                this.activity.body_sent(this.sent);
            } else {
                this.activity.touch();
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

impl<E> fmt::Debug for RequestBody<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestBody")
            .field("len", &self.len)
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

/// A response body as a [`Stream`] of non-empty data chunks, failing with
/// [`Stalled`] when the next chunk takes longer than `idle` to arrive.
#[must_use = "streams do nothing unless polled"]
pub struct ResponseStream<E> {
    body: reqwest::Body,
    idle: Duration,
    /// Armed while waiting for a chunk, so time the consumer spends between
    /// polls never counts.
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
    error: std::marker::PhantomData<fn() -> E>,
}

impl<E> ResponseStream<E> {
    /// Wraps `body`.
    pub fn new(body: reqwest::Body, idle: Duration) -> Self {
        Self {
            body,
            idle,
            stalled: None,
            error: std::marker::PhantomData,
        }
    }
}

impl<E: From<Stalled> + From<reqwest::Error>> Stream for ResponseStream<E> {
    type Item = Result<Bytes, E>;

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
                        return Poll::Ready(Some(Err(Stalled(idle).into())));
                    }
                    return Poll::Pending;
                }
            };
            this.stalled = None;
            // Skip trailers and empty frames.
            if let Ok(data) = frame.into_data()
                && !data.is_empty()
            {
                return Poll::Ready(Some(Ok(data)));
            }
        }
    }
}

impl<E> fmt::Debug for ResponseStream<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseStream")
            .field("idle", &self.idle)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{StreamExt, stream};

    use super::*;

    #[derive(Debug)]
    enum TestError {
        SizeChanged(SizeChanged),
    }

    impl From<SizeChanged> for TestError {
        fn from(err: SizeChanged) -> Self {
            Self::SizeChanged(err)
        }
    }

    fn poll(body: &mut RequestBody<TestError>) -> Frame {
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

    fn source(chunks: Vec<Bytes>) -> Source<TestError> {
        Box::pin(stream::iter(chunks.into_iter().map(Ok)))
    }

    // @lat: [[tests#vercel-core#Bodies go out in small frames]]
    #[test]
    fn bodies_go_out_in_small_frames() {
        let chunk = Bytes::from(vec![0u8; 3 * FRAME + 8]);
        let (mut body, _) = RequestBody::new(source(vec![chunk]), None, Activity::new());
        let frames: Vec<usize> = (0..4).map(|_| frame_len(poll(&mut body))).collect();
        assert_eq!(frames, [FRAME, FRAME, FRAME, 8]);
        assert!(matches!(poll(&mut body), Poll::Ready(None)));
    }

    // @lat: [[tests#vercel-core#Known lengths hold the last frame until the end]]
    #[test]
    fn known_lengths_hold_the_last_frame_until_the_end() {
        let exact = || Bytes::from(vec![0u8; 1024]);
        // The source has not said it ended: the final bytes wait.
        let waiting = Box::pin(stream::iter([Ok(exact())]).chain(stream::pending()));
        let (mut body, _) = RequestBody::new(waiting, Some(1024), Activity::new());
        assert!(poll(&mut body).is_pending());

        // It ended: the final frame goes, and hyper need not poll again.
        let (mut body, _) = RequestBody::new(source(vec![exact()]), Some(1024), Activity::new());
        assert_eq!(frame_len(poll(&mut body)), 1024);

        // It grew right at the declared length: the body fails instead of
        // stopping there.
        let grown = source(vec![exact(), Bytes::from_static(b"!")]);
        let (mut body, mut failed) = RequestBody::new(grown, Some(1024), Activity::new());
        assert!(matches!(
            poll(&mut body),
            Poll::Ready(Some(Err(SourceFailed)))
        ));
        let TestError::SizeChanged(err) = failed.try_recv().unwrap();
        assert_eq!(err.expected, 1024);
    }
}
