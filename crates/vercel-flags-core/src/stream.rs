//! `sync()`: the stream of datafile updates for long-running servers, with
//! polling once the stream gives up, plus report flushing. It runs only as
//! the future the application spawns; nothing here spawns tasks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::{HeaderName, HeaderValue, StatusCode};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};

use crate::Datafile;
use crate::client::Inner;
use crate::fetch::MAX_DATAFILE_BYTES;
use crate::report::{FlushReason, IDLE_FLUSH};

/// The server pings every 30 s; a connection silent this long is replaced.
pub(crate) const PING_TIMEOUT: Duration = Duration::from_secs(90);
/// Consecutive failed connections before falling back to polling.
const MAX_RETRIES: u32 = 15;
const BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// Polling interval once the stream has given up.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How often the driver checks for due reports and requested refreshes.
const TICK: Duration = Duration::from_secs(1);

const RETRY_ATTEMPT: HeaderName = HeaderName::from_static("x-retry-attempt");
const REVISION: HeaderName = HeaderName::from_static("x-revision");

/// State shared between reads and the `sync()` driver.
#[derive(Default)]
pub(crate) struct SyncState {
    /// A `sync()` future is running.
    pub(crate) running: AtomicBool,
    /// The stream is connected and delivering: reads serve the cache as is.
    pub(crate) live: AtomicBool,
    /// Set by `shutdown()`.
    pub(crate) stopped: AtomicBool,
    /// Wakes the driver: a refresh was requested, or shutdown.
    pub(crate) wake: Notify,
}

enum Ended {
    /// The connection closed or went silent; reconnect.
    Reconnect,
    /// `401`, or no credentials: give up for good.
    Unauthorized,
    /// `shutdown()` was called.
    Stopped,
}

/// Clears `running` and `live` when the driver ends or is dropped.
struct Running<'a>(&'a SyncState);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.live.store(false, Ordering::Relaxed);
        self.0.running.store(false, Ordering::Relaxed);
    }
}

impl Inner {
    // @lat: [[flags#Wire Protocol#Stream]]
    pub(crate) async fn run_sync(self: Arc<Self>) {
        if self.offline {
            return;
        }
        if self.sync.running.swap(true, Ordering::AcqRel) {
            tracing::warn!("Vercel Flags sync() is already running for this client");
            return;
        }
        let _running = Running(&self.sync);
        let mut retries = 0u32;
        while !self.sync.stopped.load(Ordering::Relaxed) {
            if retries > MAX_RETRIES {
                tracing::warn!("Vercel Flags stream gave up; polling every 30 s");
                self.poll().await;
                break;
            }
            let attempt_started = Instant::now();
            match self.stream_once(retries, &mut retries).await {
                Ended::Stopped => break,
                Ended::Unauthorized => {
                    self.unauthorized.store(true, Ordering::Relaxed);
                    tracing::warn!("Vercel Flags stream unauthorized (401); stopped");
                    break;
                }
                Ended::Reconnect => {
                    retries += 1;
                    // At least 1 s between attempts, plus the backoff.
                    let delay =
                        backoff(retries).max(BASE_DELAY.saturating_sub(attempt_started.elapsed()));
                    self.idle_for(delay).await;
                }
            }
        }
        self.send_reports(FlushReason::Shutdown).await;
    }

    /// One connection, read until it ends.
    async fn stream_once(&self, attempt: u32, retries: &mut u32) -> Ended {
        // Connecting (token and response headers) is bounded like any other
        // request; only the body is long-lived.
        let connected = timeout(self.timeout, self.connect(attempt)).await;
        let mut response = match connected {
            Ok(Ok(response)) => response,
            Ok(Err(ended)) => return ended,
            Err(_) => {
                tracing::debug!("stream connection timed out");
                self.cache.failed();
                return Ended::Reconnect;
            }
        };
        // Reports and refreshes run beside the reader so a slow ingest
        // cannot delay updates; both are polled by this future.
        let done = AtomicBool::new(false);
        let finished = Notify::new();
        let reader = async {
            let ended = self.read_stream(&mut response, retries).await;
            done.store(true, Ordering::Release);
            finished.notify_one();
            ended
        };
        let ticker = async {
            while !done.load(Ordering::Acquire) {
                self.tick().await;
                let _ = timeout(TICK, finished.notified()).await;
            }
        };
        // The ticker finishes its current send instead of being cancelled.
        futures_util::future::join(reader, ticker).await.0
    }

    /// Reads one connection until it ends. Resets `retries` once data arrives.
    async fn read_stream(&self, response: &mut reqwest::Response, retries: &mut u32) -> Ended {
        let mut buffer = Vec::new();
        // Bytes of `buffer` already searched for a newline.
        let mut scanned = 0;
        let mut last_message = Instant::now();
        loop {
            if self.sync.stopped.load(Ordering::Relaxed) {
                return Ended::Stopped;
            }
            // Checked on every turn: a trickle of bytes that never forms a
            // message must not keep a dead stream open.
            if last_message.elapsed() >= PING_TIMEOUT {
                tracing::debug!("stream ping timeout; reconnecting");
                self.sync.live.store(false, Ordering::Relaxed);
                return Ended::Reconnect;
            }
            match timeout(TICK, response.chunk()).await {
                Err(_) => {}
                Ok(Ok(Some(chunk))) => {
                    buffer.extend_from_slice(&chunk);
                    while let Some(offset) = buffer[scanned..].iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=scanned + offset).collect();
                        scanned = 0;
                        if self.handle_message(&line) {
                            last_message = Instant::now();
                            *retries = 0;
                        }
                    }
                    scanned = buffer.len();
                    if buffer.len() > MAX_DATAFILE_BYTES {
                        tracing::warn!("Vercel Flags stream message too large; reconnecting");
                        self.sync.live.store(false, Ordering::Relaxed);
                        self.cache.failed();
                        return Ended::Reconnect;
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    self.sync.live.store(false, Ordering::Relaxed);
                    self.cache.failed();
                    return Ended::Reconnect;
                }
            }
        }
    }

    /// Opens the stream: resolves the token and waits for response headers.
    async fn connect(&self, attempt: u32) -> Result<reqwest::Response, Ended> {
        let token = match self.auth.token(None).await {
            Ok(token) => token,
            Err(err) if err.is_missing_credentials() => return Err(Ended::Unauthorized),
            Err(err) => {
                tracing::debug!(error = %err, "stream token resolution failed");
                self.cache.failed();
                return Err(Ended::Reconnect);
            }
        };
        let mut headers = self.base_headers();
        headers.insert(RETRY_ATTEMPT, HeaderValue::from(attempt));
        if let Some(revision) = self.cache.current().and_then(|e| e.datafile.revision()) {
            headers.insert(REVISION, HeaderValue::from(revision));
        }
        let response = self
            .http
            .get(self.endpoint("/v1/stream"))
            .headers(headers)
            .bearer_auth(token.expose())
            // The body is long-lived: bounded by the ping watchdog instead.
            .timeout(Duration::from_secs(365 * 24 * 3600))
            .send()
            .await;
        match response {
            Ok(response) if response.status() == StatusCode::UNAUTHORIZED => {
                Err(Ended::Unauthorized)
            }
            Ok(response) if response.status().is_success() => Ok(response),
            Ok(response) => {
                tracing::debug!(status = %response.status(), "stream connection refused");
                self.cache.failed();
                Err(Ended::Reconnect)
            }
            Err(err) => {
                tracing::debug!(error = %err, "stream connection failed");
                self.cache.failed();
                Err(Ended::Reconnect)
            }
        }
    }

    /// Applies one NDJSON message; `true` if it proves the stream is alive.
    fn handle_message(&self, line: &[u8]) -> bool {
        let line = line.trim_ascii();
        if line.is_empty() {
            return false;
        }
        let Ok(mut message) = serde_json::from_slice::<Value>(line) else {
            tracing::warn!("skipping an unparsable Vercel Flags stream message");
            return false;
        };
        match message.get("type").and_then(Value::as_str) {
            Some("datafile") => match Datafile::from_value(message["data"].take()) {
                Ok(datafile) => {
                    self.cache.accept(datafile);
                    self.unauthorized.store(false, Ordering::Relaxed);
                    self.sync.live.store(true, Ordering::Relaxed);
                    true
                }
                Err(err) => {
                    tracing::warn!(error = %err, "skipping an invalid streamed datafile");
                    false
                }
            },
            // The cached revision is current: no datafile needed.
            Some("primed") => {
                let revision = message.get("revision").and_then(Value::as_u64);
                let cached = self.cache.current().and_then(|e| e.datafile.revision());
                if revision.is_some() && revision == cached {
                    self.cache.confirm();
                    self.sync.live.store(true, Ordering::Relaxed);
                }
                self.unauthorized.store(false, Ordering::Relaxed);
                true
            }
            Some("ping") if self.sync.live.load(Ordering::Relaxed) => {
                self.cache.confirm();
                true
            }
            _ => false,
        }
    }

    /// Polling after the stream gave up: fetch every 30 s until stopped or
    /// unauthorized.
    async fn poll(&self) {
        while !self.sync.stopped.load(Ordering::Relaxed) {
            if let Err(err) = self.refresh(None).await
                && (err.is_unauthorized() || err.is_missing_credentials())
            {
                tracing::warn!("Vercel Flags polling unauthorized; stopped");
                return;
            }
            self.idle_for(POLL_INTERVAL).await;
        }
    }

    /// Waits `duration`, doing periodic work, and returns early on shutdown.
    async fn idle_for(&self, duration: Duration) {
        let until = Instant::now() + duration;
        while Instant::now() < until && !self.sync.stopped.load(Ordering::Relaxed) {
            self.tick().await;
            let left = until.saturating_duration_since(Instant::now()).min(TICK);
            let _ = timeout(left, self.sync.wake.notified()).await;
        }
    }

    /// Periodic work while syncing: due report flushes and requested refreshes.
    async fn tick(&self) {
        if let Some(reason) = self.reports.due(IDLE_FLUSH) {
            self.send_reports(reason).await;
        }
        if !self.sync.live.load(Ordering::Relaxed)
            && self.cache.refresh_pending.swap(false, Ordering::Relaxed)
        {
            let _ = self.refresh(None).await;
        }
    }
}

/// Reconnect delay before retry `n` (1-based): immediately, then 1 s × 2ⁿ⁻²
/// capped at 60 s, plus up to 1 s of jitter.
fn backoff(n: u32) -> Duration {
    if n <= 1 {
        return Duration::ZERO;
    }
    let exp = BASE_DELAY
        .saturating_mul(2u32.saturating_pow(n - 2))
        .min(MAX_DELAY);
    exp + Duration::from_millis(fastrand::u64(..1000))
}

#[cfg(test)]
mod tests {
    use super::backoff;
    use std::time::Duration;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(1), Duration::ZERO);
        assert!(backoff(2) >= Duration::from_secs(1) && backoff(2) < Duration::from_secs(2));
        assert!(backoff(3) >= Duration::from_secs(2) && backoff(3) < Duration::from_secs(3));
        assert!(backoff(20) >= Duration::from_secs(60) && backoff(20) < Duration::from_secs(61));
    }
}
