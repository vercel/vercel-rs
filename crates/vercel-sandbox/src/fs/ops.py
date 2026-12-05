"""The command-backed file calls that take more than one system call.

Run as `python3 -I -S -c <this> <op> <path>...`. Each works through file
descriptors, or on what one system call reported, so that nothing it checks
can change before it acts on it. A failure prints `<op>: <path>: <reason>`,
with the reason last, as `classify` reads it, and exits with status 1.
"""

import errno
import os
import stat
import sys

DIR = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
NOT_DIR = (errno.ENOTDIR, errno.ELOOP)
KINDS = (
    (stat.S_ISFIFO, b"p"),
    (stat.S_ISSOCK, b"s"),
    (stat.S_ISBLK, b"b"),
    (stat.S_ISCHR, b"c"),
)


def read_dir(path):
    """Prints a type letter and the name of each entry, each ended by a NUL
    byte. The type is the one the listing reported, which is looked up
    again only on a filesystem that does not report types; an entry gone by
    then is left out, and one that cannot be looked up has type `o`."""
    out = sys.stdout.buffer
    with os.scandir(os.fsencode(path)) as entries:
        for entry in entries:
            try:
                kind = kind_of(entry)
            except FileNotFoundError:
                continue
            except OSError:
                kind = b"o"
            out.write(kind + b"\0" + entry.name + b"\0")


def kind_of(entry):
    if entry.is_symlink():
        return b"l"
    if entry.is_dir(follow_symlinks=False):
        return b"d"
    if entry.is_file(follow_symlinks=False):
        return b"f"
    mode = entry.stat(follow_symlinks=False).st_mode
    return next((kind for test, kind in KINDS if test(mode)), b"o")


def remove_dir_all(path):
    """Removes a symbolic link itself and a directory with everything in
    it, never following a link inside it. As in `std`, `link/` names the
    link's target, which is emptied before removing `link/` fails."""
    name = os.fsencode(path)
    try:
        fd = os.open(name, DIR)
    except OSError as e:
        if e.errno not in NOT_DIR:
            raise
        if not stat.S_ISLNK(os.lstat(name).st_mode):
            raise OSError(errno.ENOTDIR, os.strerror(errno.ENOTDIR), path) from None
        # `unlink` never removes a directory, so if the link was replaced
        # since, no directory's contents are lost.
        os.unlink(name)
        return
    try:
        clear(fd, name)
    finally:
        os.close(fd)
    os.rmdir(name)


def clear(fd, where):
    """Removes everything in the directory open as `fd`. What another
    process removed first is skipped."""
    with os.scandir(fd) as entries:
        listed = [(os.fsencode(e.name), e.is_dir(follow_symlinks=False)) for e in entries]
    for name, is_dir in listed:
        path = where + b"/" + name
        try:
            child = None if not is_dir and unlink_at(name, fd) else open_dir_at(name, fd)
        except FileNotFoundError:
            continue
        except OSError as e:
            e.filename = path
            raise
        if child is None:
            continue
        try:
            clear(child, path)
        finally:
            os.close(child)
        try:
            os.rmdir(name, dir_fd=fd)
        except FileNotFoundError:
            pass
        except OSError as e:
            e.filename = path
            raise


def open_dir_at(name, fd):
    """Opens the directory `name` in `fd`, or unlinks it and returns `None`
    if it is not one."""
    try:
        return os.open(name, DIR, dir_fd=fd)
    except OSError as e:
        if e.errno not in NOT_DIR:
            raise
    unlink_at(name, fd)
    return None


def unlink_at(name, fd):
    """Unlinks `name` in `fd`, or returns `False` if it is a directory."""
    try:
        os.unlink(name, dir_fd=fd)
    except IsADirectoryError:
        return False
    return True


def copy(src_path, dst_path):
    """Copies as `std::fs::copy` does, refusing a source that is not a
    regular file, checked on the open descriptor, and a destination that is
    the source. Prints the bytes copied."""
    # Without `O_NONBLOCK`, opening a FIFO would wait for a writer.
    src = os.open(src_path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        src_st = os.fstat(src)
        if not stat.S_ISREG(src_st.st_mode):
            raise OSError(
                errno.EINVAL,
                "the source path is neither a regular file nor a symlink to a regular file",
                src_path,
            )
        os.set_blocking(src, True)
        mode = stat.S_IMODE(src_st.st_mode)
        dst = os.open(dst_path, os.O_WRONLY | os.O_CREAT | os.O_CLOEXEC, mode)
        try:
            dst_st = os.fstat(dst)
            if os.path.samestat(src_st, dst_st):
                raise OSError(
                    errno.EINVAL, "the source and destination are the same file", dst_path
                )
            if stat.S_ISREG(dst_st.st_mode):
                os.ftruncate(dst, 0)
                os.fchmod(dst, mode)
            copied = copy_fd(src, dst)
        finally:
            os.close(dst)
    finally:
        os.close(src)
    sys.stdout.write(str(copied))


# Failures that mean a method cannot copy between these descriptors, not
# that the copy failed.
UNSUPPORTED = {
    errno.EINVAL,
    errno.EXDEV,
    errno.ENOSYS,
    errno.EOPNOTSUPP,
    errno.EPERM,
    errno.EBADF,
    errno.ETXTBSY,
}


def read_write(src, dst):
    buf = os.read(src, 1 << 20)
    view = memoryview(buf)
    while view:
        view = view[os.write(dst, view) :]
    return len(buf)


METHODS = [
    lambda src, dst: os.copy_file_range(src, dst, 1 << 30),
    lambda src, dst: os.sendfile(dst, src, None, 1 << 30),
    read_write,
]


def copy_fd(src, dst):
    """Copies from `src`'s position to its end. Each method moves both
    positions, so the next picks up where one stopped. Only the last is
    trusted to report the end: `copy_file_range` reports it at once for
    files like `/proc/version` that claim to be empty."""
    copied = 0
    for step in METHODS:
        try:
            while n := step(src, dst):
                copied += n
        except OSError as e:
            if e.errno not in UNSUPPORTED or step is METHODS[-1]:
                raise
    return copied


OPS = {"read_dir": read_dir, "remove_dir_all": remove_dir_all, "copy": copy}


def main():
    op, *paths = sys.argv[1:]
    try:
        OPS[op](*paths)
    except OSError as e:
        where = os.fsdecode(e.filename if e.filename is not None else paths[0])
        sys.exit(f"{op}: {where}: {e.strerror}")


main()
