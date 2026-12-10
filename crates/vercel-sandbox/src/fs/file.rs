//! [`File`]: a file in the sandbox read as it streams.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use futures_core::Stream;
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};
use vercel_core::transfer::ResponseStream;

use crate::{Error, Result};

/// A file in the sandbox, read as it arrives. Created by
/// [`Fs::open`](super::Fs::open).
///
/// Implements tokio's [`AsyncRead`] and [`AsyncBufRead`]; errors are
/// [`io::Error`]s wrapping an [`Error`](enum@Error), recoverable with
/// `downcast`. Waiting longer than the transfer timeout for the
/// next bytes fails with [`Error::Timeout`]. The file is read whole and in
/// order: there is no seeking.
pub struct File {
    /// A `Mutex` only to be `Sync`: it is reached through `&mut self`.
    body: Mutex<Body>,
    /// The unread rest of the last chunk.
    buf: Bytes,
    state: ReadState,
}

#[derive(PartialEq)]
enum ReadState {
    Reading,
    Ended,
    Failed,
}

/// The chunks of the file: a response body, or a command's output that ends
/// with its failure, if it failed.
pub(crate) type Body = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

impl File {
    pub(crate) fn new(body: ResponseStream<Error>) -> Self {
        Self::from_stream(Box::pin(body))
    }

    pub(crate) fn from_stream(body: Body) -> Self {
        Self {
            body: Mutex::new(body),
            buf: Bytes::new(),
            state: ReadState::Reading,
        }
    }

    /// The file once its first chunk, its end or its failure has arrived.
    pub(crate) async fn started(mut self) -> Result<Self> {
        if let Some(chunk) = self.chunk().await? {
            self.buf = chunk;
        }
        Ok(self)
    }

    /// Reads the next chunk of the file; `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        if !self.buf.is_empty() {
            return Ok(Some(std::mem::take(&mut self.buf)));
        }
        std::future::poll_fn(|cx| self.poll_chunk(cx)).await
    }

    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>>> {
        match self.state {
            ReadState::Reading => {}
            ReadState::Ended => return Poll::Ready(Ok(None)),
            ReadState::Failed => {
                return Poll::Ready(Err(Error::Truncated("an earlier read failed".into())));
            }
        }
        let body = self.body.get_mut().unwrap_or_else(PoisonError::into_inner);
        let item = std::task::ready!(body.as_mut().poll_next(cx));
        Poll::Ready(match item {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(err)) => {
                self.state = ReadState::Failed;
                Err(err)
            }
            None => {
                self.state = ReadState::Ended;
                Ok(None)
            }
        })
    }

    fn poll_buf(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        if self.buf.is_empty() {
            match std::task::ready!(self.poll_chunk(cx)) {
                Ok(Some(chunk)) => self.buf = chunk,
                Ok(None) => {}
                Err(err) => return Poll::Ready(Err(io::Error::other(err))),
            }
        }
        Poll::Ready(Ok(&self.buf))
    }
}

impl AsyncRead for File {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let available = std::task::ready!(this.poll_buf(cx))?;
        let n = available.len().min(buf.remaining());
        buf.put_slice(&available[..n]);
        this.buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncBufRead for File {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        self.get_mut().poll_buf(cx)
    }

    fn consume(self: Pin<&mut Self>, amount: usize) {
        self.get_mut().buf.advance(amount);
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File").finish_non_exhaustive()
    }
}
