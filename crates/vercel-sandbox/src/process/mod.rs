//! Commands: a process API shaped like `tokio::process`, written once over
//! the sandbox or session it runs in.

mod child;
mod command;
mod frames;
mod logs;
mod stdin;
mod stdio;
mod types;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http::Method;

pub use child::Child;
pub use command::Command;
pub(crate) use command::ResolveCwd;
pub use stdin::ChildStdin;
pub use stdio::{ChildStderr, ChildStdout, OutputStream, Stdio};
pub use types::{CommandInfo, ExitStatus, Output, Signal};

use crate::request::{ApiCall, STREAM_CLOSED, check_name};
use crate::{Error, Result, Sandbox, SandboxClient, Session};
use stdin::Attach;
use types::CommandsResponse;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where commands run: the sandbox's current session, resuming it if it has
/// stopped, or one pinned session; as the default account, or as the named
/// one ([`User`](crate::User)).
#[derive(Clone, Debug)]
pub(crate) enum Target {
    Sandbox(Sandbox),
    Session(Session),
    User(Box<Target>, Arc<Account>),
}

/// The account a [`Target::User`] runs as, and its home as looked up in the
/// last session it was used in.
#[derive(Debug)]
pub(crate) struct Account {
    pub(crate) name: String,
    /// The session and the home found in it.
    home: Mutex<Option<(String, String)>>,
}

impl Account {
    pub(crate) fn new(name: String) -> Self {
        Self {
            name,
            home: Mutex::new(None),
        }
    }

    /// Looks the account up in `session` unless it already was: a missing
    /// one is [`Error::NoSuchUser`].
    async fn resolve(&self, target: &Target, session: String) -> Result<()> {
        if lock(&self.home)
            .as_ref()
            .is_some_and(|(seen, _)| *seen == session)
        {
            return Ok(());
        }
        let home = crate::user::home(target, &self.name, session.clone()).await?;
        *lock(&self.home) = Some((session, home));
        Ok(())
    }
}

impl Target {
    pub(crate) fn client(&self) -> &SandboxClient {
        match self {
            Self::Sandbox(sandbox) => sandbox.client(),
            Self::Session(session) => session.client(),
            Self::User(target, _) => target.client(),
        }
    }

    /// The account commands run as, if not the default one.
    pub(crate) fn user(&self) -> Option<&str> {
        match self {
            Self::User(_, account) => Some(&account.name),
            _ => None,
        }
    }

    /// The account's home, once it has been looked up.
    pub(crate) fn home(&self) -> Option<String> {
        match self {
            Self::User(_, account) => lock(&account.home).as_ref().map(|(_, home)| home.clone()),
            _ => None,
        }
    }

    /// The working directory of the target's session, as last seen. A
    /// sandbox's own `cwd` is only the fallback: the server resolves reads
    /// and commands against the session's.
    pub(crate) fn cwd(&self) -> Option<String> {
        match self {
            Self::Sandbox(sandbox) => {
                let info = sandbox.info();
                info.session.and_then(|session| session.cwd).or(info.cwd)
            }
            Self::Session(session) => session.info().cwd,
            Self::User(target, _) => target.cwd(),
        }
    }

    /// Runs `op` on the target's session:
    /// - a `Sandbox` target: on its current session, or a resumed one, with
    ///   [`Sandbox::with_session`];
    /// - a `Session` target: on that session;
    /// - a `User` target: as its inner one, once the account has been
    ///   looked up in the session.
    pub(crate) async fn with_session<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        match self {
            Self::User(target, account) => {
                let op = &op;
                let resolved = move |session: String| async move {
                    account.resolve(target, session.clone()).await?;
                    op(session).await
                };
                target.in_session(resolved).await
            }
            _ => self.in_session(op).await,
        }
    }

    /// [`with_session`](Self::with_session) without looking accounts up,
    /// which would nest a new closure type at each level.
    async fn in_session<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        match self {
            Self::Sandbox(sandbox) => sandbox.with_session(op).await,
            Self::Session(session) => op(session.id().to_owned()).await,
            Self::User(target, _) => Box::pin(target.in_session(op)).await,
        }
    }
}

/// `…/sessions/{session}/cmd` followed by `rest`.
fn command_call(method: Method, session: &str, rest: &[&str]) -> Result<ApiCall> {
    check_name(session, "session id")?;
    for segment in rest {
        check_name(segment, "command id")?;
    }
    let segments = ["v2", "sandboxes", "sessions", session, "cmd"]
        .into_iter()
        .chain(rest.iter().copied());
    Ok(ApiCall::new(method, segments))
}

/// `true` for a broken stream worth reading again: a transport failure, a
/// truncated stream, or the API losing its connection to the sandbox.
fn is_broken_stream(err: &Error) -> bool {
    match err {
        Error::Http(err) => vercel_core::retry::is_transient(err),
        Error::Truncated(_) => true,
        Error::Stream { code, .. } => code == STREAM_CLOSED,
        _ => false,
    }
}

async fn find_child(target: Target, id: String) -> Result<Child> {
    let client = target.client().clone();
    let info = target
        .with_session(|session| child::fetch(client.clone(), session, id.clone(), false))
        .await?;
    Ok(Child::new(
        client,
        info,
        Attach::Unknown,
        Stdio::piped(),
        Stdio::piped(),
    ))
}

async fn list_children(target: Target) -> Result<Vec<Child>> {
    let client = target.client().clone();
    let commands = target
        .with_session(|session| {
            let client = client.clone();
            async move {
                let call = command_call(Method::GET, &session, &[])?;
                let response: CommandsResponse = client.call(call).await?;
                Ok(response.commands)
            }
        })
        .await?;
    Ok(commands
        .into_iter()
        .map(|wire| {
            let (stdout, stderr) = (Stdio::piped(), Stdio::piped());
            Child::new(client.clone(), wire.into(), Attach::Unknown, stdout, stderr)
        })
        .collect())
}

impl Sandbox {
    /// A command running `program` in the sandbox, to configure and then
    /// run with [`output`](Command::output), [`status`](Command::status) or
    /// [`spawn`](Command::spawn). A stopped sandbox is resumed first.
    pub fn command(&self, program: impl Into<String>) -> Command {
        Command::new(Target::Sandbox(self.clone()), program.into())
    }

    /// The command with id `id` in the current session, running or not.
    /// A stopped sandbox is resumed first, starting a new session, and ids
    /// belong to the session they ran in; reach an earlier session's
    /// commands through its [`Session`], as from
    /// [`SandboxClient::session`].
    pub fn child(&self, id: &str) -> impl Future<Output = Result<Child>> + Send + 'static + use<> {
        find_child(Target::Sandbox(self.clone()), id.to_owned())
    }

    /// Every command started in the current session, running or not.
    /// A stopped sandbox is resumed first, so this lists the new session's
    /// commands; list an earlier session's with [`Session::children`].
    pub fn children(&self) -> impl Future<Output = Result<Vec<Child>>> + Send + 'static + use<> {
        list_children(Target::Sandbox(self.clone()))
    }
}

impl Session {
    /// A command running `program` in this session, to configure and then
    /// run with [`output`](Command::output), [`status`](Command::status) or
    /// [`spawn`](Command::spawn).
    pub fn command(&self, program: impl Into<String>) -> Command {
        Command::new(Target::Session(self.clone()), program.into())
    }

    /// The command with id `id` in this session, running or not.
    pub fn child(&self, id: &str) -> impl Future<Output = Result<Child>> + Send + 'static + use<> {
        find_child(Target::Session(self.clone()), id.to_owned())
    }

    /// Every command started in this session, running or not.
    pub fn children(&self) -> impl Future<Output = Result<Vec<Child>>> + Send + 'static + use<> {
        list_children(Target::Session(self.clone()))
    }
}
