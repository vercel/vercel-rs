//! Users: commands and file calls run as a Linux account in the sandbox.

use std::sync::Arc;

use crate::fs::Fs;
use crate::process::{Account, Command, Target};
use crate::{Error, Result, Sandbox, Session};

/// The helper that runs a command, or places uploaded files, as an
/// account: `python3 -I -S -c <RUN> <op> <user> <cwd> …`, sent with `sudo`.
pub(crate) const RUN: &str = include_str!("run.py");

/// The interpreter arguments before [`RUN`].
const PYTHON: [&str; 3] = ["-I", "-S", "-c"];

/// Where the working directory goes in a wrapped command's arguments.
pub(crate) const CWD_ARG: usize = 6;

/// The variables [`RUN`] sets from the account unless the command does.
/// `sudo` resets them, so a command's own are sent as [`GIVEN`] and these.
const ACCOUNT_VARS: [&str; 4] = ["HOME", "USER", "LOGNAME", "SHELL"];

/// The prefix of a command's own [`ACCOUNT_VARS`], as sent.
const GIVEN: &str = "VERCEL_SANDBOX_USER_";

/// A Linux account in a sandbox, whose commands and file calls run as it.
/// Created by [`Sandbox::user`], [`Sandbox::create_user`] or their
/// [`Session`] counterparts.
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// let alice = sandbox.create_user("alice").await?;
/// let output = alice.command("whoami").output().await?;
/// assert_eq!(output.stdout, b"alice\n");
/// alice.fs().write("notes.txt", "hi").await?; // in /home/alice
/// # Ok(()) }
/// ```
///
/// A command runs with the account's ids and groups, and its `HOME`,
/// `USER`, `LOGNAME` and `SHELL` unless the command sets them, in the
/// account's home or a [`current_dir`](Command::current_dir) resolved
/// against it. [`sudo(true)`](Command::sudo) runs it as root instead, as
/// from the sandbox. Signals, kills and exit statuses work as for any
/// command.
///
/// Every [`Fs`] call is made as the account, so its permissions apply and
/// what it writes is its own. Relative paths resolve against its home, or
/// a [`with_current_dir`](Fs::with_current_dir) directory resolved against
/// it. Files are written by uploading them to a new directory in `/tmp` and
/// moving them into place as the account.
///
/// The account is looked up with `getent passwd` before the first call in
/// each session, so that call takes one more request; a missing account is
/// [`Error::NoSuchUser`]. [`home_dir`](User::home_dir) gives the home found. A working directory the account cannot enter
/// fails the command with exit status 1 and the reason on its stderr, as
/// `cd` would; without one, a home it cannot enter runs the command in
/// `/`, as `sudo -u` does.
#[derive(Clone, Debug)]
pub struct User {
    target: Target,
}

impl User {
    fn new(target: Target, name: &str) -> Result<Self> {
        check_name(name)?;
        Ok(Self {
            target: Target::User(Box::new(target), Arc::new(Account::new(name.into()))),
        })
    }

    /// The account's name.
    pub fn name(&self) -> &str {
        self.target.user().unwrap_or_default()
    }

    /// The account's home, as `getent passwd` gives it in the current
    /// session: looked up first unless an earlier call in that session
    /// already did. A missing account is [`Error::NoSuchUser`].
    pub fn home_dir(&self) -> impl Future<Output = Result<String>> + Send + 'static + use<> {
        let target = self.target.clone();
        async move {
            target.with_session(|_| async { Ok(()) }).await?;
            Ok(target.home().unwrap_or_default())
        }
    }

    /// A command running `program` as the account, to configure and run as
    /// any other [`Command`].
    pub fn command(&self, program: impl Into<String>) -> Command {
        Command::new(self.target.clone(), program.into())
    }

    /// The files of the sandbox, as the account sees them.
    pub fn fs(&self) -> Fs {
        Fs::new(self.target.clone())
    }
}

impl Sandbox {
    /// The account `name`, which must match `[a-z_][a-z0-9_-]{0,31}`.
    /// Nothing is sent: a missing account fails the calls made as it.
    pub fn user(&self, name: &str) -> Result<User> {
        User::new(Target::Sandbox(self.clone()), name)
    }

    /// Creates the account `name`, with a home in `/home` and a group of its
    /// own, and returns it. An existing account is [`Error::UserExists`].
    pub fn create_user(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<User>> + Send + 'static + use<> {
        create(Target::Sandbox(self.clone()), name.to_owned())
    }
}

impl Session {
    /// The account `name`, as for [`Sandbox::user`].
    pub fn user(&self, name: &str) -> Result<User> {
        User::new(Target::Session(self.clone()), name)
    }

    /// Creates the account `name`, as [`Sandbox::create_user`] does.
    pub fn create_user(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<User>> + Send + 'static + use<> {
        create(Target::Session(self.clone()), name.to_owned())
    }
}

fn check_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !first || !rest || name.len() > 32 {
        return Err(Error::invalid_input(format!(
            "{name:?} is not a user name: it must match [a-z_][a-z0-9_-]{{0,31}}"
        )));
    }
    Ok(())
}

async fn create(target: Target, name: String) -> Result<User> {
    check_name(&name)?;
    let output = Command::new(target.clone(), "useradd".into())
        .args([
            "--create-home",
            "--user-group",
            "--shell",
            "/bin/bash",
            "--",
            &name,
        ])
        .env("LC_ALL", "C")
        .sudo(true)
        .output()
        .await?;
    match output.status.code() {
        0 => User::new(target, &name),
        // `useradd`'s status for a name in use, by an account or a group.
        9 if exists(&target, &name).await? => Err(Error::UserExists { name }),
        _ => Err(crate::fs::failure(
            "create_user",
            output.status,
            &output.stderr,
        )),
    }
}

async fn exists(target: &Target, name: &str) -> Result<bool> {
    let output = Command::new(target.clone(), "getent".into())
        .args(["passwd", name])
        .output()
        .await?;
    Ok(output.status.success())
}

/// The arguments to `python3` that run [`RUN`]'s `op` as `user` in `cwd`,
/// then `rest`.
pub(crate) fn helper_args<'a>(
    op: &'a str,
    user: &'a str,
    cwd: &'a str,
    rest: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    PYTHON
        .into_iter()
        .chain([RUN, op, user, cwd])
        .chain(rest)
        .map(str::to_owned)
        .collect()
}

/// The arguments that run `program` with `args` as `user` in `cwd`.
pub(crate) fn run_args(user: &str, cwd: &str, program: &str, args: &[String]) -> Vec<String> {
    let rest = [program].into_iter().chain(args.iter().map(String::as_str));
    helper_args("run", user, cwd, rest)
}

/// The name a command's environment variable `key` is sent as.
pub(crate) fn env_name(key: &str) -> String {
    match ACCOUNT_VARS.contains(&key) {
        true => format!("{GIVEN}{key}"),
        false => key.to_owned(),
    }
}

/// The home of the account `user` in `session`, from `getent passwd`, run
/// through `target`, the user's inner target; `getent` exits 2 for a name
/// it does not know.
pub(crate) async fn home(target: &Target, user: &str, session: String) -> Result<String> {
    let output = Command::new(target.clone(), "getent".into())
        .args(["passwd", user])
        .env("LC_ALL", "C")
        .output_in(session)
        .await?;
    match output.status.code() {
        0 => {}
        2 => {
            return Err(Error::NoSuchUser {
                name: user.to_owned(),
            });
        }
        _ => return Err(crate::fs::failure("getent", output.status, &output.stderr)),
    }
    let entry = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = entry.trim_end_matches('\n').split(':').collect();
    match fields[..] {
        [name, _, _, _, _, home, _] if name == user && home.starts_with('/') => Ok(home.to_owned()),
        _ => Err(Error::unexpected(format!(
            "getent passwd {user} printed {entry:?}"
        ))),
    }
}

/// `dir` resolved against `home`, as the helper is given it.
pub(crate) fn in_home(home: &str, dir: &str) -> String {
    match dir {
        "" => home.to_owned(),
        dir if dir.starts_with('/') => dir.to_owned(),
        dir => format!("{}/{dir}", home.trim_end_matches('/')),
    }
}

/// A command run as a user, as given: read back from [`RUN`]'s arguments.
pub(crate) struct Unwrapped {
    pub(crate) name: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: String,
}

/// The command given to [`RUN`] as `name` and `args`, if they are those of
/// a command run as a user; for [`CommandInfo`](crate::CommandInfo) read
/// back.
pub(crate) fn unwrap(name: &str, args: &[String]) -> Option<Unwrapped> {
    let prefix = PYTHON.into_iter().chain([RUN, "run"]);
    let wrapped = name == "python3"
        && args.len() > CWD_ARG + 1
        && prefix.zip(args).all(|(want, arg)| want == arg);
    if !wrapped {
        return None;
    }
    Some(Unwrapped {
        name: args[CWD_ARG + 1].clone(),
        args: args[CWD_ARG + 2..].to_vec(),
        cwd: args[CWD_ARG].clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_are_checked() {
        for name in ["alice", "_x", "a-b_9", &"a".repeat(32)] {
            check_name(name).unwrap();
        }
        for name in ["", "Alice", "9a", "-a", "a b", "a.b", "é", &"a".repeat(33)] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn directories_resolve_against_the_home() {
        assert_eq!(in_home("/home/a", ""), "/home/a");
        assert_eq!(in_home("/home/a", "w/x"), "/home/a/w/x");
        assert_eq!(in_home("/home/a", "/tmp"), "/tmp");
        assert_eq!(in_home("/", "w"), "/w");
    }

    #[test]
    fn wrapped_commands_unwrap_to_what_was_given() {
        let args = run_args("alice", "/home/alice/w", "ls", &["-l".to_owned()]);
        assert_eq!(&args[CWD_ARG..], ["/home/alice/w", "ls", "-l"]);
        let given = unwrap("python3", &args).unwrap();
        assert_eq!(
            (given.name.as_str(), &given.args[..]),
            ("ls", &["-l".to_owned()][..])
        );
        assert_eq!(given.cwd, "/home/alice/w");
        let place = helper_args("place", "alice", "", ["/tmp/s", "a"]);
        assert!(unwrap("python3", &place).is_none());
        assert!(unwrap("ls", &args).is_none());
    }
}
