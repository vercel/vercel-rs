//! [`Child`]: a command that has started.

use std::fmt;
use std::sync::{Arc, Mutex};

use http::Method;
use serde_json::{Map, Value};

use super::types::CommandResponse;
use super::{CommandInfo, ExitStatus, Signal, command_call, lock};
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
    shared: Arc<Shared>,
}

struct Shared {
    client: SandboxClient,
    id: String,
    session_id: String,
    info: Mutex<CommandInfo>,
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
    pub(crate) fn new(client: SandboxClient, info: CommandInfo) -> Self {
        Self {
            shared: Arc::new(Shared {
                client,
                id: info.id.clone(),
                session_id: info.session_id.clone(),
                info: Mutex::new(info),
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
    /// The request waits as long as the command runs; a broken connection
    /// is retried.
    pub fn wait(&mut self) -> impl Future<Output = Result<ExitStatus>> + Send + 'static + use<> {
        let shared = Arc::clone(&self.shared);
        async move {
            if let Some(status) = lock(&shared.info).status() {
                return Ok(status);
            }
            let info = shared.refresh(true).await?;
            info.status()
                .ok_or_else(|| Error::unexpected("waiting for a command returned no exit code"))
        }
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

    /// Sends `SIGKILL` and waits for the command to exit. A command that has
    /// already exited is not an error, as for [`std::process::Child::kill`].
    pub fn kill(&mut self) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let kill = self.start_kill();
        let wait = self.wait();
        async move {
            kill.await?;
            wait.await.map(drop)
        }
    }

    /// Sends `SIGKILL` without waiting for the command to exit.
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
/// API losing the sandbox's stream are retried, as for any read.
pub(super) async fn fetch(
    client: SandboxClient,
    session: String,
    id: String,
    wait: bool,
) -> Result<CommandInfo> {
    let mut call = command_call(Method::GET, &session, &[id.as_str()])?
        .query("wait", if wait { "true" } else { "false" })
        .retries(Retries::Read);
    if wait {
        call = call.no_timeout();
    }
    let response: CommandResponse = client.call(call).await?;
    response.into_info()
}
