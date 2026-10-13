//! Upload progress: [`UploadProgress`] events and the counters behind them.
//!
//! One [`Tracker`] follows an upload across all of its requests (one, or one
//! per multipart part) through atomics, so parallel parts need no lock. Each
//! request counts its own bytes, so a retried request first takes back what
//! its failed attempt had counted.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// How much of an upload has been handed to the connection.
///
/// Reported to an `on_progress` callback: once at the start, after each
/// 64 KiB sent, and once more when the service has stored the blob. Until
/// then, an event that would read 100% is held back, as in `@vercel/blob`.
/// A retried request (or multipart part) is counted again from its start,
/// so `loaded` can briefly go back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UploadProgress {
    /// Bytes sent so far.
    pub loaded: u64,
    /// The upload's size, if known: `None` for a stream until it has ended
    /// (the last event always has it).
    pub total: Option<u64>,
}

impl UploadProgress {
    /// `loaded` as a percentage of `total` (0 to 100), if the size is known.
    pub fn percentage(&self) -> Option<f64> {
        self.total.map(|total| {
            if total == 0 {
                100.0
            } else {
                self.loaded as f64 * 100.0 / total as f64
            }
        })
    }
}

/// A progress callback, as stored by the upload builders.
#[derive(Clone)]
pub(crate) struct OnProgress(Arc<dyn Fn(UploadProgress) + Send + Sync>);

impl OnProgress {
    pub(crate) fn new(f: impl Fn(UploadProgress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Starts tracking an upload of `total` bytes (if known).
    pub(crate) fn start(&self, total: Option<u64>) -> Arc<Tracker> {
        let tracker = Arc::new(Tracker {
            callback: self.0.clone(),
            total,
            loaded: AtomicU64::new(0),
        });
        tracker.report(0);
        tracker
    }
}

impl fmt::Debug for OnProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnProgress(..)")
    }
}

/// One upload's progress, shared by its requests.
pub(crate) struct Tracker {
    callback: Arc<dyn Fn(UploadProgress) + Send + Sync>,
    total: Option<u64>,
    loaded: AtomicU64,
}

impl Tracker {
    /// A counter for one request (the whole body, or one part).
    pub(crate) fn request(self: &Arc<Self>) -> RequestProgress {
        RequestProgress {
            tracker: Arc::clone(self),
            sent: Arc::default(),
        }
    }

    /// Reports the finished upload: everything sent, size known.
    pub(crate) fn finish(&self) {
        let loaded = self.loaded.load(Ordering::Relaxed);
        let total = self.total.unwrap_or(loaded);
        (self.callback)(UploadProgress {
            loaded: total,
            total: Some(total),
        });
    }

    fn report(&self, loaded: u64) {
        (self.callback)(UploadProgress {
            loaded,
            total: self.total,
        });
    }
}

/// Counts one request's bytes into its upload's [`Tracker`].
#[derive(Clone)]
pub(crate) struct RequestProgress {
    tracker: Arc<Tracker>,
    /// Bytes this request's current attempt has counted.
    sent: Arc<AtomicU64>,
}

impl RequestProgress {
    /// Starts an attempt: takes back what a failed earlier one counted.
    pub(crate) fn restart(&self) {
        let earlier = self.sent.swap(0, Ordering::Relaxed);
        self.tracker.loaded.fetch_sub(earlier, Ordering::Relaxed);
    }

    /// Counts `n` more bytes handed to the connection.
    pub(crate) fn sent(&self, n: u64) {
        self.sent.fetch_add(n, Ordering::Relaxed);
        let loaded = self.tracker.loaded.fetch_add(n, Ordering::Relaxed) + n;
        // 100% waits for the service's answer (`Tracker::finish`).
        if self.tracker.total.is_some_and(|total| loaded >= total) {
            return;
        }
        self.tracker.report(loaded);
    }
}

impl fmt::Debug for RequestProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestProgress").finish_non_exhaustive()
    }
}
