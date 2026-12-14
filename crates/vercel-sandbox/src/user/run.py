"""Runs a command, or places uploaded files, as a Linux account.

Run with `sudo` as `python3 -I -S -c <this> <op> <user> <cwd> ...`, where
`cwd` is resolved against the account's home, which an empty one names:

- `run <user> <cwd> <program> <args>...` switches to the account and execs
  the program, so it is the process `sudo` started. `HOME`, `USER`, `LOGNAME`
  and `SHELL` come from the account, unless the caller set them: `sudo`
  resets those four, so the caller's values arrive with the prefix
  `VERCEL_SANDBOX_USER_`. A program that cannot be run exits with 127, or 126
  if it was found, as in a shell. A `cwd`, or home, that cannot be entered
  prints `vercel-sandbox: <cwd>: <reason>` and exits with 1, as `cd` would.
- `place <user> <cwd> <staging> <dest>...` gives the account the files
  uploaded as `<staging>/0`, `<staging>/1`, ..., then, as the account, moves
  each to its destination, replacing it and making missing parents. A
  destination on another filesystem gets a copy. `<staging>` is removed
  either way. A failure prints `write: <dest>: <reason>` and exits with 1.

A missing account prints `vercel-sandbox: no user named <user>` and exits
with 2, before anything runs.
"""

import ctypes
import errno
import os
import pwd
import shutil
import signal
import stat
import sys
import tempfile

ACCOUNT_VARS = ("HOME", "USER", "LOGNAME", "SHELL")
GIVEN = "VERCEL_SANDBOX_USER_"
PR_SET_PDEATHSIG = 1  # from <linux/prctl.h>


def become(account):
    os.initgroups(account.pw_name, account.pw_gid)
    os.setresgid(account.pw_gid, account.pw_gid, account.pw_gid)
    os.setresuid(account.pw_uid, account.pw_uid, account.pw_uid)


def run(account, cwd, program, *args):
    become(account)
    values = (account.pw_dir, account.pw_name, account.pw_name, account.pw_shell)
    for name, value in zip(ACCOUNT_VARS, values):
        os.environ[name] = os.environ.pop(GIVEN + name, value)
    cwd = os.path.join(account.pw_dir, cwd)
    try:
        os.chdir(cwd)
    except OSError as e:
        sys.exit(f"vercel-sandbox: {cwd}: {e.strerror}")
    # `sudo` cannot pass a SIGKILL on: have the kernel deliver it.
    ctypes.CDLL(None).prctl(PR_SET_PDEATHSIG, signal.SIGKILL)
    try:
        os.execvp(program, (program, *args))
    except OSError as e:
        print(f"vercel-sandbox: {program}: {e.strerror}", file=sys.stderr)
        os._exit(127 if e.errno == errno.ENOENT else 126)


def place(account, cwd, staging, *dests):
    cwd = os.path.join(account.pw_dir, cwd)
    try:
        # The directory last, and no link followed: once it is the account's,
        # the account could swap a file for a link to one that is not.
        owner = (account.pw_uid, account.pw_gid)
        for index in range(len(dests)):
            os.chown(os.path.join(staging, str(index)), *owner, follow_symlinks=False)
        os.chown(staging, *owner, follow_symlinks=False)
        child = os.fork()
        if child == 0:
            become(account)
            os._exit(move(cwd, staging, dests))
        status = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    if status < 0:
        sys.exit(f"write: killed by signal {-status}")
    sys.exit(status)


def move(cwd, staging, dests):
    for index, dest in enumerate(dests):
        source = os.path.join(staging, str(index))
        dest = os.path.join(cwd, dest)
        try:
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            try:
                os.rename(source, dest)
            except OSError as e:
                if e.errno != errno.EXDEV:
                    raise
                replace(source, dest)
        except OSError as e:
            print(f"write: {dest}: {e.strerror}", file=sys.stderr, flush=True)
            return 1
    return 0


def replace(source, dest):
    """Copies `source` beside `dest` and renames the copy over it, so that
    `dest` is replaced as a `rename` of `source` would have replaced it."""
    fd, part = tempfile.mkstemp(dir=os.path.dirname(dest))
    try:
        # Through `fd`, not `part`: another account that can write the
        # directory could swap `part` for a link.
        with os.fdopen(fd, "wb") as out, open(source, "rb") as src:
            shutil.copyfileobj(src, out)
            os.fchmod(out.fileno(), stat.S_IMODE(os.fstat(src.fileno()).st_mode))
        os.rename(part, dest)
    except OSError:
        os.unlink(part)
        raise


def main():
    op, user, cwd, *rest = sys.argv[1:]
    try:
        account = pwd.getpwnam(user)
    except KeyError:
        if op == "place":
            shutil.rmtree(rest[0], ignore_errors=True)
        print(f"vercel-sandbox: no user named {user}", file=sys.stderr)
        sys.exit(2)
    try:
        {"run": run, "place": place}[op](account, cwd, *rest)
    except OSError as e:
        sys.exit(f"{op}: {e.filename or user}: {e.strerror}")


main()
