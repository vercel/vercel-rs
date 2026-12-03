//! Inactivity timeouts for streamed transfers, from
//! [`vercel_core::transfer`]: the timeout restarts whenever bytes move.

use std::time::Duration;

use vercel_core::transfer::{Activity, Stalls};
pub(crate) use vercel_core::transfer::{NO_TOTAL_TIMEOUT, within};

use crate::upload::Source;

/// How fast the service is assumed to store an upload, at worst, before it
/// answers. It stores the whole body first, silently: measured at about
/// 31 ms per MiB (6 s for 192 MiB), so 1 s per 8 MiB leaves a 4x margin.
const STORE_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;

/// Tracks an upload attempt, with the storage allowance once its body is sent.
pub(crate) fn activity() -> Activity {
    Activity::new().with_processing_rate(STORE_BYTES_PER_SEC)
}

/// Fails `source` with [`Error::Timeout`](crate::Error::Timeout) when it keeps
/// a poll waiting longer than `idle` for its next item.
pub(crate) fn stalls(source: Source, idle: Duration) -> Source {
    Box::pin(Stalls::new(source, idle))
}
