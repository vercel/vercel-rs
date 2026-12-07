//! [`Child`]: a command that has started.

use std::fmt;
use std::sync::{Arc, Mutex};

use http::Method;
use serde_json::{Map, Value};

use super::logs::Logs;
use super::stdin::{Attach, ChildStdin, Stdin};
use super::stdio::{self, ChildStderr, ChildStdout, Stdio};
use super::types::CommandResponse;
use super::{CommandInfo, ExitStatus, Output, Signal, command_call, lock};
use crate::request::Retries;
use crate::{Error, Result, SandboxClient};

/// A command that has started, shaped like [`tokio::process::Child`].
///
/// Returned by [`Command::spawn`](crate::Command::spawn), and for commands
/// started elsewhere by [`Sandbox::child`](crate::Sandbox::child) and
/// [`Sandbox::children`](crate::Sandbox::children). It stays with the
/// session the command runs in and never resumes a sandbox.
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// use vercel_sandbox::Signal;
///
/// let mut child = sandbox.command("sleep").arg("60").spawn().await?;
/// assert!(child.try_wait().await?.is_none());
/// child.signal(Signal::Term).await?;
/// println!("{}", child.wait().await?);
/// # Ok(()) }
/// ```
///
/// Dropping a `Child` leaves the command running, as dropping a
/// [`tokio::process::Child`] does by default.
///
/// [`tokio::process::Child`]: https://docs.rs/tokio/latest/tokio/process/struct.Child.html
pub struct Child {
    /// The command's standard input, if it was
    /// [piped](crate::Command::stdin) or the command was found by id. Take
    /// it out to write to it: `child.stdin.take()`.
    pub stdin: Option<ChildStdin>,
    /// The command's standard output, unless it was set to
    /// [`Stdio::null`]. Take it out to read it:
    /// `child.stdout.take()`.
    pub stdout: Option<ChildStdout>,
    /// The command's standard error, unless it was set to
    /// [`Stdio::null`].
    pub stderr: Option<ChildStderr>,
    shared: Arc<Shared>,
}

struct Shared {
    client: SandboxClient,
    id: String,
    session_id: String,
    info: Mutex<CommandInfo>,
    stdin: Option<Arc<Stdin>>,
}

impl fmt::Debug for Child {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Child")
            .field("id", &self.shared.id)
            .field("session_id", &self.shared.session_id)
            .finish_non_exhaustive()
    }
}

impl Child {
    pub(super) fn new(
        client: SandboxClient,
        info: CommandInfo,
        stdin: Attach,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Self {
        let (session, id) = (info.session_id.clone(), info.id.clone());
        let logs = Logs::new(client.clone(), session.clone(), id.clone());
        let (stdout, stderr) = stdio::readers(logs, stdout, stderr);
        let stdin = (stdin != Attach::No).then(|| {
            let attached = stdin == Attach::Yes;
            Arc::new(Stdin::new(client.clone(), session, id, attached))
        });
        Self {
            stdin: stdin.clone().map(ChildStdin::new),
            stdout,
            stderr,
            shared: Arc::new(Shared {
                client,
                id: info.id.clone(),
                session_id: info.session_id.clone(),
                info: Mutex::new(info),
                stdin,
            }),
        }
    }

    /// The command id. Unlike a process id it is a string, and it stays
    /// valid after the command exits.
    pub fn id(&self) -> &str {
        &self.shared.id
    }

    /// What is known about the command, as of the last call on this handle.
    /// Sends nothing.
    pub fn info(&self) -> CommandInfo {
        lock(&self.shared.info).clone()
    }

    /// Waits for the command to exit. Returns at once, sending nothing, if
    /// it is already known to have exited.
    ///
    /// Like [`tokio::process::Child::wait`], it closes the command's stdin
    /// first, so a command reading it to the end can exit: the
    /// [`stdin`](Self::stdin) still in the `Child`, or one taken and
    /// dropped without being shut down. A [`ChildStdin`] still held
    /// elsewhere is left open.
    ///
    /// The request waits as long as the command runs; a broken connection
    /// is retried, and one cut after a long silence is sent again however
    /// many times it happens.
    ///
    /// Unlike [`tokio::process::Child::wait`], this also waits for the
    /// command's output to be closed: a command is not reported as exited
    /// while a process it started still holds its stdout or stderr open,
    /// even after the command's own process is gone. `sh -c 'sleep 60'`
    /// that is killed at once is waited for for the whole minute; with
    /// `exec sleep 60` there is no second process, and the wait returns.
    ///
    /// [`tokio::process::Child::wait`]: https://docs.rs/tokio/latest/tokio/process/struct.Child.html#method.wait
    pub fn wait(&mut self) -> impl Future<Output = Result<ExitStatus>> + Send + 'static + use<> {
        drop(self.stdin.take());
        Arc::clone(&self.shared).wait(true)
    }

    /// Whether the command has exited, without waiting: `None` while it runs.
    /// Sends a request unless it is already known to have exited.
    pub fn try_wait(
        &mut self,
    ) -> impl Future<Output = Result<Option<ExitStatus>>> + Send + 'static + use<> {
        let shared = Arc::clone(&self.shared);
        async move {
            if let Some(status) = lock(&shared.info).status() {
                return Ok(Some(status));
            }
            Ok(shared.refresh(false).await?.status())
        }
    }

    /// Closes the command's stdin as [`wait`](Self::wait) does, collects
    /// what is left of its output, then waits for it to exit. A stream that
    /// was taken from the [`Child`], or set to [`Stdio::null`], is empty in
    /// the [`Output`]. Like `wait`, it does not return while a process the
    /// command started holds its output open.
    ///
    /// The output is kept in memory, with no limit. A broken connection is
    /// reopened and the output continues where it stopped.
    pub async fn wait_with_output(mut self) -> Result<Output> {
        drop(self.stdin.take());
        self.shared.close_stdin().await?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        // Reading one stream queues the other, so one after the other loses
        // nothing.
        if let Some(mut pipe) = self.stdout.take() {
            while let Some(chunk) = pipe.chunk().await? {
                stdout.extend_from_slice(&chunk);
            }
        }
        if let Some(mut pipe) = self.stderr.take() {
            while let Some(chunk) = pipe.chunk().await? {
                stderr.extend_from_slice(&chunk);
            }
        }
        Ok(Output::new(self.wait().await?, stdout, stderr))
    }

    /// Sends `SIGKILL` and waits for the command to exit. A command that has
    /// already exited is not an error, as for [`std::process::Child::kill`].
    ///
    /// The signal reaches only the command's own process, and
    /// [`wait`](Self::wait) also waits for the command's output to be
    /// closed. If the command started other processes that outlive it and
    /// share its output, this does not return until they exit too: use
    /// [`start_kill`](Self::start_kill), which does not wait, when that
    /// may be the case.
    ///
    /// The command's stdin is not closed first, as there is no need.
    pub fn kill(&mut self) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let kill = self.start_kill();
        let wait = Arc::clone(&self.shared).wait(false);
        async move {
            kill.await?;
            wait.await.map(drop)
        }
    }

    /// Sends `SIGKILL` without waiting for the command to exit, which
    /// [`kill`](Self::kill) does. It reaches only the command's own
    /// process, not processes that it started.
    pub fn start_kill(&mut self) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        self.signal(Signal::Kill)
    }

    /// Sends `signal` to the command. A command that has already exited is
    /// not an error: nothing is sent once its exit is known.
    pub fn signal(
        &self,
        signal: Signal,
    ) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let shared = Arc::clone(&self.shared);
        async move {
            if lock(&shared.info).exit_code.is_some() {
                return Ok(());
            }
            let body = Map::from_iter([("signal".to_owned(), Value::from(signal.number()))]);
            let call = command_call(
                Method::POST,
                &shared.session_id,
                &[shared.id.as_str(), "kill"],
            )?
            .body(body);
            match shared.client.call::<CommandResponse>(call).await {
                Ok(response) => shared.apply(response.into_info()?).map(drop),
                Err(err) if err.code() == Some(EXITED) => {
                    match shared.refresh(false).await?.exit_code {
                        Some(_) => Ok(()),
                        None => Err(err),
                    }
                }
                Err(err) => Err(err),
            }
        }
    }
}

/// The `404` code for signalling a command that has exited.
const EXITED: &str = "command_not_found_or_exited";

impl Shared {
    async fn wait(self: Arc<Self>, close_stdin: bool) -> Result<ExitStatus> {
        if let Some(status) = lock(&self.info).status() {
            return Ok(status);
        }
        if close_stdin {
            self.close_stdin().await?;
        }
        let info = self.refresh(true).await?;
        info.status()
            .ok_or_else(|| Error::unexpected("waiting for a command returned no exit code"))
    }

    /// Closes stdin left open by a dropped [`ChildStdin`], unless the
    /// command is known to have exited.
    async fn close_stdin(&self) -> Result<()> {
        match &self.stdin {
            Some(stdin) if lock(&self.info).exit_code.is_none() => {
                Arc::clone(stdin).close_abandoned().await
            }
            _ => Ok(()),
        }
    }

    async fn refresh(&self, wait: bool) -> Result<CommandInfo> {
        let info = fetch(
            self.client.clone(),
            self.session_id.clone(),
            self.id.clone(),
            wait,
        )
        .await?;
        self.apply(info)
    }

    /// Records `info`, unless it is for another command or would forget an
    /// exit: a response sent before the exit was recorded must not clear it.
    fn apply(&self, info: CommandInfo) -> Result<CommandInfo> {
        if (&info.id, &info.session_id) != (&self.id, &self.session_id) {
            return Err(Error::unexpected(format!(
                "asked about command {:?} in session {:?}, got {:?} in {:?}",
                self.id, self.session_id, info.id, info.session_id
            )));
        }
        let mut known = lock(&self.info);
        if info.exit_code.is_some() || known.exit_code.is_none() {
            *known = info;
        }
        Ok(known.clone())
    }
}

/// `GET …/cmd/{id}`, waiting for an exit or not. Broken connections and the
/// API losing the sandbox's stream are retried, as for any read; a wait is
/// sent again after each cut for silence, however many there are.
pub(super) async fn fetch(
    client: SandboxClient,
    session: String,
    id: String,
    wait: bool,
) -> Result<CommandInfo> {
    let call = command_call(Method::GET, &session, &[id.as_str()])?
        .query("wait", if wait { "true" } else { "false" })
        .retries(Retries::Read);
    let response: CommandResponse = match wait {
        true => client.call_waiting(call).await?,
        false => client.call(call).await?,
    };
    response.into_info()
}
