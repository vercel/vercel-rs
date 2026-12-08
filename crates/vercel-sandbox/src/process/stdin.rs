//! [`ChildStdin`]: a command's standard input, written with requests that
//! carry the offset the API has confirmed, so a resent write is never
//! applied twice.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::Map;
use tokio::io::AsyncWrite;
use vercel_core::retry::RetryDecision;

use super::command_call;
use crate::request::Retries;
use crate::{Error, Result, SandboxClient};

/// Bytes per request: as base64 in JSON, this stays under the API's 1 MB
/// body limit.
const CHUNK: usize = 512 * 1024;

/// Timeouts in a row that report no new bytes written before a write fails.
const MAX_STALLED_TIMEOUTS: u32 = 2;

/// The `400` code for a command without stdin, or no longer reading it.
const UNAVAILABLE: &str = "command_stdin_unavailable";

const NOT_READING: &str = "the command is no longer reading stdin";

/// Whether a command has stdin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attach {
    /// It was started without.
    No,
    /// It was started with it, here.
    Yes,
    /// It was found by id: a request will tell.
    Unknown,
}

// @lat: [[sandbox#Rust Design#Process API#Stdin]]
/// The stdin of one command, shared by its [`ChildStdin`] and its
/// [`Child`](crate::Child), which closes it once the writer is dropped.
pub(super) struct Stdin {
    client: SandboxClient,
    session: String,
    id: String,
    /// Held for the length of each operation, so they never overlap.
    inner: tokio::sync::Mutex<Inner>,
    /// Set when the [`ChildStdin`] is dropped.
    abandoned: AtomicBool,
}

struct Inner {
    state: State,
    /// `wait()` closes it if dropped: started here with stdin, or written to.
    ours: bool,
}

/// What this handle knows about the command's stdin.
enum State {
    /// Found by id; no request has shown it has stdin, so
    /// `command_stdin_unavailable` means "never had any", not a broken pipe.
    Unverified,
    /// Has stdin. `offset` is what the API last confirmed, `None` until
    /// probed.
    Open { offset: Option<u64> },
    /// A write may have partly applied, or was cancelled mid-request: writes
    /// are refused, but `close` can still probe and close.
    Poisoned { reason: String },
    /// The command exited or stopped reading; nothing left to close.
    Broken,
    /// Closed by `shutdown` or `wait`.
    Closed,
}

/// A request that failed, and whether it may have been applied.
struct Failure {
    error: Error,
    maybe_applied: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StdinResponse {
    bytes_written: Option<u64>,
}

fn broken_pipe(message: impl Into<std::borrow::Cow<'static, str>>) -> Error {
    Error::BrokenPipe {
        message: message.into(),
        source: None,
    }
}

fn is_unavailable(err: &Error) -> bool {
    err.status() == Some(StatusCode::BAD_REQUEST) && err.code() == Some(UNAVAILABLE)
}

/// The command exited or stopped reading, as when a pipe's reader closes,
/// or its session stopped with it.
fn is_not_accepted(err: &Error) -> bool {
    err.status() == Some(StatusCode::NOT_FOUND) || is_unavailable(err) || err.is_session_gone()
}

/// `error.bytesWritten` of a `504`: how far a slow reader got.
fn bytes_written(err: &Error) -> Option<u64> {
    err.api_error()?
        .body
        .as_ref()?
        .get("error")?
        .get("bytesWritten")?
        .as_u64()
}

impl Stdin {
    pub(super) fn new(client: SandboxClient, session: String, id: String, attached: bool) -> Self {
        Self {
            client,
            session,
            id,
            inner: tokio::sync::Mutex::new(Inner {
                state: match attached {
                    true => State::Open { offset: None },
                    false => State::Unverified,
                },
                ours: attached,
            }),
            abandoned: AtomicBool::new(false),
        }
    }

    async fn write(self: Arc<Self>, data: Bytes) -> Result<()> {
        let mut inner = self.inner.lock().await;
        match &inner.state {
            State::Unverified | State::Open { .. } => {}
            State::Poisoned { reason, .. } => {
                return Err(broken_pipe(format!(
                    "stdin is in an unknown state after a write failed: {reason}"
                )));
            }
            State::Broken => return Err(broken_pipe(NOT_READING)),
            State::Closed => return Err(broken_pipe("stdin is closed")),
        }
        if data.is_empty() {
            return Ok(());
        }
        inner.ours = true;
        let state = &mut inner.state;
        let offset = self.resolve_offset(state).await?;
        *state = State::Poisoned {
            reason: "a write was cancelled before its outcome was known".into(),
        };
        match self.request(Some(&data), Some(offset), false).await {
            Ok(written) => {
                *state = State::Open {
                    offset: Some(written.unwrap_or(offset + data.len() as u64)),
                };
                Ok(())
            }
            Err(failure) if is_not_accepted(&failure.error) => Err(state.break_with(failure.error)),
            Err(Failure {
                error,
                maybe_applied,
            }) => {
                let rejected = error.status().is_some_and(|s| s.is_client_error());
                *state = match rejected && !maybe_applied {
                    true => State::Open {
                        offset: Some(offset),
                    },
                    false => State::Poisoned {
                        reason: error.to_string(),
                    },
                };
                Err(error)
            }
        }
    }

    /// Closes stdin: the command reads end of file after what was written.
    /// A command that exited, or never had stdin, has nothing to close.
    async fn close(self: Arc<Self>) -> Result<()> {
        let state = &mut self.inner.lock().await.state;
        if matches!(state, State::Closed | State::Broken) {
            *state = State::Closed;
            return Ok(());
        }
        let offset = match self.resolve_offset(state).await {
            Ok(offset) => Some(offset),
            Err(err) if err.is_broken_pipe() || is_unavailable(&err) => None,
            Err(err) => return Err(err),
        };
        if let Some(offset) = offset {
            match self.request(None, Some(offset), true).await {
                Ok(_) => {}
                Err(failure) if is_not_accepted(&failure.error) => {}
                Err(failure) => return Err(failure.error),
            }
        }
        *state = State::Closed;
        Ok(())
    }

    /// Closes stdin if its [`ChildStdin`] was dropped without closing it, as
    /// dropping a pipe's end closes it. A command found by id is left alone
    /// unless it was written to.
    pub(super) async fn close_abandoned(self: Arc<Self>) -> Result<()> {
        if !self.abandoned.load(Ordering::Acquire) {
            return Ok(());
        }
        {
            let inner = self.inner.lock().await;
            if matches!(inner.state, State::Closed) || !inner.ours {
                return Ok(());
            }
        }
        self.close().await
    }

    /// The confirmed offset, probed for if unknown, as it always is once
    /// poisoned. Not called once broken or closed.
    async fn resolve_offset(&self, state: &mut State) -> Result<u64> {
        if let State::Open {
            offset: Some(offset),
        } = *state
        {
            return Ok(offset);
        }
        match self.request(None, None, false).await {
            Ok(written) => {
                if !matches!(state, State::Poisoned { .. }) {
                    *state = State::Open { offset: written };
                }
                written.ok_or_else(|| {
                    Error::unexpected("the stdin offset probe did not report the bytes written")
                })
            }
            Err(failure)
                if matches!(state, State::Unverified) && is_unavailable(&failure.error) =>
            {
                Err(failure.error)
            }
            Err(failure) if is_not_accepted(&failure.error) => Err(state.break_with(failure.error)),
            Err(failure) => Err(failure.error),
        }
    }

    // @lat: [[sandbox#Wire Protocol#Stdin]]
    /// Sends one stdin request, resending it while that is safe: the offset
    /// makes the API skip what an earlier attempt delivered. Transport
    /// errors, `429`, `502` and `503` follow the client's retry policy. A
    /// `504` that reports more bytes written is progress, not a failure: it
    /// is resent at once, whatever the policy, and counts start afresh. Two
    /// in a row that report none fail the request.
    async fn request(
        &self,
        data: Option<&Bytes>,
        offset: Option<u64>,
        close: bool,
    ) -> Result<Option<u64>, Failure> {
        let mut body = Map::new();
        if let Some(data) = data {
            body.insert("data".into(), STANDARD.encode(data).into());
        }
        if let Some(offset) = offset {
            body.insert("offset".into(), offset.into());
        }
        if close {
            body.insert("close".into(), true.into());
        }
        let policy = &self.client.inner.retry;
        let backoff = |n: u32| {
            policy
                .backoff_base
                .saturating_mul(2u32.saturating_pow(n))
                .min(policy.backoff_max)
        };
        let (mut failures, mut stalled) = (0, 0);
        let mut maybe_applied = false;
        let mut last_written = offset.unwrap_or_default();
        loop {
            let call = command_call(Method::POST, &self.session, &[self.id.as_str(), "stdin"])
                .map_err(|error| Failure {
                    error,
                    maybe_applied,
                })?
                .body(body.clone())
                .retries(Retries::Never);
            let (error, decision) = match self.client.call_once::<StdinResponse>(call).await {
                Ok(response) => return Ok(response.bytes_written),
                Err(failed) => failed,
            };
            let status = error.status().map(|s| s.as_u16());
            if status != Some(504) {
                stalled = 0;
            }
            let delay = match (&error, status) {
                (Error::Http(err), _) => {
                    maybe_applied |= !err.is_connect();
                    (decision != RetryDecision::Stop).then(|| backoff(failures))
                }
                (_, Some(404)) if maybe_applied && close && data.is_none() => {
                    // The command exited after a close whose response was lost.
                    return Ok(None);
                }
                (_, Some(429)) => match decision {
                    RetryDecision::RetryAfter(delay) => Some(delay),
                    RetryDecision::Retry => Some(backoff(failures)),
                    _ => None,
                },
                (_, Some(502 | 503)) => {
                    maybe_applied = true;
                    Some(backoff(failures))
                }
                (_, Some(504)) => {
                    maybe_applied = true;
                    match bytes_written(&error) {
                        Some(written) if written > last_written => {
                            last_written = written;
                            (failures, stalled) = (0, 0);
                            continue;
                        }
                        _ => {
                            stalled += 1;
                            (stalled < MAX_STALLED_TIMEOUTS).then_some(Duration::ZERO)
                        }
                    }
                }
                _ => None,
            };
            match delay {
                Some(delay) if failures < policy.max_retries => {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    failures += 1;
                }
                _ => {
                    return Err(Failure {
                        error,
                        maybe_applied,
                    });
                }
            }
        }
    }
}

impl State {
    /// Records that the command takes no more input, as `error` showed.
    fn break_with(&mut self, error: Error) -> Error {
        *self = State::Broken;
        Error::BrokenPipe {
            message: NOT_READING.into(),
            source: Some(Box::new(error)),
        }
    }
}

/// The standard input of a command, from
/// [`Child::stdin`](crate::Child::stdin); shaped like
/// [`tokio::process::ChildStdin`].
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> Result<(), Box<dyn std::error::Error>> {
/// use tokio::io::AsyncWriteExt;
/// use vercel_sandbox::Stdio;
///
/// let mut child = sandbox
///     .command("sort")
///     .stdin(Stdio::piped())
///     .spawn()
///     .await?;
/// let mut stdin = child.stdin.take().expect("stdin is piped");
/// stdin.write_all(b"pear\napple\n").await?;
/// stdin.shutdown().await?;
/// let output = child.wait_with_output().await?;
/// assert_eq!(output.stdout, b"apple\npear\n");
/// # Ok(()) }
/// ```
///
/// Write to it through tokio's `AsyncWrite`, and close it with
/// `shutdown`, after which the command reads end of file. Each write is a
/// request of up to 512 KiB that returns once the API has passed the bytes
/// to the command, so, as with a pipe, nothing needs flushing; wrap it in a
/// [`tokio::io::BufWriter`] to send many small writes as fewer requests.
/// A write that is cancelled may still be delivered; if it fails, the next
/// write, `flush` or `shutdown` returns its error.
///
/// # Closing differs from tokio
///
/// Here `shutdown` closes stdin, and the command reads end of file while
/// the `ChildStdin` is still held. On Unix, tokio's `shutdown` does
/// nothing and only dropping its `ChildStdin` closes the pipe.
///
/// Dropping this one does not close it: closing is a request, which a
/// destructor cannot await, and sending it from `drop` would need a hidden
/// spawned task (panicking outside a tokio runtime, with no one to see it
/// fail) or blocking the thread. Instead, [`Child::wait`](crate::Child::wait)
/// and [`Child::wait_with_output`](crate::Child::wait_with_output) send it
/// for a `ChildStdin` dropped, or never taken, without `shutdown`, so
/// tokio's pattern of dropping stdin and then waiting works. A command that
/// must see end of file before then, such as one whose output is read
/// first, needs `shutdown`.
///
/// Once the command has exited or closed its stdin, writes fail with an
/// [`io::Error`] of kind [`BrokenPipe`](io::ErrorKind::BrokenPipe). A
/// write that fails in a way that may have delivered part of it leaves the
/// stream unusable: later writes fail the same way, though `shutdown` can
/// still close it. Errors wrap an [`Error`](enum@Error), which `downcast`
/// recovers.
///
/// A command found by id rather than started here, with
/// [`Sandbox::child`](crate::Sandbox::child), always has a `ChildStdin`;
/// if it was not started with [`Stdio::piped`](crate::Stdio::piped) stdin,
/// the first write fails with the API's `command_stdin_unavailable` error.
///
/// [`tokio::process::ChildStdin`]: https://docs.rs/tokio/latest/tokio/process/struct.ChildStdin.html
/// [`tokio::io::BufWriter`]: https://docs.rs/tokio/latest/tokio/io/struct.BufWriter.html
pub struct ChildStdin {
    stdin: Arc<Stdin>,
    /// The request in flight, in a `Mutex` only so that `ChildStdin` is
    /// `Sync`; it is reached through `&mut self` and never locked.
    pending: Mutex<Option<Pending>>,
}

struct Pending {
    /// What a write sends; empty for a close.
    data: Bytes,
    close: bool,
    future: Pin<Box<dyn Future<Output = Result<()>> + Send>>,
}

impl ChildStdin {
    pub(super) fn new(stdin: Arc<Stdin>) -> Self {
        Self {
            stdin,
            pending: Mutex::new(None),
        }
    }

    fn pending(&mut self) -> &mut Option<Pending> {
        self.pending
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Polls the request in flight, if any, to its end.
    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<Option<(Pending, Result<()>)>> {
        let slot = self.pending();
        let Some(pending) = slot else {
            return Poll::Ready(None);
        };
        let result = ready!(pending.future.as_mut().poll(cx));
        Poll::Ready(slot.take().map(|pending| (pending, result)))
    }
}

fn io_error(err: Error) -> io::Error {
    let kind = match err.is_broken_pipe() {
        true => io::ErrorKind::BrokenPipe,
        false => io::ErrorKind::Other,
    };
    io::Error::new(kind, err)
}

impl AsyncWrite for ChildStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        loop {
            // A write polled again carries the same bytes. Other bytes are
            // from a write that was abandoned, which is sent or not
            // regardless; only its failure is reported.
            match ready!(this.poll_pending(cx)) {
                Some((pending, result)) if !pending.close && buf.starts_with(&pending.data) => {
                    return Poll::Ready(result.map(|()| pending.data.len()).map_err(io_error));
                }
                Some((_, Err(err))) => return Poll::Ready(Err(io_error(err))),
                _ => {}
            }
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let data = Bytes::copy_from_slice(&buf[..buf.len().min(CHUNK)]);
            let future = Box::pin(Arc::clone(&this.stdin).write(data.clone()));
            *this.pending() = Some(Pending {
                data,
                close: false,
                future,
            });
        }
    }

    /// Each write is delivered before it returns, so there is nothing to
    /// flush but a write that was abandoned while in flight.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = ready!(self.get_mut().poll_pending(cx)).map_or(Ok(()), |(_, result)| result);
        Poll::Ready(result.map_err(io_error))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match ready!(this.poll_pending(cx)) {
                Some((pending, result)) if pending.close => {
                    return Poll::Ready(result.map_err(io_error));
                }
                Some((_, Err(err))) => return Poll::Ready(Err(io_error(err))),
                _ => {}
            }
            *this.pending() = Some(Pending {
                data: Bytes::new(),
                close: true,
                future: Box::pin(Arc::clone(&this.stdin).close()),
            });
        }
    }
}

impl Drop for ChildStdin {
    fn drop(&mut self) {
        self.stdin.abandoned.store(true, Ordering::Release);
    }
}

impl fmt::Debug for ChildStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildStdin").finish_non_exhaustive()
    }
}
