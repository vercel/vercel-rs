//! Inactivity timeouts for streamed transfers.
//!
//! A total timeout would fail any upload or download that takes longer than
//! it, however steadily it progresses. Streamed transfers are instead bounded
//! by inactivity: the timeout restarts whenever bytes move.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream;
use tokio::time::Instant;

use crate::upload::Source;
use crate::{Error, Result};

/// reqwest's total timeout can only be replaced, not removed (a pool may set
/// one); streamed transfers replace it with this and bound inactivity instead.
pub(crate) const NO_TOTAL_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// How fast the service is assumed to store an upload, at worst, before it
/// answers. It stores the whole body first, silently: measured at about
/// 31 ms per MiB (6 s for 192 MiB), so 1 s per 8 MiB leaves a 4x margin.
const STORE_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;

/// When a transfer last made progress, and how much longer than the timeout
/// the wait after it may take. Shared by the body that moves the bytes and the
/// watchdog that waits on them, through atomics (no lock).
#[derive(Clone, Debug)]
pub(crate) struct Progress {
    start: Instant,
    state: Arc<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Milliseconds after `start`.
    last: AtomicU64,
    /// Milliseconds added to the timeout.
    allowance: AtomicU64,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            start: Instant::now(),
            state: Arc::default(),
        }
    }

    /// Records progress now. Any progress after the body was sent (the
    /// response arriving) ends the storage allowance.
    pub(crate) fn touch(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.state.last.store(elapsed, Ordering::Relaxed);
        self.state.allowance.store(0, Ordering::Relaxed);
    }

    /// Records that the whole `len`-byte body was sent: the service now stores
    /// it before answering, which takes time proportional to its size.
    pub(crate) fn sent(&self, len: u64) {
        let allowance = len.saturating_mul(1000) / STORE_BYTES_PER_SEC;
        self.touch();
        self.state.allowance.store(allowance, Ordering::Relaxed);
    }

    fn deadline(&self, idle: Duration) -> Instant {
        self.wake_at(idle, None)
    }

    /// When `watch` should next look at the deadline. While the storage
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

/// Runs `fut`, failing with [`Error::Timeout`] once `idle` passes without
/// `progress` being touched.
pub(crate) async fn watch<T>(
    idle: Duration,
    progress: &Progress,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut fut = std::pin::pin!(fut);
    loop {
        let wake = progress.wake_at(idle, Some(Instant::now()));
        if let Ok(result) = tokio::time::timeout_at(wake, &mut fut).await {
            return result;
        }
        // Progress may have moved the deadline later, or a response may have
        // ended the storage allowance and moved it earlier.
        if progress.deadline(idle) <= Instant::now() {
            return Err(Error::Timeout(idle));
        }
    }
}

/// Runs `fut`, failing with [`Error::Timeout`] after `timeout`.
pub(crate) async fn within<T>(
    timeout: Duration,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(timeout, fut)
        .await
        .unwrap_or(Err(Error::Timeout(timeout)))
}

/// Fails `source` with [`Error::Timeout`] when it keeps a poll waiting longer
/// than `idle` for its next item. The timer runs only while waiting, so time
/// the consumer spends between polls never counts.
pub(crate) fn stalls(source: Source, idle: Duration) -> Source {
    struct Stalls {
        source: Source,
        idle: Duration,
        waiting: Option<Pin<Box<tokio::time::Sleep>>>,
    }

    impl Stream for Stalls {
        type Item = Result<Bytes>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            match this.source.as_mut().poll_next(cx) {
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
                        return Poll::Ready(Some(Err(Error::Timeout(idle))));
                    }
                    Poll::Pending
                }
            }
        }
    }

    Box::pin(Stalls {
        source,
        idle,
        waiting: None,
    })
}
