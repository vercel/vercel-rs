//! The Sandbox [`enum@Error`] type.

use std::borrow::Cow;

use http::StatusCode;
use vercel_core::ApiError;

use crate::Status;

/// A `Result` alias where the error defaults to [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the Sandbox client.
///
/// An error response from the API is [`Error::Api`], keeping its status,
/// code, message and body; a missing sandbox is a `404`
/// ([`is_not_found`](Self::is_not_found)).
///
/// ```no_run
/// # async fn run(sandboxes: vercel_sandbox::SandboxClient) -> vercel_sandbox::Result<()> {
/// match sandboxes.get("preview").await {
///     Ok(sandbox) => println!("{:?}", sandbox.info().status),
///     Err(err) if err.is_not_found() => println!("no such sandbox"),
///     Err(err) => return Err(err),
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An argument was rejected before any request was sent (e.g. an empty
    /// sandbox name, or overlapping mount paths).
    #[error("invalid input: {0}")]
    InvalidInput(Cow<'static, str>),

    /// The Sandbox API answered with an error status.
    #[error(transparent)]
    Api(Box<ApiError>),

    /// A new sandbox stopped or failed before it was running.
    #[error("sandbox {name:?} is {status} instead of running")]
    NotRunning {
        /// The sandbox's name.
        name: String,
        /// The status it reached.
        status: Status,
    },

    /// A successful response body did not match the expected shape.
    #[error("failed to decode response body: {0}")]
    Decode(#[source] serde_json::Error),

    /// A successful response was well-formed but not what the request asked
    /// for, such as a different session than the one stopped.
    #[error("unexpected Sandbox API response: {0}")]
    UnexpectedResponse(Cow<'static, str>),

    /// A command's output stream reported a failure in band, such as
    /// `sandbox_stopped` when the session stopped while the command ran.
    /// [`code`](Self::code) returns its code. The command may have run, so
    /// this is never retried and a [`Sandbox`](crate::Sandbox) does not
    /// resume for it: [`is_session_gone`](Self::is_session_gone) is `false`.
    #[error("command stream failed: {message} ({code})")]
    Stream {
        /// The machine-readable code, such as `"sandbox_stopped"`.
        code: String,
        /// The message.
        message: String,
    },

    /// A streamed response ended in the middle of an item, or before its
    /// final item.
    #[error("truncated response: {0}")]
    Truncated(Cow<'static, str>),

    /// The output stream of a command broke after the command had started,
    /// and following it through its logs and a wait failed too: it may
    /// still be running. It was not started again; follow it with
    /// [`Sandbox::child`](crate::Sandbox::child) or
    /// [`Session::child`](crate::Session::child) in its session.
    #[error(
        "lost the output stream of command {command_id:?} in session {session_id:?}; \
         it may still be running: {source}"
    )]
    Interrupted {
        /// The command's id.
        command_id: String,
        /// The session it runs in.
        session_id: String,
        /// Why following the command failed, after the stream broke.
        #[source]
        source: Box<Error>,
    },

    /// A command's standard input accepts no more input: the command exited
    /// or stopped reading it, it was closed, or an earlier write failed in a
    /// way that may have delivered part of its data.
    /// [`ChildStdin`](crate::ChildStdin) reports it as an [`io::Error`] of
    /// kind [`BrokenPipe`](std::io::ErrorKind::BrokenPipe).
    ///
    /// [`io::Error`]: std::io::Error
    #[error("broken pipe: {message}")]
    BrokenPipe {
        /// What happened.
        message: Cow<'static, str>,
        /// The response that showed it, the first time.
        #[source]
        source: Option<Box<Error>>,
    },

    /// A file transfer made no progress for this long: no bytes moved and no
    /// response arrived.
    #[error("no progress for {0:?}")]
    Timeout(std::time::Duration),

    /// A file operation failed in the sandbox: the command behind one of
    /// the [`Fs`](crate::Fs) calls that run a command exited with an error,
    /// as did [`create_user`](crate::Sandbox::create_user)'s.
    /// `kind` is read from the message, which names the paths;
    /// [`io_error_kind`](Self::io_error_kind) returns it.
    #[error("{op} failed: {message}")]
    Fs {
        /// The call, such as `"remove_file"`.
        op: &'static str,
        /// What went wrong, as `std::fs` would report it, or
        /// [`Other`](std::io::ErrorKind::Other) for a message not recognised.
        kind: std::io::ErrorKind,
        /// What the command printed to stderr.
        message: String,
    },

    /// The account a [`User`](crate::User) names does not exist in the
    /// sandbox. Nothing ran.
    #[error("no user named {name:?} in the sandbox")]
    NoSuchUser {
        /// The account's name.
        name: String,
    },

    /// [`create_user`](crate::Sandbox::create_user) found the account
    /// already there.
    #[error("user {name:?} already exists in the sandbox")]
    UserExists {
        /// The account's name.
        name: String,
    },

    /// A local file could not be read or written, or a
    /// [`write_from`](crate::Fs::write_from) reader yielded a different number
    /// of bytes than declared.
    #[error("local I/O error: {0}")]
    Io(#[source] std::io::Error),

    /// A file read as text is not UTF-8.
    #[error("file is not valid UTF-8: {0}")]
    InvalidUtf8(#[source] std::string::FromUtf8Error),

    /// A response body exceeded the size the client is willing to buffer.
    #[error("response body exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },

    /// The request could not be sent or the response could not be read.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    /// Configuration, credential or TLS errors from the shared plumbing.
    #[error(transparent)]
    Core(#[from] vercel_core::Error),
}

impl Error {
    pub(crate) fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub(crate) fn unexpected(message: impl Into<Cow<'static, str>>) -> Self {
        Self::UnexpectedResponse(message.into())
    }

    /// The API response behind this error, if it came from one.
    pub fn api_error(&self) -> Option<&ApiError> {
        match self {
            Self::Api(api) => Some(api),
            Self::Core(err) => err.as_api_error(),
            _ => None,
        }
    }

    /// The HTTP status code, if this error came from a response.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Http(err) => err.status(),
            Self::Core(err) => err.status(),
            Self::Interrupted { source, .. } => source.status(),
            _ => self.api_error().map(|api| api.status),
        }
    }

    /// The API's machine-readable error code, such as `"sandbox_stopped"`,
    /// from an error response or an [`Error::Stream`] record.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Stream { code, .. } => Some(code),
            Self::Interrupted { source, .. } => source.code(),
            _ => self.api_error()?.code.as_deref(),
        }
    }

    /// `true` if the sandbox, session, snapshot or fork source does not
    /// exist, or a file or directory was not found: a `404`, one of the codes
    /// `not_found`, `path_not_found`, `file_not_found` and `ENOENT`, or a file
    /// failure whose [`io_error_kind`](Self::io_error_kind) is
    /// [`NotFound`](std::io::ErrorKind::NotFound).
    pub fn is_not_found(&self) -> bool {
        matches!(
            self.code(),
            Some("not_found" | "path_not_found" | "file_not_found" | "ENOENT")
        ) || self.status() == Some(StatusCode::NOT_FOUND)
            || self.file_error_kind() == Some(std::io::ErrorKind::NotFound)
    }

    /// What a file operation's failure was, as `std::fs` reports it: the
    /// kind of an [`Error::Fs`] or [`Error::Io`]; for a native call's
    /// `file_error`, the kind its OS message names; and `NotFound` wherever
    /// else [`is_not_found`](Self::is_not_found) is true, as for a missing
    /// file from a native read. That includes a session or sandbox that is
    /// not found, which a native read reports the same way. `None` for other
    /// errors.
    ///
    /// ```no_run
    /// # async fn run(fs: vercel_sandbox::Fs) -> vercel_sandbox::Result<()> {
    /// use std::io::ErrorKind;
    ///
    /// match fs.remove_dir("build").await {
    ///     Err(err) if err.io_error_kind() == Some(ErrorKind::DirectoryNotEmpty) => {
    ///         fs.remove_dir_all("build").await?
    ///     }
    ///     result => result?,
    /// }
    /// # Ok(()) }
    /// ```
    pub fn io_error_kind(&self) -> Option<std::io::ErrorKind> {
        match self {
            Self::Io(err) => Some(err.kind()),
            _ => self
                .file_error_kind()
                .or_else(|| self.is_not_found().then_some(std::io::ErrorKind::NotFound)),
        }
    }

    /// The kind of an [`Error::Fs`], or of a native call's `file_error`.
    fn file_error_kind(&self) -> Option<std::io::ErrorKind> {
        match self {
            Self::Fs { kind, .. } => Some(*kind),
            _ => {
                let api = self.api_error()?;
                (api.code.as_deref() == Some("file_error"))
                    .then(|| crate::fs::classify(&api.message))
            }
        }
    }

    // @lat: [[sandbox#Wire Protocol#Errors And Lifecycle]]
    /// `true` if the session the request was for is stopped, stopping or
    /// being snapshotted: a `410`, or one of the codes `sandbox_stopped`,
    /// `sandbox_stopping` and `sandbox_snapshotting`.
    ///
    /// Operations on a [`Sandbox`](crate::Sandbox) resume it and try once
    /// more before returning this; operations on a
    /// [`Session`](crate::Session) return it at once.
    pub fn is_session_gone(&self) -> bool {
        let Some(api) = self.api_error() else {
            return false;
        };
        match api.code.as_deref() {
            Some("sandbox_stream_closed") => false,
            Some("sandbox_stopped" | "sandbox_stopping" | "sandbox_snapshotting") => true,
            _ => api.status == StatusCode::GONE,
        }
    }

    /// `true` if a command's standard input accepts no more input
    /// ([`Error::BrokenPipe`]).
    pub fn is_broken_pipe(&self) -> bool {
        matches!(self, Self::BrokenPipe { .. })
    }

    /// `true` if the request timed out.
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(err) => err.is_timeout(),
            Self::Core(err) => err.is_timeout(),
            Self::Timeout(_) => true,
            Self::Interrupted { source, .. } => source.is_timeout(),
            _ => false,
        }
    }

    /// `true` if no credentials were configured or found in the environment.
    pub fn is_missing_credentials(&self) -> bool {
        matches!(self, Self::Core(err) if err.is_missing_credentials())
    }
}

impl From<vercel_core::transfer::Stalled> for Error {
    fn from(stalled: vercel_core::transfer::Stalled) -> Self {
        Self::Timeout(stalled.0)
    }
}

impl From<vercel_core::transfer::SizeChanged> for Error {
    fn from(err: vercel_core::transfer::SizeChanged) -> Self {
        Self::Io(std::io::Error::other(err))
    }
}

impl From<ApiError> for Error {
    fn from(api: ApiError) -> Self {
        Self::Api(Box::new(api))
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;

    use super::*;

    // @lat: [[tests#vercel-sandbox#An interrupted run reports its cause]]
    #[test]
    fn an_interrupted_run_reports_its_cause() {
        let interrupted = |source| Error::Interrupted {
            command_id: "cmd_1".into(),
            session_id: "sbx_1".into(),
            source: Box::new(source),
        };
        let body = br#"{"error":{"code":"sandbox_stream_closed","message":"closed"}}"#;
        let api = ApiError::from_parts(StatusCode::BAD_GATEWAY, &HeaderMap::new(), body);
        let err = interrupted(api.into());
        assert_eq!(err.status(), Some(StatusCode::BAD_GATEWAY));
        assert_eq!(err.code(), Some("sandbox_stream_closed"));
        assert!(err.api_error().is_none() && !err.is_session_gone());

        let gone = ApiError::from_parts(StatusCode::GONE, &HeaderMap::new(), b"");
        assert!(!interrupted(gone.into()).is_session_gone());
        assert!(!interrupted(Error::Truncated("cut".into())).is_timeout());
    }
}
