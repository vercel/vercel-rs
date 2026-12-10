//! [`Command`], and running one to completion over one streamed request.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http::Method;
use serde_json::{Map, Value};

use super::frames::{Frame, FrameDecoder};
use super::logs::{Logs, Pipe};
use super::stdin::Attach;
use super::stdio::Stdio;
use super::types::{CommandResponse, SUDO_WRAPPER};
use super::{
    Child, CommandInfo, ExitStatus, Output, Target, child, command_call, is_broken_stream,
};
use crate::request::Retries;
use crate::{Error, Result, SandboxClient, user};

/// A command to run in a sandbox, shaped like [`tokio::process::Command`].
///
/// Created by [`Sandbox::command`](crate::Sandbox::command) or
/// [`Session::command`](crate::Session::command). Set arguments and options,
/// then run it with [`output`](Self::output), [`status`](Self::status) or
/// [`spawn`](Self::spawn); one `Command` can be run any number of times.
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// let output = sandbox
///     .command("sh")
///     .args(["-c", "echo $GREETING; ls missing"])
///     .env("GREETING", "hello")
///     .output()
///     .await?;
/// assert_eq!(output.stdout, b"hello\n");
/// assert!(!output.status.success());
/// # Ok(()) }
/// ```
///
/// The program is not run through a shell: to use shell syntax, run `sh`
/// with `-c` as above.
///
/// [`tokio::process::Command`]: https://docs.rs/tokio/latest/tokio/process/struct.Command.html
#[derive(Clone)]
pub struct Command {
    target: Target,
    program: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    sudo: bool,
    kill_after: Option<Duration>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
    resolve_cwd: Option<ResolveCwd>,
    output_limit: Option<usize>,
}

/// Works out the directory to run in when a request is about to be sent, so
/// a resume that changes the session's directory is seen.
pub(crate) type ResolveCwd = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Environment values are often secrets: only their names are printed.
impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("target", &self.target)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("sudo", &self.sudo)
            .field("kill_after", &self.kill_after)
            .field("stdin", &self.stdin)
            .field("stdout", &self.stdout)
            .field("stderr", &self.stderr)
            .field("resolve_cwd", &self.resolve_cwd.is_some())
            .field("output_limit", &self.output_limit)
            .finish()
    }
}

impl Command {
    pub(crate) fn new(target: Target, program: String) -> Self {
        Self {
            target,
            program,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            sudo: false,
            kill_after: None,
            stdin: Stdio::null(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
            resolve_cwd: None,
            output_limit: None,
        }
    }

    /// Has `resolve` give the directory for each attempt, in place of
    /// [`current_dir`](Self::current_dir).
    pub(crate) fn resolve_cwd(&mut self, resolve: ResolveCwd) -> &mut Self {
        self.resolve_cwd = Some(resolve);
        self
    }

    /// `body` with the directory for this attempt, if it is resolved late.
    /// For a command run as a user, whose account `target` has looked up by
    /// now, it goes in the helper's arguments, resolved against the home.
    fn with_cwd(
        resolve: Option<&ResolveCwd>,
        target: &Target,
        wrapped: bool,
        body: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut body = body.clone();
        let cwd = resolve.and_then(|resolve| resolve());
        match body.get_mut("args") {
            Some(Value::Array(args)) if wrapped => {
                let given = cwd.or_else(|| args[user::CWD_ARG].as_str().map(str::to_owned));
                let home = target.home().unwrap_or_default();
                args[user::CWD_ARG] = user::in_home(&home, &given.unwrap_or_default()).into();
            }
            _ => {
                if let Some(cwd) = cwd {
                    body.insert("cwd".into(), cwd.into());
                }
            }
        }
        body
    }

    /// The account this command runs as through the user helper, if any.
    fn wrapped_user(&self) -> Option<&str> {
        self.target.user().filter(|_| !self.sudo)
    }

    /// Adds an argument.
    pub fn arg(&mut self, arg: impl Into<String>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    /// Adds arguments.
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets an environment variable, on top of the session's environment.
    pub fn env(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Sets environment variables, on top of the session's environment.
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env
            .extend(vars.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// The directory to run in, instead of the session's
    /// ([`SessionInfo::cwd`](crate::SessionInfo::cwd)).
    pub fn current_dir(&mut self, dir: impl Into<String>) -> &mut Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Runs the command as root, under `setpriv --pdeathsig KILL` so that
    /// [`Child::kill`] and [`kill_after`](Self::kill_after), which end the
    /// `sudo` the sandbox starts, end the command too. [`CommandInfo`] shows
    /// the command as given, and the wrapper only in its `Debug` output. For
    /// a [`User`](crate::User)'s command, as root instead of the account, as
    /// from the sandbox.
    pub fn sudo(&mut self, sudo: bool) -> &mut Self {
        self.sudo = sudo;
        self
    }

    /// Has the sandbox kill the command with `SIGKILL` if it is still running
    /// this long after it started, rounded up to whole milliseconds and at
    /// least one. The client is not involved: it happens even if nothing
    /// waits for the command.
    pub fn kill_after(&mut self, after: Duration) -> &mut Self {
        self.kill_after = Some(after);
        self
    }

    /// What [`spawn`](Self::spawn) gives the command as standard input:
    /// [`Stdio::null`], the default, for none, or [`Stdio::piped`] to write
    /// it through [`Child::stdin`].
    ///
    /// [`output`](Self::output) and [`status`](Self::status) give the
    /// command none, as tokio's do by default: to feed a command input,
    /// spawn it, write to its stdin and call
    /// [`Child::wait_with_output`].
    pub fn stdin(&mut self, stdin: Stdio) -> &mut Self {
        self.stdin = stdin;
        self
    }

    /// What [`spawn`](Self::spawn) does with the command's standard output:
    /// [`Stdio::piped`], the default, to read it from
    /// [`Child::stdout`], or [`Stdio::null`] to discard it. A piped stream
    /// costs nothing until it is read.
    ///
    /// [`output`](Self::output) always collects both streams and
    /// [`status`](Self::status) always discards them.
    pub fn stdout(&mut self, stdout: Stdio) -> &mut Self {
        self.stdout = stdout;
        self
    }

    /// What [`spawn`](Self::spawn) does with the command's standard error;
    /// see [`stdout`](Self::stdout).
    pub fn stderr(&mut self, stderr: Stdio) -> &mut Self {
        self.stderr = stderr;
        self
    }

    /// Caps what [`output`](Self::output) keeps: once stdout and stderr
    /// together pass `limit` bytes, it stops reading and fails with
    /// [`Error::ResponseTooLarge`]. The command is not killed; pair this
    /// with [`kill_after`](Self::kill_after) to bound how long it runs.
    /// Output read through [`spawn`](Self::spawn) is not capped.
    pub fn output_limit(&mut self, limit: usize) -> &mut Self {
        self.output_limit = Some(limit);
        self
    }

    /// Runs the command, waits for it to exit and collects everything it
    /// writes to stdout and stderr, exactly as written.
    ///
    /// All of the output is kept in memory, with no limit unless one is set
    /// with [`output_limit`](Self::output_limit): for a command that may
    /// write a lot, set one, use [`status`](Self::status), or redirect its
    /// output to a file in the sandbox.
    ///
    /// This is usually one request, which streams the output as it is
    /// written. If it breaks after the command started, the command is not
    /// started again: the rest of the output is read from the command's
    /// logs, and a second request waits for it to exit. If that fails too,
    /// the error is [`Error::Interrupted`], and the command may still be
    /// running.
    pub fn output(&self) -> impl Future<Output = Result<Output>> + Send + 'static + use<> {
        let run = self.run(true);
        async move {
            let (info, stdout, stderr) = run.await?;
            Ok(Output::new(status_of(&info)?, stdout, stderr))
        }
    }

    /// Runs the command and waits for it to exit, discarding its output.
    /// Otherwise the same as [`output`](Self::output); if the stream breaks,
    /// only the wait follows.
    pub fn status(&self) -> impl Future<Output = Result<ExitStatus>> + Send + 'static + use<> {
        let run = self.run(false);
        async move { status_of(&run.await?.0) }
    }

    /// Starts the command and returns once it has started. Its output is
    /// read from [`Child::stdout`] and [`Child::stderr`], and its input, if
    /// [piped](Self::stdin), written to [`Child::stdin`].
    ///
    /// Nothing stops the command when the [`Child`] is dropped: it runs
    /// until it exits, is killed, or its session stops.
    pub fn spawn(&self) -> impl Future<Output = Result<Child>> + Send + 'static + use<> {
        let target = self.target.clone();
        let body = self.body(false);
        let resolve = self.resolve_cwd.clone();
        let wrapped = self.wrapped_user().is_some();
        let (stdout, stderr) = (self.stdout, self.stderr);
        let stdin = match self.stdin == Stdio::piped() {
            true => Attach::Yes,
            false => Attach::No,
        };
        async move {
            let body = body?;
            let client = target.client().clone();
            let info = target
                .with_session(|session| {
                    let body = Self::with_cwd(resolve.as_ref(), &target, wrapped, &body);
                    start(client.clone(), session, body)
                })
                .await?;
            Ok(Child::new(client, info, stdin, stdout, stderr))
        }
    }

    fn run(
        &self,
        capture: bool,
    ) -> impl Future<Output = Result<(CommandInfo, Vec<u8>, Vec<u8>)>> + Send + 'static + use<>
    {
        let target = self.target.clone();
        let body = self.body(true);
        let resolve = self.resolve_cwd.clone();
        let limit = self.output_limit;
        let wrapped = self.wrapped_user().is_some();
        async move {
            let body = body?;
            let client = target.client().clone();
            target
                .with_session(|session| {
                    let body = Self::with_cwd(resolve.as_ref(), &target, wrapped, &body);
                    run(client.clone(), session, body, capture, limit)
                })
                .await
        }
    }

    /// [`output`](Self::output) in `session`, without resuming: for a call
    /// that must follow another in the same session.
    pub(crate) fn output_in(
        &self,
        session: String,
    ) -> impl Future<Output = Result<Output>> + Send + 'static + use<> {
        let target = self.target.clone();
        let body = self.body(true);
        let resolve = self.resolve_cwd.clone();
        let limit = self.output_limit;
        let wrapped = self.wrapped_user().is_some();
        async move {
            let body = Self::with_cwd(resolve.as_ref(), &target, wrapped, &body?);
            let client = target.client().clone();
            let (info, stdout, stderr) = run(client, session, body, true, limit).await?;
            Ok(Output::new(status_of(&info)?, stdout, stderr))
        }
    }

    fn body(&self, streamed: bool) -> Result<Map<String, Value>> {
        if self.program.is_empty() {
            return Err(Error::invalid_input("the program to run is empty"));
        }
        let mut body = Map::new();
        match self.wrapped_user() {
            Some(user) => {
                let cwd = self.cwd.as_deref().unwrap_or_default();
                let args = user::run_args(user, cwd, &self.program, &self.args);
                body.insert("command".into(), "python3".into());
                body.insert("args".into(), args.into());
            }
            None => {
                let (program, args) = match self.sudo {
                    true => {
                        let mut args: Vec<String> =
                            SUDO_WRAPPER[1..].iter().map(|&s| s.into()).collect();
                        args.push(self.program.clone());
                        args.extend(self.args.iter().cloned());
                        (SUDO_WRAPPER[0], args)
                    }
                    false => (self.program.as_str(), self.args.clone()),
                };
                body.insert("command".into(), program.into());
                body.insert("args".into(), args.into());
                if let Some(cwd) = &self.cwd {
                    body.insert("cwd".into(), cwd.as_str().into());
                }
            }
        }
        if !self.env.is_empty() {
            let wrapped = self.wrapped_user().is_some();
            let env: Map<String, Value> = self
                .env
                .iter()
                .map(|(key, value)| {
                    let key = if wrapped {
                        user::env_name(key)
                    } else {
                        key.clone()
                    };
                    (key, Value::from(value.as_str()))
                })
                .collect();
            body.insert("env".into(), env.into());
        }
        body.insert(
            "sudo".into(),
            (self.sudo || self.target.user().is_some()).into(),
        );
        if let Some(after) = self.kill_after {
            let millis = u64::try_from(after.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX);
            body.insert("timeout".into(), millis.max(1).into());
        }
        if streamed {
            body.insert("wait".into(), true.into());
            body.insert("logs".into(), true.into());
        } else if self.stdin == Stdio::piped() {
            body.insert("attachStdin".into(), true.into());
        }
        Ok(body)
    }
}

fn status_of(info: &CommandInfo) -> Result<ExitStatus> {
    info.status()
        .ok_or_else(|| Error::unexpected("the command's final record has no exit code"))
}

// @lat: [[sandbox#Wire Protocol#Commands]]
/// Starts a command without waiting for it. The request is retried only
/// when it cannot have reached the API, so the command never starts twice.
async fn start(
    client: SandboxClient,
    session: String,
    body: Map<String, Value>,
) -> Result<CommandInfo> {
    let call = command_call(Method::POST, &session, &[])?
        .body(body)
        .retries(Retries::Unsent);
    let response: CommandResponse = client.call(call).await?;
    response.into_info()
}

/// Runs a command over the streamed `POST …/cmd?wait=true&logs=true`. A
/// stream that breaks after the command started is followed up by the
/// command's logs and a waiting `GET`.
async fn run(
    client: SandboxClient,
    session: String,
    body: Map<String, Value>,
    capture: bool,
    limit: Option<usize>,
) -> Result<(CommandInfo, Vec<u8>, Vec<u8>)> {
    let call = command_call(Method::POST, &session, &[])?
        .query("wait", "true")
        .query("logs", "true")
        .body(body)
        .retries(Retries::Never);
    let mut response = client.open_stream(call).await?;

    let mut run = Run {
        capture,
        limit,
        ..Run::default()
    };
    let mut decoder = FrameDecoder::default();
    let result = async {
        while let Some(chunk) = response.chunk().await? {
            decoder.push(&chunk);
            while let Some(frame) = decoder.next_frame()? {
                run.frame(frame)?;
                if run.last.is_some() {
                    return Ok(());
                }
            }
        }
        decoder.finish()
    }
    .await;
    if let Err(err) = result.and_then(|()| run.finished()) {
        let Some(started) = run.running().cloned().filter(|_| is_broken_stream(&err)) else {
            return Err(err);
        };
        drop(response);
        return run.follow(client, &started).await.map_err(|err| match err {
            Error::ResponseTooLarge { .. } => err,
            err => Error::Interrupted {
                command_id: started.id,
                session_id: started.session_id,
                source: Box::new(err),
            },
        });
    }
    run.into_result()
}

/// The state of a run stream: its command record, the output, then the
/// record with the exit code, after which the stream is not read. Anything
/// out of that order is malformed.
#[derive(Default)]
struct Run {
    capture: bool,
    limit: Option<usize>,
    initial: Option<CommandInfo>,
    last: Option<CommandInfo>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Run {
    /// The command, once it has started and until it has exited.
    fn running(&self) -> Option<&CommandInfo> {
        self.initial.as_ref().filter(|_| self.last.is_none())
    }

    /// Records the command record that starts the run, or then the one that
    /// ends it.
    fn record(&mut self, info: CommandInfo) -> Result<()> {
        match &self.initial {
            None => self.initial = Some(info),
            Some(initial) => {
                if (&info.id, &info.session_id) != (&initial.id, &initial.session_id) {
                    return Err(Error::unexpected(format!(
                        "the command stream for {:?} ended with a record for {:?}",
                        initial.id, info.id
                    )));
                }
                self.last = Some(info);
            }
        }
        Ok(())
    }

    fn frame(&mut self, frame: Frame) -> Result<()> {
        let malformed = |what: &str| {
            Err(Error::unexpected(format!(
                "malformed command stream: {what}"
            )))
        };
        match frame {
            Frame::Command(record) => self.record(record.decode()?)?,
            Frame::Stdout(_) | Frame::Stderr(_) if self.initial.is_none() => {
                return malformed("output before the command record");
            }
            Frame::Stdout(data) if self.capture => {
                self.check_limit(data.len())?;
                self.stdout.extend_from_slice(&data);
            }
            Frame::Stderr(data) if self.capture => {
                self.check_limit(data.len())?;
                self.stderr.extend_from_slice(&data);
            }
            Frame::Stdout(_) | Frame::Stderr(_) => {}
            Frame::Error { code, message } => return Err(Error::Stream { code, message }),
            Frame::Other => return malformed("an item of an unknown type"),
        }
        Ok(())
    }

    /// Finishes a run whose stream broke after `started`: the rest of the
    /// output from the logs, from where the stream stopped, then the exit
    /// from a waiting `GET`.
    async fn follow(
        mut self,
        client: SandboxClient,
        started: &CommandInfo,
    ) -> Result<(CommandInfo, Vec<u8>, Vec<u8>)> {
        let (session, id) = (started.session_id.clone(), started.id.clone());
        if self.capture {
            let delivered = [self.stdout.len() as u64, self.stderr.len() as u64];
            let mut logs = Logs::after(client.clone(), session.clone(), id.clone(), delivered);
            while let Some((pipe, data)) = logs.next().await? {
                self.frame(match pipe {
                    Pipe::Stdout => Frame::Stdout(data),
                    Pipe::Stderr => Frame::Stderr(data),
                })?;
            }
        }
        self.record(child::fetch(client, session, id, true).await?)?;
        self.into_result()
    }

    fn check_limit(&self, more: usize) -> Result<()> {
        match self.limit {
            Some(limit) if self.stdout.len() + self.stderr.len() + more > limit => {
                Err(Error::ResponseTooLarge { limit })
            }
            _ => Ok(()),
        }
    }

    fn finished(&self) -> Result<()> {
        match (&self.initial, &self.last) {
            (None, _) => Err(Error::unexpected(
                "the command stream has no command record",
            )),
            (Some(_), None) => Err(Error::Truncated(
                "the command stream ended before the command exited".into(),
            )),
            (Some(_), Some(_)) => Ok(()),
        }
    }

    fn into_result(self) -> Result<(CommandInfo, Vec<u8>, Vec<u8>)> {
        let last = self
            .last
            .ok_or_else(|| Error::unexpected("the command stream has no final record"))?;
        Ok((last, self.stdout, self.stderr))
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use bytes::Bytes;

    use super::*;

    #[test]
    fn output_past_the_limit_is_too_large() {
        let mut run = Run {
            capture: true,
            limit: Some(4),
            initial: Some(CommandInfo::new(
                "cmd",
                "ls",
                "/",
                "s",
                SystemTime::UNIX_EPOCH,
            )),
            ..Run::default()
        };
        run.frame(Frame::Stdout(Bytes::from_static(b"ab"))).unwrap();
        run.frame(Frame::Stderr(Bytes::from_static(b"cd"))).unwrap();
        let err = run
            .frame(Frame::Stdout(Bytes::from_static(b"e")))
            .unwrap_err();
        assert!(matches!(err, Error::ResponseTooLarge { limit: 4 }), "{err}");
    }
}
