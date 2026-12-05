//! Files: an API shaped like `tokio::fs`, over the sandbox's native file
//! endpoints and, for the rest, one command per call.

mod archive;
mod command;
mod file;
mod metadata;

use std::future::IntoFuture;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use http::{HeaderMap, HeaderValue, Method};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use vercel_core::token::BoxFuture;
use vercel_core::transfer::{ResponseStream, Source};

pub(crate) use command::classify;
pub use file::File;
pub use metadata::{DirEntry, FileType, Metadata, Permissions, ReadDir};

use crate::process::Target;
use crate::request::{ApiCall, Retries, check_name};
use crate::{Error, Result, Sandbox, SandboxClient, Session};
use archive::{DEFAULT_MODE, Entry};

/// The working directory of a session that does not report one.
const DEFAULT_CWD: &str = "/vercel/sandbox";

/// The longest a file transfer may go without progress, unless the client
/// has a [`timeout`](crate::SandboxClientBuilder::timeout).
const TRANSFER_IDLE: Duration = Duration::from_secs(5 * 60);

/// The files of a sandbox or session, with methods named and shaped like
/// `tokio::fs` functions. Created by [`Sandbox::fs`] or [`Session::fs`].
///
/// Paths are POSIX paths in the sandbox, as strings. Relative paths resolve
/// against the session's working directory
/// ([`SessionInfo::cwd`](crate::SessionInfo::cwd)), or the directory given to
/// [`with_current_dir`](Self::with_current_dir). A missing file or directory
/// is an error for which [`Error::is_not_found`] is true.
///
/// Transfers stream, and fail with [`Error::Timeout`] when no bytes move for
/// the client's [`timeout`](crate::SandboxClientBuilder::timeout), or 5
/// minutes without one, however long they take in all.
///
/// Through a [`Sandbox`], a stopped sandbox is resumed first, and a call that
/// finds the session gone resumes it and runs once more, except
/// [`write_from`](Self::write_from), whose reader cannot be read twice.
///
/// Reads and directory creation are retried on transient failures, as other
/// calls are. Writes are sent once, as vercel-py sends them: a `429`, `5xx`
/// or transport failure is returned to the caller.
#[derive(Clone, Debug)]
pub struct Fs {
    target: Target,
    cwd: Option<String>,
}

impl Sandbox {
    /// The sandbox's files.
    pub fn fs(&self) -> Fs {
        Fs::new(Target::Sandbox(self.clone()))
    }
}

impl Session {
    /// The session's files.
    pub fn fs(&self) -> Fs {
        Fs::new(Target::Session(self.clone()))
    }
}

/// Builds a native file call for a session.
fn fs_call(session: &str, op: &str) -> Result<ApiCall> {
    check_name(session, "session id")?;
    Ok(ApiCall::new(
        Method::POST,
        ["v2", "sandboxes", "sessions", session, "fs", op],
    ))
}

fn check_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(Error::invalid_input("the path is empty"));
    }
    Ok(())
}

/// `path` resolved against `cwd`, normalised as POSIX `normpath` does (`..`
/// at the root stays there) and made relative to `/`, for an archive entry.
fn archive_name(path: &str, cwd: &str) -> Result<String> {
    check_path(path)?;
    let joined = match path.starts_with('/') {
        true => path.to_owned(),
        false => format!("{cwd}/{path}"),
    };
    let mut parts = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(Error::invalid_input(format!(
            "{path:?} is the root directory, not a file"
        )));
    }
    Ok(parts.join("/"))
}

fn check_mode(mode: u32) -> Result<()> {
    if mode > 0o777 {
        return Err(Error::invalid_input(format!(
            "file mode {mode:#o} is not between 0 and 0o777"
        )));
    }
    Ok(())
}

impl Fs {
    fn new(target: Target) -> Self {
        Self { target, cwd: None }
    }

    fn client(&self) -> &SandboxClient {
        self.target.client()
    }

    fn idle(&self) -> Duration {
        self.client().inner.timeout.unwrap_or(TRANSFER_IDLE)
    }

    /// The same files, with relative paths resolved against `dir`. A relative
    /// `dir` is itself resolved against this handle's directory.
    pub fn with_current_dir(&self, dir: impl Into<String>) -> Fs {
        let dir = dir.into();
        let cwd = match &self.cwd {
            Some(cwd) if !dir.starts_with('/') => format!("{}/{dir}", cwd.trim_end_matches('/')),
            _ => dir,
        };
        Self {
            target: self.target.clone(),
            cwd: Some(cwd),
        }
    }

    /// The session's directory, if known and absolute.
    fn session_cwd(&self) -> Option<String> {
        self.target.cwd().filter(|cwd| cwd.starts_with('/'))
    }

    /// The directory relative paths are written under, absolute.
    fn write_cwd(&self) -> String {
        let session = self.session_cwd();
        let base = session.as_deref().unwrap_or(DEFAULT_CWD);
        match &self.cwd {
            Some(cwd) if cwd.starts_with('/') => cwd.clone(),
            Some(cwd) => format!("{base}/{cwd}"),
            None => base.to_owned(),
        }
    }

    /// The archive name `path` is written as, resolved against the
    /// directory as last known: called again once the session is settled.
    fn entry_name(&self, path: &str) -> Result<String> {
        archive_name(path, &self.write_cwd())
    }

    /// The directory reads, `mkdir` and commands are sent, resolved as for
    /// writes, whenever writes would not use the session's own: with a
    /// `with_current_dir` directory, or when the session's is not known.
    fn sent_cwd(&self) -> Option<String> {
        (self.cwd.is_some() || self.session_cwd().is_none()).then(|| self.write_cwd())
    }

    /// [`sent_cwd`](Self::sent_cwd), worked out as each command is sent.
    fn resolve_cwd(&self) -> crate::process::ResolveCwd {
        let fs = self.clone();
        std::sync::Arc::new(move || fs.sent_cwd())
    }

    /// `{path, cwd?}`, for the server to resolve.
    fn path_body(&self, path: &str) -> Map<String, Value> {
        let mut body = Map::from_iter([("path".to_owned(), Value::from(path))]);
        if let Some(cwd) = self.sent_cwd() {
            body.insert("cwd".into(), cwd.into());
        }
        body
    }

    /// Reads the whole file at `path`.
    pub fn read(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<Vec<u8>>> {
        let open = self.open(path);
        Box::pin(async move {
            let mut file = open.await?;
            let mut out = Vec::new();
            while let Some(chunk) = file.chunk().await? {
                out.extend_from_slice(&chunk);
            }
            Ok(out)
        })
    }

    /// Reads the whole file at `path` as UTF-8 text.
    pub fn read_to_string(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<String>> {
        let read = self.read(path);
        Box::pin(async move { String::from_utf8(read.await?).map_err(Error::InvalidUtf8) })
    }

    /// Opens the file at `path` for reading as it arrives. Returns once the
    /// API has started sending it; a missing file is an error here.
    pub fn open(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<File>> {
        let this = self.clone();
        let path = path.as_ref().to_owned();
        Box::pin(async move {
            check_path(&path)?;
            let idle = this.idle();
            let client = this.client().clone();
            let response = this
                .target
                .with_session(|session| {
                    let client = client.clone();
                    let body = this.path_body(&path);
                    async move {
                        let call = fs_call(&session, "read")?.body(body);
                        client.open_body(call, idle).await
                    }
                })
                .await?;
            Ok(File::new(ResponseStream::new(response.into(), idle)))
        })
    }

    /// Writes `contents` to the file at `path`, replacing it. Missing parent
    /// directories are created. The file's mode is `0o644`; set another with
    /// [`write_files`](Self::write_files).
    pub fn write(
        &self,
        path: impl AsRef<str>,
        contents: impl Into<Bytes>,
    ) -> BoxFuture<'static, Result<()>> {
        self.write_files()
            .file(path.as_ref(), contents)
            .into_future()
    }

    /// Several files written in one request, each with its own mode.
    pub fn write_files(&self) -> WriteFiles {
        WriteFiles {
            fs: self.clone(),
            files: Vec::new(),
        }
    }

    /// Creates the directory `path`. Its parent must exist.
    pub fn create_dir(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<()>> {
        self.mkdir(path.as_ref(), false)
    }

    /// Creates the directory `path` and any missing parents. An existing
    /// directory is not an error.
    pub fn create_dir_all(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<()>> {
        self.mkdir(path.as_ref(), true)
    }

    fn mkdir(&self, path: &str, recursive: bool) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        let path = path.to_owned();
        Box::pin(async move {
            check_path(&path)?;
            let client = this.client().clone();
            this.target
                .with_session(|session| {
                    let client = client.clone();
                    let mut body = this.path_body(&path);
                    body.insert("recursive".into(), recursive.into());
                    async move {
                        let mut call = fs_call(&session, "mkdir")?.body(body);
                        if !recursive {
                            call = call.retries(Retries::Unsent);
                        }
                        client.call_discard(call).await
                    }
                })
                .await
        })
    }

    /// Writes `len` bytes read from `reader` to the file `path`, replacing
    /// it, as they stream. The upload declares the size before any data, so
    /// `reader` must yield exactly `len` bytes, or the write fails with
    /// [`Error::Io`]. Missing parent directories are created. The file's mode is
    /// `0o644`.
    ///
    /// The reader cannot be read twice, so a sandbox is resumed before the
    /// upload only if its handle already knows it has stopped; a session the
    /// upload itself finds gone is an error, as
    /// [`is_session_gone`](Error::is_session_gone) tells.
    /// Waiting on `reader` counts toward the transfer timeout: a reader that
    /// yields nothing for that long fails the write with [`Error::Timeout`].
    pub fn write_from(
        &self,
        path: impl AsRef<str>,
        len: u64,
        reader: impl AsyncRead + Send + 'static,
    ) -> BoxFuture<'static, Result<()>> {
        let this = self.clone();
        let path = path.as_ref().to_owned();
        Box::pin(async move {
            this.entry_name(&path)?;
            let session = this
                .target
                .with_session(|session| std::future::ready(Ok(session)))
                .await?;
            let entry = Entry {
                name: this.entry_name(&path)?,
                mode: DEFAULT_MODE,
                size: len,
                data: Box::pin(
                    ReaderStream::with_capacity(reader, archive::CHUNK)
                        .map(|chunk| chunk.map_err(Error::Io)),
                ),
            };
            let call = fs_call(&session, "write")?;
            let archive = archive::stream(vec![entry]);
            upload(this.client().clone(), call, archive, this.idle()).await
        })
    }

    /// Copies the local file `local` to `remote` in the sandbox, replacing
    /// it, and returns the bytes copied. Missing parent directories are
    /// created. On Unix the file's permission bits are kept, as
    /// `tokio::fs::copy` keeps them; elsewhere the mode is `0o644`.
    pub fn upload(
        &self,
        local: impl AsRef<Path>,
        remote: impl AsRef<str>,
    ) -> BoxFuture<'static, Result<u64>> {
        let this = self.clone();
        let local = local.as_ref().to_owned();
        let remote = remote.as_ref().to_owned();
        Box::pin(async move {
            this.entry_name(&remote)?;
            let client = this.client().clone();
            let idle = this.idle();
            this.target
                .with_session(|session| {
                    let (client, local) = (client.clone(), local.clone());
                    let name = this.entry_name(&remote);
                    async move {
                        let name = name?;
                        let file = tokio::fs::File::open(&local).await.map_err(Error::Io)?;
                        let metadata = file.metadata().await.map_err(Error::Io)?;
                        let size = metadata.len();
                        let entry = Entry {
                            name,
                            mode: local_mode(&metadata),
                            size,
                            data: Box::pin(
                                ReaderStream::with_capacity(file, archive::CHUNK)
                                    .map(|chunk| chunk.map_err(Error::Io)),
                            ),
                        };
                        let call = fs_call(&session, "write")?;
                        let archive = archive::stream(vec![entry]);
                        upload(client, call, archive, idle).await?;
                        Ok(size)
                    }
                })
                .await
        })
    }

    /// Copies `remote` from the sandbox to the local file `local`, replacing
    /// its contents as the file arrives, and returns the bytes copied.
    /// `local` is created only once the sandbox has started sending, so a
    /// missing `remote` leaves it untouched; a transfer that fails part way
    /// leaves it partly written.
    pub fn download(
        &self,
        remote: impl AsRef<str>,
        local: impl AsRef<Path>,
    ) -> BoxFuture<'static, Result<u64>> {
        let open = self.open(remote);
        let local = local.as_ref().to_owned();
        Box::pin(async move {
            let mut remote = open.await?;
            let mut file = tokio::fs::File::create(&local).await.map_err(Error::Io)?;
            let mut copied = 0;
            while let Some(chunk) = remote.chunk().await? {
                file.write_all(&chunk).await.map_err(Error::Io)?;
                copied += chunk.len() as u64;
            }
            file.flush().await.map_err(Error::Io)?;
            Ok(copied)
        })
    }
}

/// Filesystem operations backed by running remote commands.
impl Fs {
    /// Runs `program` with `flags`, `--`, then `operands`, which are paths
    /// apart from `chmod`'s mode and must not be empty.
    fn run(
        &self,
        op: &'static str,
        program: &'static str,
        flags: &[&str],
        operands: &[&str],
    ) -> BoxFuture<'static, Result<Vec<u8>>> {
        let target = self.target.clone();
        let cwd = self.resolve_cwd();
        let checked = operands.iter().try_for_each(|path| check_path(path));
        let args = flags.iter().chain(&["--"]).chain(operands);
        let args: Vec<String> = args.map(|&arg| arg.to_owned()).collect();
        Box::pin(async move {
            checked?;
            command::run(target, cwd, op, program, args).await
        })
    }

    fn python(&self, op: &'static str, paths: &[&str]) -> BoxFuture<'static, Result<Vec<u8>>> {
        let target = self.target.clone();
        let cwd = self.resolve_cwd();
        let checked = paths.iter().try_for_each(|path| check_path(path));
        let paths: Vec<String> = paths.iter().map(|&path| path.to_owned()).collect();
        Box::pin(async move {
            checked?;
            command::python(target, cwd, op, paths).await
        })
    }

    /// `true` if `path` exists, following symbolic links, so a broken link
    /// is `false`. Failing to tell, as for a path through a file or a
    /// session that is not found, is an error.
    pub fn try_exists(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<bool>> {
        let metadata = self.metadata(path);
        Box::pin(async move {
            match metadata.await {
                Ok(_) => Ok(true),
                Err(Error::Fs {
                    kind: std::io::ErrorKind::NotFound,
                    ..
                }) => Ok(false),
                Err(err) => Err(err),
            }
        })
    }

    /// The metadata of `path`, following symbolic links.
    pub fn metadata(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<Metadata>> {
        self.stat("metadata", &["-L"], path.as_ref())
    }

    /// The metadata of `path` itself, a symbolic link included.
    pub fn symlink_metadata(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<Metadata>> {
        self.stat("symlink_metadata", &[], path.as_ref())
    }

    fn stat(
        &self,
        op: &'static str,
        flags: &[&str],
        path: &str,
    ) -> BoxFuture<'static, Result<Metadata>> {
        let flags: Vec<&str> = flags
            .iter()
            .copied()
            .chain(["-c", Metadata::FORMAT])
            .collect();
        // `stat` reads `-` as its stdin, even after `--`.
        let path = if path == "-" { "./-" } else { path };
        let run = self.run(op, "stat", &flags, &[path]);
        Box::pin(async move { Metadata::parse(&run.await?) })
    }

    /// The entries of the directory `path`, following a symbolic link to it.
    /// A listing of more than 64 MiB is [`Error::ResponseTooLarge`].
    pub fn read_dir(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<ReadDir>> {
        let path = path.as_ref().to_owned();
        let list = self.python("read_dir", &[&path]);
        Box::pin(async move { ReadDir::parse(&path, &list.await?) })
    }

    /// Removes the file `path`, or a symbolic link itself. A directory is
    /// an error.
    pub fn remove_file(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<()>> {
        let run = self.run("remove_file", "rm", &[], &[path.as_ref()]);
        Box::pin(async move { run.await.map(drop) })
    }

    /// Removes the empty directory `path`.
    pub fn remove_dir(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<()>> {
        let run = self.run("remove_dir", "rmdir", &[], &[path.as_ref()]);
        Box::pin(async move { run.await.map(drop) })
    }

    /// Removes the directory `path` and everything in it. A symbolic link
    /// is removed itself, not followed; anything else that is not a
    /// directory is an error. As in `std`, a link named with a trailing
    /// slash names its target: the target's contents are removed, then the
    /// call fails with [`NotADirectory`](std::io::ErrorKind::NotADirectory).
    pub fn remove_dir_all(&self, path: impl AsRef<str>) -> BoxFuture<'static, Result<()>> {
        let run = self.python("remove_dir_all", &[path.as_ref()]);
        Box::pin(async move { run.await.map(drop) })
    }

    /// Renames `from` to `to`, replacing a file or empty directory at `to`.
    /// A directory is never moved into `to`. Across filesystems the move is
    /// a copy and a removal, so it is not atomic, where `std` fails.
    pub fn rename(
        &self,
        from: impl AsRef<str>,
        to: impl AsRef<str>,
    ) -> BoxFuture<'static, Result<()>> {
        let run = self.run("rename", "mv", &["-T"], &[from.as_ref(), to.as_ref()]);
        Box::pin(async move { run.await.map(drop) })
    }

    /// Copies the file `from` over `to`, with `from`'s permission bits, and
    /// returns the bytes copied. A source that is not a regular file, such
    /// as a directory or a device, a directory at `to`, and `to` naming the
    /// source are errors.
    pub fn copy(
        &self,
        from: impl AsRef<str>,
        to: impl AsRef<str>,
    ) -> BoxFuture<'static, Result<u64>> {
        let run = self.python("copy", &[from.as_ref(), to.as_ref()]);
        Box::pin(async move {
            let output = run.await?;
            let size = std::str::from_utf8(&output)
                .ok()
                .and_then(|s| s.parse().ok());
            size.ok_or_else(|| Error::unexpected("copy did not report its size"))
        })
    }

    /// Sets the permission bits of `path`, following a symbolic link.
    pub fn set_permissions(
        &self,
        path: impl AsRef<str>,
        permissions: Permissions,
    ) -> BoxFuture<'static, Result<()>> {
        // Five digits, or GNU chmod keeps a directory's setuid and setgid bits.
        let mode = format!("{:05o}", permissions.mode());
        let run = self.run("set_permissions", "chmod", &[], &[&mode, path.as_ref()]);
        Box::pin(async move { run.await.map(drop) })
    }
}

#[cfg(unix)]
fn local_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn local_mode(_: &std::fs::Metadata) -> u32 {
    DEFAULT_MODE
}

/// Sends `archive` to `fs/write` once.
async fn upload(
    client: SandboxClient,
    call: ApiCall,
    archive: Source<Error>,
    idle: Duration,
) -> Result<()> {
    let mut headers = HeaderMap::new();
    headers.insert("x-cwd", HeaderValue::from_static("/"));
    client
        .upload(call, "application/gzip", headers, archive, idle)
        .await
}

/// Files written in one request. Created by [`Fs::write_files`].
///
/// Each file replaces any at its path, and missing parent directories are
/// created. Paths resolve as for every [`Fs`] call. Writing no files sends
/// nothing.
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// sandbox
///     .fs()
///     .write_files()
///     .file("config.json", r#"{"debug": true}"#)
///     .file_with_mode("run.sh", "#!/bin/sh\necho hi\n", 0o755)
///     .await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct WriteFiles {
    fs: Fs,
    files: Vec<(String, u32, Bytes)>,
}

impl WriteFiles {
    /// Adds a file with mode `0o644`.
    pub fn file(self, path: impl Into<String>, contents: impl Into<Bytes>) -> Self {
        self.file_with_mode(path, contents, DEFAULT_MODE)
    }

    /// Adds a file with permission bits `mode`, at most `0o777`.
    pub fn file_with_mode(
        mut self,
        path: impl Into<String>,
        contents: impl Into<Bytes>,
        mode: u32,
    ) -> Self {
        self.files.push((path.into(), mode, contents.into()));
        self
    }

    /// Sends the files.
    pub async fn send(self) -> Result<()> {
        if self.files.is_empty() {
            return Ok(());
        }
        let fs = self.fs;
        let files = self.files;
        for (path, mode, _) in &files {
            check_mode(*mode)?;
            fs.entry_name(path)?;
        }
        let client = fs.client().clone();
        let idle = fs.idle();
        fs.target
            .with_session(|session| {
                let client = client.clone();
                let entries: Result<Vec<_>> = files
                    .iter()
                    .map(|(path, mode, contents)| {
                        Ok(Entry {
                            name: fs.entry_name(path)?,
                            mode: *mode,
                            size: contents.len() as u64,
                            data: Box::pin(stream::iter([Ok(contents.clone())])),
                        })
                    })
                    .collect();
                async move {
                    let call = fs_call(&session, "write")?;
                    upload(client, call, archive::stream(entries?), idle).await
                }
            })
            .await
    }
}

impl IntoFuture for WriteFiles {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'static, Result<()>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_resolve_like_normpath() {
        let name = |path| archive_name(path, "/vercel/sandbox");
        assert_eq!(name("a.txt").unwrap(), "vercel/sandbox/a.txt");
        assert_eq!(name("./x/../b").unwrap(), "vercel/sandbox/b");
        assert_eq!(name("/etc//hosts/").unwrap(), "etc/hosts");
        assert_eq!(name("/../../tmp/f").unwrap(), "tmp/f");
        assert!(name("/").is_err() && name("").is_err() && name("../../..").is_err());
    }
}
