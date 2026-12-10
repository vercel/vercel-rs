//! Running the command behind a command-backed file call, and telling its
//! failure apart by what it prints.

use std::io::ErrorKind;

use crate::process::{Command, ResolveCwd, Target};
use crate::{Error, ExitStatus, Result};

/// The calls that take more than one system call, `read_dir`,
/// `remove_dir_all` and `copy`, as a Python program run with the call's name
/// and paths. It works through file descriptors, so a path that changes
/// while it runs cannot make it act on something it did not check, as a
/// shell script testing a path and then using it could.
const OPS: &str = include_str!("ops.py");

/// The most output a call keeps, stdout and stderr together, so a huge
/// [`read_dir`](crate::Fs::read_dir) listing fails rather than growing
/// without bound.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

/// What failed, by the message the command printed. Each tool prints the
/// `strerror` text of the call that failed (under `LC_ALL=C`), or for some
/// uutils tools the Rust `io::Error` text; `mv` words a type clash itself,
/// and [`OPS`] its refusals to copy.
pub(crate) fn classify(message: &str) -> ErrorKind {
    const KINDS: &[(&str, ErrorKind)] = &[
        ("cannot overwrite non-directory", ErrorKind::NotADirectory),
        ("cannot overwrite directory", ErrorKind::IsADirectory),
        ("neither a regular file", ErrorKind::InvalidInput),
        ("are the same file", ErrorKind::InvalidInput),
        ("no such file or directory", ErrorKind::NotFound),
        ("not a directory", ErrorKind::NotADirectory),
        ("is a directory", ErrorKind::IsADirectory),
        ("directory not empty", ErrorKind::DirectoryNotEmpty),
        ("file exists", ErrorKind::AlreadyExists),
        ("already exists", ErrorKind::AlreadyExists),
        ("permission denied", ErrorKind::PermissionDenied),
        ("operation not permitted", ErrorKind::PermissionDenied),
        ("read-only file system", ErrorKind::ReadOnlyFilesystem),
        ("no space left on device", ErrorKind::StorageFull),
        ("disk quota exceeded", ErrorKind::QuotaExceeded),
        ("invalid cross-device link", ErrorKind::CrossesDevices),
        ("file name too long", ErrorKind::InvalidFilename),
        ("device or resource busy", ErrorKind::ResourceBusy),
        ("invalid argument", ErrorKind::InvalidInput),
    ];
    let line = message.trim().lines().last().unwrap_or_default();
    let reason = line.rsplit(": ").next().unwrap_or_default().to_lowercase();
    KINDS
        .iter()
        .find(|(text, _)| reason.contains(text))
        .map_or(ErrorKind::Other, |&(_, kind)| kind)
}

/// Runs `program` with `args` under `LC_ALL=C` and returns its stdout; a
/// non-zero exit is [`Error::Fs`], classified by its stderr, and more than
/// [`MAX_OUTPUT`] is [`Error::ResponseTooLarge`].
pub(super) async fn run(
    target: Target,
    cwd: ResolveCwd,
    op: &'static str,
    program: &str,
    args: Vec<String>,
) -> Result<Vec<u8>> {
    let mut command = Command::new(target, program.to_owned());
    command
        .args(args)
        .env("LC_ALL", "C")
        .resolve_cwd(cwd)
        .output_limit(MAX_OUTPUT);
    let output = command.output().await?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(failure(op, output.status, &output.stderr)),
    }
}

/// The file `path`, read by `cat` with no cap on its size: for a user,
/// whose reads cannot use `fs/read`.
pub(super) async fn cat(target: Target, cwd: ResolveCwd, path: &str) -> Result<Vec<u8>> {
    let mut command = Command::new(target, "cat".into());
    command
        .args(["--", cat_path(path)])
        .env("LC_ALL", "C")
        .resolve_cwd(cwd);
    let output = command.output().await?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(failure("read", output.status, &output.stderr)),
    }
}

/// `path` as `cat` is given it: `cat` reads `-` as its stdin, even after
/// `--`.
pub(super) fn cat_path(path: &str) -> &str {
    if path == "-" { "./-" } else { path }
}

/// [`Error::Fs`] for `op`, whose command exited with `status` after
/// printing `stderr`.
pub(crate) fn failure(op: &'static str, status: ExitStatus, stderr: &[u8]) -> Error {
    let stderr = String::from_utf8_lossy(stderr);
    let message = match stderr.trim() {
        "" => format!("the command exited with {status}"),
        text => text.to_owned(),
    };
    Error::Fs {
        op,
        kind: classify(&message),
        message,
    }
}

/// [`run`] of [`OPS`] for `op` on `paths`. `-I` keeps the working
/// directory and `PYTHON*` variables from changing what it imports, and
/// `-S` skips `site`, which it does not need.
pub(super) async fn python(
    target: Target,
    cwd: ResolveCwd,
    op: &'static str,
    paths: Vec<String>,
) -> Result<Vec<u8>> {
    let args = ["-I", "-S", "-c", OPS, op]
        .into_iter()
        .map(str::to_owned)
        .chain(paths)
        .collect();
    run(target, cwd, op, "python3", args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // Messages seen live on the default image (GNU rm, rmdir, stat, mv;
    // uutils mkdir and ln), from `OPS` and from the native endpoints.
    #[test]
    fn failures_are_told_apart_by_their_message() {
        for (message, kind) in [
            (
                "rm: cannot remove 'x': No such file or directory\n",
                ErrorKind::NotFound,
            ),
            (
                "rm: cannot remove 'd': Is a directory",
                ErrorKind::IsADirectory,
            ),
            (
                "rmdir: failed to remove 'd': Directory not empty",
                ErrorKind::DirectoryNotEmpty,
            ),
            (
                "rmdir: failed to remove 'f': Not a directory",
                ErrorKind::NotADirectory,
            ),
            (
                "stat: cannot statx 'f/x': Not a directory",
                ErrorKind::NotADirectory,
            ),
            (
                "mv: cannot overwrite directory 'd' with non-directory 'f'",
                ErrorKind::IsADirectory,
            ),
            (
                "mv: cannot overwrite non-directory 'f' with directory 'd'",
                ErrorKind::NotADirectory,
            ),
            (
                "copy: /dev/zero: the source path is neither a regular file nor a symlink to a regular file",
                ErrorKind::InvalidInput,
            ),
            (
                "copy: f: the source and destination are the same file",
                ErrorKind::InvalidInput,
            ),
            (
                "remove_dir_all: d/x: Permission denied",
                ErrorKind::PermissionDenied,
            ),
            ("mkdir: d: File exists", ErrorKind::AlreadyExists),
            (
                "ln: failed to create symbolic link 'd/x': Already exists",
                ErrorKind::AlreadyExists,
            ),
            (
                "chmod: changing permissions of '/x': Operation not permitted",
                ErrorKind::PermissionDenied,
            ),
            (
                "ls: cannot open directory 'e/': Permission denied",
                ErrorKind::PermissionDenied,
            ),
            (
                "touch: cannot touch '/r/x': Read-only file system",
                ErrorKind::ReadOnlyFilesystem,
            ),
            (
                "mv: cannot move 'a' to 'b': Invalid cross-device link",
                ErrorKind::CrossesDevices,
            ),
            ("something else entirely", ErrorKind::Other),
            ("", ErrorKind::Other),
        ] {
            assert_eq!(classify(message), kind, "{message}");
        }
    }

    // Only the reason after the last `: ` counts, so a path that looks like
    // a reason does not.
    #[test]
    fn a_path_is_not_mistaken_for_the_reason() {
        let message = "rm: cannot remove 'No such file or directory': Is a directory";
        assert_eq!(classify(message), ErrorKind::IsADirectory);
        let message = "warning: ignored\nrmdir: failed to remove 'd': Directory not empty";
        assert_eq!(classify(message), ErrorKind::DirectoryNotEmpty);
    }
}
