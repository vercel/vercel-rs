//! Command metadata, exit statuses, signals, and their wire format.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

/// A command in a session, as of when it was last seen.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommandInfo {
    /// The command id, unique within its session.
    pub id: String,
    /// The program.
    pub name: String,
    /// Its arguments, not including the program.
    pub args: Vec<String>,
    /// The directory it runs in. For a [`User`](crate::User)'s command, as
    /// it was resolved against the account's home, such as `/home/alice/proj`.
    pub cwd: String,
    /// The session it runs in.
    pub session_id: String,
    /// When it started.
    pub started_at: SystemTime,
    /// Its exit code, once it has exited.
    pub exit_code: Option<i32>,
    /// The program and its arguments as the API reports them, including the
    /// `sudo` wrapper that `name` and `args` leave out.
    wire_argv: Vec<String>,
}

impl CommandInfo {
    /// A running command with no arguments. For test doubles: the client
    /// builds these from responses.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        cwd: impl Into<String>,
        session_id: impl Into<String>,
        started_at: SystemTime,
    ) -> Self {
        let name = name.into();
        Self {
            id: id.into(),
            wire_argv: vec![name.clone()],
            name,
            args: Vec::new(),
            cwd: cwd.into(),
            session_id: session_id.into(),
            started_at,
            exit_code: None,
        }
    }

    /// How it exited, or `None` while it runs.
    pub fn status(&self) -> Option<ExitStatus> {
        self.exit_code.map(ExitStatus::from_code)
    }
}

/// How a command exited: its exit code.
///
/// Unlike [`std::process::ExitStatus`], the code is always known. A command
/// ended by a signal reports what its shell would, `128` plus the signal
/// number: `137` after [`Signal::Kill`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExitStatus(i32);

impl ExitStatus {
    /// The status of a command that exited with `code`.
    pub const fn from_code(code: i32) -> Self {
        Self(code)
    }

    /// `true` if the command exited with code 0.
    pub const fn success(self) -> bool {
        self.0 == 0
    }

    /// The exit code.
    pub const fn code(self) -> i32 {
        self.0
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exit status: {}", self.0)
    }
}

/// The result of [`Command::output`](crate::Command::output): how the
/// command exited and everything it wrote, byte for byte.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Output {
    /// How it exited.
    pub status: ExitStatus,
    /// What it wrote to stdout.
    pub stdout: Vec<u8>,
    /// What it wrote to stderr.
    pub stderr: Vec<u8>,
}

impl Output {
    /// An output with these parts.
    pub fn new(status: ExitStatus, stdout: Vec<u8>, stderr: Vec<u8>) -> Self {
        Self {
            status,
            stdout,
            stderr,
        }
    }
}

/// Output as text where it is UTF-8, as [`std::process::Output`] prints it.
impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn bytes(data: &[u8]) -> Box<dyn fmt::Debug + '_> {
            match std::str::from_utf8(data) {
                Ok(text) => Box::new(text),
                Err(_) => Box::new(data),
            }
        }
        f.debug_struct("Output")
            .field("status", &self.status)
            .field("stdout", &bytes(&self.stdout))
            .field("stderr", &bytes(&self.stderr))
            .finish()
    }
}

/// A Linux signal, sent with [`Child::signal`](crate::Child::signal).
///
/// The numbers are Linux's on x86 and ARM, whatever the client runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[repr(u8)]
pub enum Signal {
    /// `SIGHUP`, 1.
    Hup = 1,
    /// `SIGINT`, 2.
    Int = 2,
    /// `SIGQUIT`, 3.
    Quit = 3,
    /// `SIGILL`, 4.
    Ill = 4,
    /// `SIGTRAP`, 5.
    Trap = 5,
    /// `SIGABRT`, 6.
    Abrt = 6,
    /// `SIGBUS`, 7.
    Bus = 7,
    /// `SIGFPE`, 8.
    Fpe = 8,
    /// `SIGKILL`, 9: ends the process at once.
    Kill = 9,
    /// `SIGUSR1`, 10.
    Usr1 = 10,
    /// `SIGSEGV`, 11.
    Segv = 11,
    /// `SIGUSR2`, 12.
    Usr2 = 12,
    /// `SIGPIPE`, 13.
    Pipe = 13,
    /// `SIGALRM`, 14.
    Alrm = 14,
    /// `SIGTERM`, 15: asks the process to exit.
    Term = 15,
    /// `SIGSTKFLT`, 16.
    Stkflt = 16,
    /// `SIGCHLD`, 17.
    Chld = 17,
    /// `SIGCONT`, 18.
    Cont = 18,
    /// `SIGSTOP`, 19.
    Stop = 19,
    /// `SIGTSTP`, 20.
    Tstp = 20,
    /// `SIGTTIN`, 21.
    Ttin = 21,
    /// `SIGTTOU`, 22.
    Ttou = 22,
    /// `SIGURG`, 23.
    Urg = 23,
    /// `SIGXCPU`, 24.
    Xcpu = 24,
    /// `SIGXFSZ`, 25.
    Xfsz = 25,
    /// `SIGVTALRM`, 26.
    Vtalrm = 26,
    /// `SIGPROF`, 27.
    Prof = 27,
    /// `SIGWINCH`, 28.
    Winch = 28,
    /// `SIGIO`, 29.
    Io = 29,
    /// `SIGPWR`, 30.
    Pwr = 30,
    /// `SIGSYS`, 31.
    Sys = 31,
}

impl Signal {
    /// The signal's Linux number, as sent on the wire.
    pub const fn number(self) -> u8 {
        self as u8
    }
}

// --- wire format -------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireCommand {
    id: String,
    name: String,
    args: Vec<String>,
    cwd: String,
    session_id: String,
    #[serde(default)]
    exit_code: Option<i32>,
    started_at: u64,
}

/// What a `sudo` command runs under, before its program. The sandbox runs
/// it as `sudo <program>`, and `sudo` cannot pass a `SIGKILL` on: without
/// this, a kill or `timeout` ends `sudo` and leaves the command running.
pub(crate) const SUDO_WRAPPER: [&str; 4] = ["setpriv", "--pdeathsig", "KILL", "--"];

/// The program and arguments in `argv`, with [`SUDO_WRAPPER`] taken off, as
/// the command was given.
fn unwrap_sudo(argv: &[String]) -> (String, Vec<String>) {
    let wrapped =
        argv.len() > SUDO_WRAPPER.len() && argv.iter().zip(SUDO_WRAPPER).all(|(arg, w)| arg == w);
    let argv = match wrapped {
        true => &argv[SUDO_WRAPPER.len()..],
        false => argv,
    };
    (argv[0].clone(), argv[1..].to_vec())
}

impl From<WireCommand> for CommandInfo {
    fn from(wire: WireCommand) -> Self {
        let mut wire_argv = vec![wire.name];
        wire_argv.extend(wire.args);
        let (name, args, cwd) = match crate::user::unwrap(&wire_argv[0], &wire_argv[1..]) {
            Some(given) => (given.name, given.args, given.cwd),
            None => {
                let (name, args) = unwrap_sudo(&wire_argv);
                (name, args, wire.cwd)
            }
        };
        Self {
            id: wire.id,
            name,
            args,
            cwd,
            session_id: wire.session_id,
            started_at: UNIX_EPOCH
                .checked_add(Duration::from_millis(wire.started_at))
                .unwrap_or(UNIX_EPOCH),
            exit_code: wire.exit_code,
            wire_argv,
        }
    }
}

/// `{"command": {...}}`.
#[derive(Deserialize)]
pub(crate) struct CommandResponse {
    #[serde(default)]
    command: Option<WireCommand>,
}

impl CommandResponse {
    pub(crate) fn into_info(self) -> crate::Result<CommandInfo> {
        self.command
            .map(CommandInfo::from)
            .ok_or_else(|| crate::Error::unexpected("the response has no `command`"))
    }
}

/// `{"commands": [...]}`.
#[derive(Deserialize)]
pub(crate) struct CommandsResponse {
    pub(crate) commands: Vec<WireCommand>,
}
