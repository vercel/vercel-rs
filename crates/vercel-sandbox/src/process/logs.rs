//! A command's output from the logs endpoint, reconnecting by byte offsets.

use std::time::Instant;

use bytes::Bytes;
use futures_core::Stream;
use http::Method;

use super::frames::{Frame, FrameDecoder};
use super::{command_call, is_broken_stream};
use crate::request::{Retries, SILENCE_CUT};
use crate::{Error, Result, SandboxClient};

/// Which of a command's two outputs a chunk belongs to; also its index in
/// per-output arrays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pipe {
    Stdout = 0,
    Stderr = 1,
}

// @lat: [[sandbox#Rust Design#Process API#Output readers]]
/// The output of one command, read from `GET …/cmd/{id}/logs`.
///
/// The endpoint replays the output from its first byte on every connection,
/// so a broken connection is reopened and the bytes already handed on are
/// dropped from each output. Reopening follows the client's retry policy,
/// counted afresh whenever new output arrives or a connection breaks after
/// [`SILENCE_CUT`], as the API's does after 300 s without output.
pub(crate) struct Logs {
    client: SandboxClient,
    session: String,
    id: String,
    /// Bytes of each output handed on so far.
    delivered: [u64; 2],
    /// Reconnects since output last arrived or a connection was cut for
    /// silence.
    failures: u32,
    connection: Option<Connection>,
}

struct Connection {
    response: reqwest::Response,
    decoder: FrameDecoder,
    /// Replayed bytes of each output still to drop.
    skip: [u64; 2],
    opened: Instant,
}

impl Logs {
    pub(crate) fn new(client: SandboxClient, session: String, id: String) -> Self {
        Self::after(client, session, id, [0; 2])
    }

    /// The output after the first `delivered` bytes of stdout and stderr,
    /// which were read elsewhere.
    pub(crate) fn after(
        client: SandboxClient,
        session: String,
        id: String,
        delivered: [u64; 2],
    ) -> Self {
        Self {
            client,
            session,
            id,
            delivered,
            failures: 0,
            connection: None,
        }
    }

    /// The output as a stream of non-empty chunks, which sends nothing until
    /// it is polled and ends after its first error.
    pub(crate) fn into_stream(self) -> impl Stream<Item = Result<(Pipe, Bytes)>> + Send + 'static {
        futures_util::stream::unfold(Some(self), |logs| async {
            let mut logs = logs?;
            match logs.next().await {
                Ok(Some(chunk)) => Some((Ok(chunk), Some(logs))),
                Ok(None) => None,
                Err(err) => Some((Err(err), None)),
            }
        })
    }

    /// The next non-empty chunk, or `None` once the output has ended.
    pub(crate) async fn next(&mut self) -> Result<Option<(Pipe, Bytes)>> {
        loop {
            let err = match self.read().await {
                Ok(chunk) => return Ok(chunk),
                Err(err) => err,
            };
            // A request that failed to open has had its own retries.
            let Some(connection) = self.connection.take() else {
                return Err(err);
            };
            if !is_broken_stream(&err) {
                return Err(err);
            }
            if connection.opened.elapsed() >= SILENCE_CUT {
                self.failures = 0;
                continue;
            }
            let policy = &self.client.inner.retry;
            if self.failures >= policy.max_retries {
                return Err(err);
            }
            let delay = policy
                .backoff_base
                .saturating_mul(2u32.saturating_pow(self.failures))
                .min(policy.backoff_max);
            tokio::time::sleep(delay).await;
            self.failures += 1;
        }
    }

    async fn read(&mut self) -> Result<Option<(Pipe, Bytes)>> {
        let connection = match &mut self.connection {
            Some(connection) => connection,
            closed => {
                let call = command_call(Method::GET, &self.session, &[self.id.as_str(), "logs"])?
                    .retries(Retries::Read);
                closed.insert(Connection {
                    response: self.client.open_stream(call).await?,
                    decoder: FrameDecoder::default(),
                    skip: self.delivered,
                    opened: Instant::now(),
                })
            }
        };
        loop {
            while let Some(frame) = connection.decoder.next_frame()? {
                let (pipe, mut data) = match frame {
                    Frame::Stdout(data) => (Pipe::Stdout, data),
                    Frame::Stderr(data) => (Pipe::Stderr, data),
                    Frame::Error { code, message } => return Err(Error::Stream { code, message }),
                    Frame::Command(_) | Frame::Other => continue,
                };
                let skip = &mut connection.skip[pipe as usize];
                let replayed = usize::try_from(*skip).map_or(data.len(), |n| n.min(data.len()));
                *skip -= replayed as u64;
                let data = data.split_off(replayed);
                if data.is_empty() {
                    continue;
                }
                self.delivered[pipe as usize] += data.len() as u64;
                self.failures = 0;
                return Ok(Some((pipe, data)));
            }
            match connection.response.chunk().await? {
                Some(chunk) => connection.decoder.push(&chunk),
                None => {
                    connection.decoder.finish()?;
                    self.connection = None;
                    return Ok(None);
                }
            }
        }
    }
}
