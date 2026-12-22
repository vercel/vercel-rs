//! [`Rt`]: the process's connection to the platform.

use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::Level;
use crate::message::{Context, Message};

/// The variable holding the socket's path.
#[cfg(unix)]
const IPC_PATH_ENV: &str = "VERCEL_IPC_PATH";

/// A message is about 100 bytes, so a write that takes this long means the
/// platform stopped reading.
#[cfg(unix)]
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// The process's connection to the platform's IPC socket.
///
/// Cheap to clone: every clone writes to the same connection, and messages
/// are never interleaved.
#[derive(Clone)]
pub struct Rt {
    /// `None` once a write has failed.
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
}

impl fmt::Debug for Rt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rt").finish_non_exhaustive()
    }
}

impl Rt {
    /// Connects to the socket named by `VERCEL_IPC_PATH`, or returns `None`
    /// when the variable is not set (and always on platforms without Unix
    /// sockets).
    ///
    /// The platform accepts one connection from each process: call this once
    /// and clone the result.
    pub fn from_env() -> io::Result<Option<Self>> {
        #[cfg(unix)]
        if let Some(path) = std::env::var_os(IPC_PATH_ENV) {
            return Self::connect(path).map(Some);
        }
        Ok(None)
    }

    /// Connects to the socket at `path`.
    #[cfg(unix)]
    pub fn connect(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(path)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        Ok(Self::from_writer(stream))
    }

    /// Sends messages to `writer` instead of a socket, for tests and for
    /// transports this crate does not know. Each message is one `write_all`.
    pub fn from_writer(writer: impl Write + Send + 'static) -> Self {
        Self {
            writer: Arc::new(Mutex::new(Some(Box::new(writer)))),
        }
    }

    /// Tells the platform that the function's HTTP server is listening on
    /// `http_port`, after `init_duration` of start-up work.
    ///
    /// Only runtimes that report their own port send this; a server the
    /// platform starts on `PORT` does not.
    pub fn server_started(&self, init_duration: Duration, http_port: u16) -> io::Result<()> {
        self.send(&Message::ServerStarted {
            init_duration: u64::try_from(init_duration.as_millis()).unwrap_or(u64::MAX),
            http_port,
        })
    }

    /// A handle for one request, identified by the values of its
    /// `x-vercel-internal-invocation-id` and `x-vercel-internal-request-id`
    /// headers.
    pub fn request(&self, invocation_id: impl Into<Arc<str>>, request_id: u64) -> RequestHandle {
        RequestHandle {
            rt: self.clone(),
            invocation_id: invocation_id.into(),
            request_id,
        }
    }

    fn send(&self, message: &Message<'_>) -> io::Result<()> {
        let frame = message.encode()?;
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(open) = writer.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the IPC connection was closed by an earlier failed write",
            ));
        };
        let written = open.write_all(&frame).and_then(|()| open.flush());
        if written.is_err() {
            // A partly written message cannot be completed later, and the
            // platform stops the instance once the connection closes.
            *writer = None;
        }
        written
    }
}

/// One request's side of the connection. Cheap to clone.
#[derive(Clone, Debug)]
pub struct RequestHandle {
    rt: Rt,
    invocation_id: Arc<str>,
    request_id: u64,
}

impl RequestHandle {
    /// The invocation the request belongs to.
    pub fn invocation_id(&self) -> &str {
        &self.invocation_id
    }

    /// The request's number within its invocation.
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Sends a log line attributed to this request.
    pub fn log(&self, level: Level, message: &str) -> io::Result<()> {
        self.rt.send(&Message::log(self.context(), level, message))
    }

    /// Tells the platform that this request has no more work, so it may stop
    /// the invocation. Send it once, after the response and any work that
    /// should outlive it.
    pub fn end(&self) -> io::Result<()> {
        self.rt.send(&Message::End {
            context: self.context(),
            error: None,
        })
    }

    fn context(&self) -> Context<'_> {
        Context {
            invocation_id: &self.invocation_id,
            request_id: self.request_id,
        }
    }
}
