//! Retries with capped exponential backoff and jitter.
//!
//! [`RetryPolicy::run`] drives the retry loop (implemented with `backon`, which
//! stays out of the public API). Services supply only what no generic crate can
//! know: a classifier that decides, per failure, whether to stop, retry with
//! backoff, or retry after a server-provided delay.
//!
//! reqwest's own built-in retries of low-level protocol rejections (e.g. a
//! refused HTTP/2 stream) remain enabled underneath.

use std::future::Future;
use std::time::Duration;

use backon::{ExponentialBuilder, Retryable};
use http::HeaderMap;

/// Controls automatic retries.
///
/// Retry `n` (0-based) waits `backoff_base * 2^n`, capped at `backoff_max`
/// (a base above the cap is clamped to it),
/// plus random jitter of 0–100% of that delay (so a single wait is at most
/// `2 * backoff_max`, after timer rounding). Jitter spreads out retries from
/// many clients.
///
/// Fields are readable; construct with [`RetryPolicy::new`] /
/// [`RetryPolicy::none`] and adjust with the `with_*` setters, so new fields can
/// be added without breaking callers.
///
/// ```
/// use std::time::Duration;
/// use vercel_core::RetryPolicy;
///
/// let policy = RetryPolicy::new(5)
///     .with_backoff(Duration::from_millis(50), Duration::from_secs(1));
/// assert_eq!(policy.max_retries, 5);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RetryPolicy {
    /// Maximum number of retries after the first attempt. `0` disables retries.
    pub max_retries: u32,
    /// Delay before the first retry; doubles on each subsequent retry.
    pub backoff_base: Duration,
    /// Cap on the exponential delay, before jitter is added.
    pub backoff_max: Duration,
}

/// What to do after a failed attempt. Returned by the classifier passed to
/// [`RetryPolicy::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RetryDecision {
    /// Not retryable: return the error now.
    Stop,
    /// Retry after the policy's backoff delay.
    Retry,
    /// Retry after this server-provided delay (e.g. `Retry-After`), capped at
    /// [`RetryPolicy::MAX_RETRY_AFTER`].
    RetryAfter(Duration),
}

impl Default for RetryPolicy {
    /// Two retries, 100 ms base, 2 s cap.
    fn default() -> Self {
        Self::new(2)
    }
}

impl RetryPolicy {
    /// Upper bound applied to server-provided retry delays.
    pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

    /// A policy with `max_retries` retries and the default backoff
    /// (100 ms base, 2 s cap), matching Vercel's other SDKs.
    pub const fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            backoff_base: Duration::from_millis(100),
            backoff_max: Duration::from_secs(2),
        }
    }

    /// A policy that never retries.
    pub const fn none() -> Self {
        Self::new(0)
    }

    /// Sets the maximum number of retries.
    #[must_use]
    pub const fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Sets the backoff base delay and the cap on the exponential delay.
    #[must_use]
    pub const fn with_backoff(mut self, base: Duration, max: Duration) -> Self {
        self.backoff_base = base;
        self.backoff_max = max;
        self
    }

    /// Runs `operation` until it succeeds, `classify` returns
    /// [`RetryDecision::Stop`], or the retries are exhausted; returns the last
    /// error in the latter cases.
    ///
    /// `operation` receives the 0-based attempt number (useful for headers such
    /// as an attempt counter) and must rebuild the request each time, so
    /// credentials and bodies are fresh per attempt.
    ///
    /// ```
    /// # async fn run() {
    /// use vercel_core::retry::{RetryDecision, RetryPolicy};
    ///
    /// let result: Result<u32, &str> = RetryPolicy::new(3)
    ///     .run(
    ///         |attempt| async move { if attempt < 2 { Err("busy") } else { Ok(attempt) } },
    ///         |_err| RetryDecision::Retry,
    ///     )
    ///     .await;
    /// assert_eq!(result, Ok(2));
    /// # }
    /// ```
    pub fn run<T, E, Op, Fut, Classify>(
        &self,
        mut operation: Op,
        mut classify: Classify,
    ) -> impl Future<Output = Result<T, E>> + use<T, E, Op, Fut, Classify>
    where
        Op: FnMut(u32) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        Classify: FnMut(&E) -> RetryDecision,
    {
        // Snapshot the configuration so the returned future owns everything it
        // uses and never borrows `self`: with `'static` callbacks it can be
        // passed straight to `tokio::spawn`.
        let backoff = self.backoff();
        async move {
            let mut attempt = 0u32;
            let attempt_fn = || {
                let current = attempt;
                attempt = attempt.saturating_add(1);
                operation(current)
            };
            attempt_fn
                .retry(backoff)
                .sleep(tokio::time::sleep)
                .adjust(|err, next| {
                    // `next` is `None` once retries are exhausted: always stop then.
                    let next = next?;
                    match classify(err) {
                        RetryDecision::Stop => None,
                        RetryDecision::Retry => Some(next),
                        RetryDecision::RetryAfter(delay) => Some(delay.min(Self::MAX_RETRY_AFTER)),
                    }
                })
                .notify(|_, delay| tracing::debug!(?delay, "retrying after a transient failure"))
                .await
        }
    }

    fn backoff(&self) -> ExponentialBuilder {
        // backon applies `max_delay` only from the second retry on, so clamp the
        // base here. Done at use time so it also covers direct field writes.
        let max = self.backoff_max;
        let base = self.backoff_base.min(max);
        ExponentialBuilder::new()
            .with_min_delay(base)
            .with_max_delay(max)
            .with_factor(2.0)
            .with_max_times(usize::try_from(self.max_retries).unwrap_or(usize::MAX))
            .with_jitter()
    }
}

/// Parses a `Retry-After` header given in seconds.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// `true` for transport failures worth retrying: connect errors, timeouts,
/// interrupted requests, and response bodies cut off mid-read. Not for e.g.
/// invalid URLs or malformed data.
///
/// reqwest reports a connection lost while reading a response body
/// (`bytes()`, `chunk()`, `bytes_stream()`) as a *decode* error wrapping the
/// transport failure. Those count as transient; decode errors caused by the
/// data itself (invalid JSON, corrupt compression) do not.
// @lat: [[tests#vercel-core#Interrupted response bodies are transient]]
pub fn is_transient(err: &reqwest::Error) -> bool {
    err.is_connect()
        || err.is_timeout()
        || err.is_request()
        || err.is_body()
        || (err.is_decode() && has_transport_cause(err))
}

/// Walks the source chain for the *root cause* of a body read failure: an I/O
/// error meaning the connection was lost, or a nested reqwest timeout/connect
/// error. Wrapper errors (reqwest "body" errors wrap every body failure,
/// including corrupt data) are skipped rather than trusted.
fn has_transport_cause(err: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let transport = match (
            cause.downcast_ref::<std::io::Error>(),
            cause.downcast_ref::<reqwest::Error>(),
        ) {
            (Some(io), _) => is_connection_loss(io.kind()),
            (None, Some(inner)) => inner.is_timeout() || inner.is_connect(),
            (None, None) => false,
        };
        if transport {
            return true;
        }
        source = cause.source();
    }
    false
}

fn is_connection_loss(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionReset, Interrupted, NotConnected, TimedOut,
        UnexpectedEof,
    };
    matches!(
        kind,
        UnexpectedEof
            | ConnectionReset
            | ConnectionAborted
            | BrokenPipe
            | NotConnected
            | TimedOut
            | Interrupted
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::time::Instant;

    use super::*;

    /// Runs `policy` against an operation that fails `failures` times, with a
    /// fixed decision; returns the result and the paused-clock instant of each
    /// attempt.
    async fn drive(
        policy: &RetryPolicy,
        failures: u32,
        decision: RetryDecision,
    ) -> (Result<u32, u32>, Vec<Instant>) {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&attempts);
        let result = policy
            .run(
                move |attempt| {
                    log.lock().unwrap().push(Instant::now());
                    async move {
                        if attempt < failures {
                            Err(attempt)
                        } else {
                            Ok(attempt)
                        }
                    }
                },
                |_| decision,
            )
            .await;
        let attempts = attempts.lock().unwrap().clone();
        (result, attempts)
    }

    fn gaps(attempts: &[Instant]) -> Vec<Duration> {
        attempts.windows(2).map(|w| w[1] - w[0]).collect()
    }

    /// A jittered wait lies in `[base, 2 * base]`. The upper bound is inclusive:
    /// tokio's timer rounds sleeps up to whole milliseconds, and backon computes
    /// jitter in `f32`, so a wait can land exactly on `2 * base`.
    fn assert_jittered(gap: Duration, base: Duration) {
        assert!(
            gap >= base && gap <= base * 2,
            "wait {gap:?} outside [{base:?}, {:?}]",
            base * 2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_until_success() {
        let (result, attempts) = drive(&RetryPolicy::new(5), 2, RetryDecision::Retry).await;
        assert_eq!(result, Ok(2), "operation sees attempt numbers 0, 1, 2");
        assert_eq!(attempts.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_after_max_retries_with_last_error() {
        let (result, attempts) = drive(&RetryPolicy::new(3), u32::MAX, RetryDecision::Retry).await;
        assert_eq!(result, Err(3));
        assert_eq!(attempts.len(), 4, "first attempt + 3 retries");

        let (result, attempts) = drive(&RetryPolicy::none(), u32::MAX, RetryDecision::Retry).await;
        assert_eq!(result, Err(0));
        assert_eq!(attempts.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_decision_is_not_retried() {
        let (result, attempts) = drive(&RetryPolicy::new(5), u32::MAX, RetryDecision::Stop).await;
        assert_eq!(result, Err(0));
        assert_eq!(attempts.len(), 1);
    }

    // @lat: [[tests#vercel-core#Retries with capped exponential backoff]]
    #[tokio::test(start_paused = true)]
    async fn backoff_is_exponential_capped_and_jittered() {
        let policy = RetryPolicy::new(5)
            .with_backoff(Duration::from_millis(100), Duration::from_millis(400));
        let (_, attempts) = drive(&policy, u32::MAX, RetryDecision::Retry).await;
        let gaps = gaps(&attempts);
        let bases = [100, 200, 400, 400, 400].map(Duration::from_millis);
        assert_eq!(gaps.len(), bases.len());
        for (gap, base) in gaps.into_iter().zip(bases) {
            assert_jittered(gap, base);
        }
    }

    // @lat: [[tests#vercel-core#Honours server retry delays]]
    #[tokio::test(start_paused = true)]
    async fn retry_after_overrides_backoff_and_is_capped() {
        let policy = RetryPolicy::new(1);
        let (result, attempts) = drive(
            &policy,
            1,
            RetryDecision::RetryAfter(Duration::from_secs(7)),
        )
        .await;
        assert_eq!(result, Ok(1));
        assert_eq!(gaps(&attempts), [Duration::from_secs(7)]);

        let (_, attempts) = drive(
            &policy,
            1,
            RetryDecision::RetryAfter(Duration::from_secs(3600)),
        )
        .await;
        assert_eq!(gaps(&attempts), [RetryPolicy::MAX_RETRY_AFTER]);

        // A server delay never extends the retry budget.
        let (result, attempts) = drive(
            &policy,
            u32::MAX,
            RetryDecision::RetryAfter(Duration::from_secs(1)),
        )
        .await;
        assert_eq!(result, Err(1));
        assert_eq!(attempts.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn base_above_cap_is_clamped() {
        let capped = Duration::from_millis(10);
        let mut policy = RetryPolicy::new(1).with_backoff(Duration::from_secs(1), capped);
        let (_, attempts) = drive(&policy, u32::MAX, RetryDecision::Retry).await;
        assert_jittered(gaps(&attempts)[0], capped);

        // Direct field writes are clamped too.
        policy.backoff_base = Duration::from_secs(5);
        let (_, attempts) = drive(&policy, u32::MAX, RetryDecision::Retry).await;
        assert_jittered(gaps(&attempts)[0], capped);
    }

    // @lat: [[tests#vercel-core#Retry futures are Send and 'static]]
    #[tokio::test]
    async fn run_future_is_send_and_static() {
        // SDK futures must be `Send + 'static` so they work in axum handlers
        // and `tokio::spawn`, even after the policy itself is dropped.
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        let future = {
            let policy = RetryPolicy::default();
            policy.run(|_| async { Ok::<u8, ()>(7) }, |_| RetryDecision::Retry)
        };
        assert_send_static(&future);
        assert_eq!(tokio::spawn(future).await.unwrap(), Ok(7));
    }

    /// A response body that fails with `error` on the first read.
    struct FailingBody(Option<std::io::Error>);

    impl http_body::Body for FailingBody {
        type Data = bytes::Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<bytes::Bytes>, Self::Error>>> {
            std::task::Poll::Ready(self.get_mut().0.take().map(Err))
        }
    }

    async fn body_read_error(error: std::io::Error) -> reqwest::Error {
        let body = reqwest::Body::wrap(FailingBody(Some(error)));
        let response = reqwest::Response::from(http::Response::new(body));
        response.bytes().await.unwrap_err()
    }

    #[tokio::test]
    async fn classifies_body_read_failures_by_cause() {
        use std::io::{Error, ErrorKind};

        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::TimedOut,
        ] {
            let err = body_read_error(Error::new(kind, "lost")).await;
            assert!(err.is_decode(), "reqwest wraps body read errors as decode");
            assert!(is_transient(&err), "{kind:?} must be transient");
        }

        // Data problems (e.g. corrupt compression surfaces as InvalidData) are
        // not fixed by retrying.
        for kind in [ErrorKind::InvalidData, ErrorKind::Other] {
            let err = body_read_error(Error::new(kind, "corrupt")).await;
            assert!(err.is_decode());
            assert!(!is_transient(&err), "{kind:?} must not be transient");
        }
    }

    #[tokio::test]
    async fn truncated_responses_are_transient_on_real_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Promises 100 bytes, sends 10, then closes the connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n0123456789")
                    .await;
            }
        });
        let url = format!("http://{addr}/");

        // With the SDK pool (body wrapped by the request timeout) and without
        // any timeout (the error chain differs).
        let clients = [
            crate::http::build_client().unwrap(),
            crate::tls::configure(reqwest::Client::builder(), &crate::TlsConfig::default())
                .unwrap()
                .build()
                .unwrap(),
        ];
        for client in clients {
            let err = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap_err();
            assert!(is_transient(&err), "bytes(): {err:?}");

            let mut response = client.get(&url).send().await.unwrap();
            let err = loop {
                match response.chunk().await {
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("truncated body ended without an error"),
                    Err(err) => break err,
                }
            };
            assert!(is_transient(&err), "chunk(): {err:?}");
        }
    }

    #[tokio::test]
    async fn body_stalled_until_timeout_is_transient() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Sends headers and part of the body, then goes silent.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n0123456789")
                .await;
            while socket.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        let client = crate::http::builder()
            .unwrap()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let response = client.get(format!("http://{addr}/")).send().await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), response.bytes())
            .await
            .expect("body read hung")
            .unwrap_err();
        assert!(is_transient(&err), "{err:?}");
    }

    #[test]
    fn parses_retry_after_seconds() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(http::header::RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(3)));
        headers.insert(http::header::RETRY_AFTER, "soon".parse().unwrap());
        assert_eq!(retry_after(&headers), None);
    }
}
