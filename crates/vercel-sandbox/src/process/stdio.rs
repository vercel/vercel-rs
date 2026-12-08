//! [`Stdio`], and the readers of a command's output: two pipes fed from the
//! one stream the API sends.

use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker, ready};

use bytes::{Buf, Bytes};
use futures_core::Stream;
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

use super::lock;
use super::logs::{Logs, Pipe};
use crate::{Error, Result};

/// What to do with one of a command's output streams, set with
/// [`Command::stdout`](crate::Command::stdout) and
/// [`Command::stderr`](crate::Command::stderr).
///
/// Unlike [`std::process::Stdio`] there is no `inherit`: the command runs
/// in a sandbox, with no parent process to share a terminal with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stdio {
    piped: bool,
}

impl Stdio {
    /// The stream can be read from the [`Child`](crate::Child). The default.
    pub const fn piped() -> Self {
        Self { piped: true }
    }

    /// The stream is discarded.
    pub const fn null() -> Self {
        Self { piped: false }
    }
}

type Source = Pin<Box<dyn Stream<Item = Result<(Pipe, Bytes)>> + Send>>;

// @lat: [[sandbox#Rust Design#Process API#Output readers]]
/// One stream of a command's output, shared by the readers of its two
/// pipes. Whichever reader is polled polls the stream, keeps the chunks for
/// its own pipe and queues the others for the other reader.
struct Demux {
    state: Mutex<State>,
    wakers: Arc<Wakers>,
    /// Wakes every waiting reader; what the stream is polled with.
    waker: Waker,
}

struct State {
    source: Progress,
    /// Chunks waiting to be read from each pipe; `None` discards them.
    pipes: [Option<VecDeque<Bytes>>; 2],
}

enum Progress {
    Live(Source),
    Ended,
    /// The first reader to get here takes the error; after that, and for
    /// the other reader, it is described by `message`.
    Failed {
        error: Option<Error>,
        message: String,
    },
}

/// The task waiting on each pipe. The stream is polled with a waker that
/// wakes both: one that woke only the reader polled last would strand the
/// other if that reader stopped being polled.
#[derive(Default)]
struct Wakers(Mutex<[Option<Waker>; 2]>);

impl Wakers {
    fn register(&self, pipe: Pipe, waker: &Waker) {
        let slot = &mut lock(&self.0)[pipe as usize];
        if !slot.as_ref().is_some_and(|known| known.will_wake(waker)) {
            *slot = Some(waker.clone());
        }
    }
}

impl Wakers {
    fn wake_other(&self, than: Pipe) {
        let waker = lock(&self.0)[1 - than as usize].take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Wake for Wakers {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let wakers = std::mem::take(&mut *lock(&self.0));
        wakers.into_iter().flatten().for_each(Waker::wake);
    }
}

/// The piped ends of a command's output, which is read from `logs` once
/// one of them is.
pub(super) fn readers(
    logs: Logs,
    stdout: Stdio,
    stderr: Stdio,
) -> (Option<ChildStdout>, Option<ChildStderr>) {
    if !stdout.piped && !stderr.piped {
        return (None, None);
    }
    let wakers = Arc::new(Wakers::default());
    let demux = Arc::new(Demux {
        state: Mutex::new(State {
            source: Progress::Live(Box::pin(logs.into_stream())),
            pipes: [stdout, stderr].map(|stdio| stdio.piped.then(VecDeque::new)),
        }),
        waker: Waker::from(Arc::clone(&wakers)),
        wakers,
    });
    let reader = |pipe| Reader {
        demux: Arc::clone(&demux),
        pipe,
        current: Bytes::new(),
    };
    (
        stdout.piped.then(|| ChildStdout(reader(Pipe::Stdout))),
        stderr.piped.then(|| ChildStderr(reader(Pipe::Stderr))),
    )
}

struct Reader {
    demux: Arc<Demux>,
    pipe: Pipe,
    /// A chunk taken from the pipe and not yet read in full.
    current: Bytes,
}

impl Reader {
    /// The next chunk, never empty; `None` at the end of the output.
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>>> {
        if !self.current.is_empty() {
            return Poll::Ready(Ok(Some(std::mem::take(&mut self.current))));
        }
        let demux = &*self.demux;
        let mut state = lock(&demux.state);
        loop {
            let State { source, pipes } = &mut *state;
            if let Some(chunk) = pipes[self.pipe as usize]
                .as_mut()
                .and_then(VecDeque::pop_front)
            {
                return Poll::Ready(Ok(Some(chunk)));
            }
            let stream = match source {
                Progress::Live(stream) => stream,
                Progress::Ended => return Poll::Ready(Ok(None)),
                Progress::Failed { error, message } => {
                    let error = error
                        .take()
                        .unwrap_or_else(|| Error::Truncated(message.clone().into()));
                    return Poll::Ready(Err(error));
                }
            };
            // Registered first, so a wake during the poll is not missed.
            demux.wakers.register(self.pipe, cx.waker());
            let item = match stream
                .as_mut()
                .poll_next(&mut Context::from_waker(&demux.waker))
            {
                Poll::Ready(item) => item,
                Poll::Pending => return Poll::Pending,
            };
            match item {
                Some(Ok((pipe, chunk))) => {
                    if let Some(queue) = &mut pipes[pipe as usize] {
                        queue.push_back(chunk);
                    }
                    if pipe == self.pipe {
                        continue;
                    }
                }
                Some(Err(error)) => {
                    *source = Progress::Failed {
                        message: format!("the command's output stream failed: {error}"),
                        error: Some(error),
                    };
                }
                None => *source = Progress::Ended,
            }
            demux.wakers.wake_other(self.pipe);
        }
    }

    fn poll_fill_buf(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        if self.current.is_empty() {
            match ready!(self.poll_chunk(cx)) {
                Ok(chunk) => self.current = chunk.unwrap_or_default(),
                Err(err) => return Poll::Ready(Err(io::Error::other(err))),
            }
        }
        Poll::Ready(Ok(&self.current))
    }

    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let chunk = ready!(self.poll_fill_buf(cx))?;
        let len = chunk.len().min(buf.remaining());
        buf.put_slice(&chunk[..len]);
        self.current.advance(len);
        Poll::Ready(Ok(()))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut state = lock(&self.demux.state);
        state.pipes[self.pipe as usize] = None;
        let unread = match state.pipes {
            [None, None] => std::mem::replace(&mut state.source, Progress::Ended),
            _ => return,
        };
        drop(state);
        drop(unread);
    }
}

/// The standard output of a command, from
/// [`Child::stdout`](crate::Child::stdout); shaped like
/// [`tokio::process::ChildStdout`].
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// use vercel_sandbox::Stdio;
///
/// let mut child = sandbox
///     .command("npm")
///     .args(["run", "build"])
///     .stderr(Stdio::null())
///     .spawn()
///     .await?;
/// let mut stdout = child.stdout.take().expect("stdout is piped");
/// while let Some(chunk) = stdout.chunk().await? {
///     print!("{}", String::from_utf8_lossy(&chunk));
/// }
/// println!("{}", child.wait().await?);
/// # Ok(()) }
/// ```
///
/// Read it with [`chunk`](Self::chunk), as a [`Stream`] with
/// [`into_stream`](Self::into_stream), or through tokio's `AsyncRead` and
/// `AsyncBufRead`, which add `read_to_end`, `lines` and the rest of
/// `tokio::io`. Bytes arrive exactly as the command wrote them, and the
/// output is read from its start however long the command has been running.
///
/// Stdout and stderr arrive over one connection, opened by the first read
/// of either. Reading one keeps what arrives for the other in memory until
/// that is read or dropped, with no limit: a command that writes a lot to
/// both needs both read, or one set to [`Stdio::null`]. While neither is
/// read, nothing is received.
///
/// A broken connection is reopened, as often as the client's
/// [`retry`](crate::SandboxClientBuilder::retry) policy allows without new
/// output arriving, and continues where it stopped. An error that ends the
/// output is reported by both streams: in full by the one that reads it
/// first, and as [`Error::Truncated`] by the other and by later reads.
/// `AsyncRead` wraps the [`Error`](enum@Error) in an [`io::Error`], from
/// which `downcast` recovers it.
///
/// [`tokio::process::ChildStdout`]: https://docs.rs/tokio/latest/tokio/process/struct.ChildStdout.html
pub struct ChildStdout(Reader);

/// The standard error of a command, from
/// [`Child::stderr`](crate::Child::stderr); shaped like
/// [`tokio::process::ChildStderr`]. It is read as [`ChildStdout`] is, and
/// shares its connection.
///
/// [`tokio::process::ChildStderr`]: https://docs.rs/tokio/latest/tokio/process/struct.ChildStderr.html
pub struct ChildStderr(Reader);

macro_rules! reader {
    ($name:ident) => {
        impl $name {
            /// Reads the next chunk of output, which is never empty; `None`
            /// once the command has closed the stream.
            pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
                poll_fn(|cx| self.0.poll_chunk(cx)).await
            }

            /// The output as a [`Stream`] of chunks.
            pub fn into_stream(self) -> OutputStream {
                OutputStream(Some(self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }

        impl AsyncRead for $name {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                self.0.poll_read(cx, buf)
            }
        }

        impl AsyncBufRead for $name {
            fn poll_fill_buf(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<&[u8]>> {
                self.get_mut().0.poll_fill_buf(cx)
            }

            fn consume(mut self: Pin<&mut Self>, amount: usize) {
                self.0.current.advance(amount);
            }
        }
    };
}

reader!(ChildStdout);
reader!(ChildStderr);

/// One of a command's output streams as a [`Stream`] of byte chunks, none
/// empty, which ends after its first error. Created by
/// [`ChildStdout::into_stream`] and [`ChildStderr::into_stream`].
#[must_use = "streams do nothing unless polled"]
pub struct OutputStream(Option<Reader>);

impl fmt::Debug for OutputStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputStream").finish_non_exhaustive()
    }
}

impl Stream for OutputStream {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(reader) = &mut self.0 else {
            return Poll::Ready(None);
        };
        let chunk = ready!(reader.poll_chunk(cx));
        if !matches!(chunk, Ok(Some(_))) {
            self.0 = None;
        }
        Poll::Ready(chunk.transpose())
    }
}
