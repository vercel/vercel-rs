//! Running the command behind a command-backed file call, and telling its
//! failure apart by what it prints.

use std::io::ErrorKind;

use crate::process::{Command, ResolveCwd, Target};
use crate::{Error, Result};

/// Lists `$1`: for each entry a type letter and its name, each ended by a
/// NUL byte. `ls` fails first, with the errno of opening the directory, for
/// a missing path, a non-directory or one that cannot be read. A pattern
/// that matched nothing is skipped; an entry `test` cannot look at, as in a
/// directory without search permission, is listed with type `o`.
pub(super) const READ_DIR: &str = r#"ls -A -- "$1/" >/dev/null || exit
for entry in "$1"/* "$1"/.[!.]* "$1"/..?*; do
  if test -L "$entry"; then kind=l
  elif test -d "$entry"; then kind=d
  elif test -f "$entry"; then kind=f
  elif test -p "$entry"; then kind=p
  elif test -S "$entry"; then kind=s
  elif test -b "$entry"; then kind=b
  elif test -c "$entry"; then kind=c
  else
    case $entry in "$1/*" | "$1/.[!.]*" | "$1/..?*") continue ;; esac
    kind=o
  fi
  printf '%s\0%s\0' "$kind" "${entry##*/}"
done
"#;

/// Removes `$1` as `std::fs::remove_dir_all` does: a symbolic link itself,
/// a directory with its contents, and anything else not at all, which
/// `rmdir` then reports.
pub(super) const REMOVE_DIR_ALL: &str = r#"if test -L "$1"; then exec rm -- "$1"; fi
if test -d "$1"; then exec rm -r -- "$1"; fi
exec rmdir -- "$1"
"#;

/// Copies `$1` over `$2`, gives the copy `$1`'s permission bits, as
/// `std::fs::copy` does, and prints how many bytes it copied.
pub(super) const COPY: &str = r#"cp -T -- "$1" "$2" || exit
info=$(stat -L -c '%a %s' -- "$1") || exit
chmod -- "${info% *}" "$2" || exit
printf '%s' "${info#* }"
"#;

/// What failed, by the message the command printed. Each tool prints the
/// `strerror` text of the call that failed (under `LC_ALL=C`), or for some
/// uutils tools the Rust `io::Error` text; `cp` and `mv` word a type clash
/// themselves.
pub(crate) fn classify(message: &str) -> ErrorKind {
    const KINDS: &[(&str, ErrorKind)] = &[
        ("cannot overwrite non-directory", ErrorKind::NotADirectory),
        ("cannot overwrite directory", ErrorKind::IsADirectory),
        ("omitting directory", ErrorKind::InvalidInput),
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
    ];
    let line = message.trim().lines().last().unwrap_or_default();
    let reason = line.rsplit(": ").next().unwrap_or_default().to_lowercase();
    KINDS
        .iter()
        .find(|(text, _)| reason.contains(text))
        .map_or(ErrorKind::Other, |&(_, kind)| kind)
}

/// Runs `program` with `args` under `LC_ALL=C` and returns its stdout; a
/// non-zero exit is [`Error::Fs`], classified by its stderr.
pub(super) async fn run(
    target: Target,
    cwd: ResolveCwd,
    op: &'static str,
    program: &str,
    args: Vec<String>,
) -> Result<Vec<u8>> {
    let mut command = Command::new(target, program.to_owned());
    command.args(args).env("LC_ALL", "C").resolve_cwd(cwd);
    let output = command.output().await?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = match stderr.trim() {
        "" => format!("the command exited with {}", output.status),
        text => text.to_owned(),
    };
    Err(Error::Fs {
        op,
        kind: classify(&message),
        message,
    })
}

/// [`run`] of `sh -c script` with `args` as `$1` onward.
pub(super) async fn script(
    target: Target,
    cwd: ResolveCwd,
    op: &'static str,
    script: &str,
    args: Vec<String>,
) -> Result<Vec<u8>> {
    let args = ["-c", script, "sh"]
        .into_iter()
        .map(str::to_owned)
        .chain(args)
        .collect();
    run(target, cwd, op, "sh", args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // Messages seen live on the default image (GNU rm, rmdir, stat, cp, mv;
    // uutils mkdir and ln) and from the native endpoints.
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
                "cp: -r not specified; omitting directory 'd'",
                ErrorKind::InvalidInput,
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
