//! What the command-backed calls return: [`Metadata`], [`FileType`],
//! [`Permissions`], and [`ReadDir`] of [`DirEntry`]s, shaped like their
//! `std::fs` namesakes.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fmt, io};

use crate::{Error, Result};

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFIFO: u32 = 0o010_000;
const S_IFSOCK: u32 = 0o140_000;
const S_IFBLK: u32 = 0o060_000;
const S_IFCHR: u32 = 0o020_000;

/// The type of a file, from its mode, as [`std::fs::FileType`] with
/// `FileTypeExt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileType(u32);

impl FileType {
    fn from_mode(mode: u32) -> Self {
        Self(mode & S_IFMT)
    }

    /// `true` for a regular file.
    pub fn is_file(self) -> bool {
        self.0 == S_IFREG
    }

    /// `true` for a directory.
    pub fn is_dir(self) -> bool {
        self.0 == S_IFDIR
    }

    /// `true` for a symbolic link. Only [`Fs::symlink_metadata`] and
    /// [`DirEntry::file_type`] report links; [`Fs::metadata`] follows them.
    ///
    /// [`Fs::symlink_metadata`]: crate::Fs::symlink_metadata
    /// [`Fs::metadata`]: crate::Fs::metadata
    pub fn is_symlink(self) -> bool {
        self.0 == S_IFLNK
    }

    /// `true` for a named pipe.
    pub fn is_fifo(self) -> bool {
        self.0 == S_IFIFO
    }

    /// `true` for a Unix socket.
    pub fn is_socket(self) -> bool {
        self.0 == S_IFSOCK
    }

    /// `true` for a block device.
    pub fn is_block_device(self) -> bool {
        self.0 == S_IFBLK
    }

    /// `true` for a character device.
    pub fn is_char_device(self) -> bool {
        self.0 == S_IFCHR
    }
}

/// A file's permission bits, as [`std::fs::Permissions`] with
/// `PermissionsExt`. Set them with [`Fs::set_permissions`](crate::Fs::set_permissions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Permissions(u32);

impl Permissions {
    /// Permissions with these bits, such as `0o755`; anything above `0o7777`
    /// is dropped.
    pub fn from_mode(mode: u32) -> Self {
        Self(mode & 0o7777)
    }

    /// The bits, including setuid, setgid and sticky, as `0o7777` at most.
    pub fn mode(self) -> u32 {
        self.0
    }

    /// Replaces the bits; anything above `0o7777` is dropped.
    pub fn set_mode(&mut self, mode: u32) {
        *self = Self::from_mode(mode);
    }

    /// `true` if no one may write the file, as `std` reports it: no write
    /// bit is set.
    pub fn readonly(self) -> bool {
        self.0 & 0o222 == 0
    }
}

/// A file's metadata, as [`std::fs::Metadata`] with `MetadataExt` reports
/// it. Created by [`Fs::metadata`](crate::Fs::metadata) and
/// [`Fs::symlink_metadata`](crate::Fs::symlink_metadata).
///
/// Times are whole seconds, as `stat` prints them everywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    mode: u32,
    len: u64,
    uid: u32,
    gid: u32,
    atime: i64,
    mtime: i64,
}

impl Metadata {
    /// The `stat` format [`parse`](Self::parse) reads.
    pub(crate) const FORMAT: &'static str = "%f %s %u %g %X %Y";

    /// Reads one line of `stat -c FORMAT` output.
    pub(crate) fn parse(output: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(output).unwrap_or("");
        let fields: Vec<&str> = text.split_ascii_whitespace().collect();
        let bad = || Error::unexpected(format!("unexpected stat output {text:?}"));
        let [mode, len, uid, gid, accessed, modified] = fields[..] else {
            return Err(bad());
        };
        let time = |secs: &str| secs.parse::<i64>().map_err(|_| bad());
        Ok(Self {
            mode: u32::from_str_radix(mode, 16).map_err(|_| bad())?,
            len: len.parse().map_err(|_| bad())?,
            uid: uid.parse().map_err(|_| bad())?,
            gid: gid.parse().map_err(|_| bad())?,
            atime: time(accessed)?,
            mtime: time(modified)?,
        })
    }

    /// The file's type.
    pub fn file_type(&self) -> FileType {
        FileType::from_mode(self.mode)
    }

    /// `true` for a regular file.
    pub fn is_file(&self) -> bool {
        self.file_type().is_file()
    }

    /// `true` for a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }

    /// `true` for a symbolic link, which only
    /// [`Fs::symlink_metadata`](crate::Fs::symlink_metadata) reports.
    pub fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }

    /// The size in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// `true` if the size is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The permission bits.
    pub fn permissions(&self) -> Permissions {
        Permissions::from_mode(self.mode)
    }

    /// The whole `st_mode`: type and permission bits.
    pub fn mode(&self) -> u32 {
        self.mode
    }

    /// The owner's user id.
    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// The owner's group id.
    pub fn gid(&self) -> u32 {
        self.gid
    }

    /// When the file was last accessed. As in `std`, this fails if the time
    /// cannot be held in a [`SystemTime`] here, as one before 1601 cannot
    /// on Windows; [`atime`](Self::atime) always has it.
    pub fn accessed(&self) -> io::Result<SystemTime> {
        system_time(self.atime)
    }

    /// When the file's contents last changed; see
    /// [`accessed`](Self::accessed) for when this fails.
    pub fn modified(&self) -> io::Result<SystemTime> {
        system_time(self.mtime)
    }

    /// When the file was last accessed, in seconds since the Unix epoch.
    pub fn atime(&self) -> i64 {
        self.atime
    }

    /// When the file's contents last changed, in seconds since the Unix
    /// epoch.
    pub fn mtime(&self) -> i64 {
        self.mtime
    }
}

/// `secs` after the Unix epoch, or before it if negative.
fn system_time(secs: i64) -> io::Result<SystemTime> {
    let offset = Duration::from_secs(secs.unsigned_abs());
    match secs >= 0 {
        true => UNIX_EPOCH.checked_add(offset),
        false => UNIX_EPOCH.checked_sub(offset),
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a time {secs} seconds from the Unix epoch is out of range here"),
        )
    })
}

/// The entries of a directory, from [`Fs::read_dir`](crate::Fs::read_dir),
/// read with [`next_entry`](Self::next_entry) as tokio's `ReadDir` is.
///
/// Entries never include `.` or `..`, and come in no promised order, as in
/// `std`.
pub struct ReadDir {
    base: Arc<str>,
    output: Vec<u8>,
    pos: usize,
}

/// The listing is kept as the command printed it, so it is not printed.
impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadDir")
            .field("base", &self.base)
            .field("unread_bytes", &(self.output.len() - self.pos))
            .finish()
    }
}

impl ReadDir {
    /// Checks the listing's output: a type letter and a name for each
    /// entry, each ended by a NUL byte. It is kept as it is and each entry
    /// built only when it is read.
    pub(crate) fn parse(dir: &str, output: Vec<u8>) -> Result<Self> {
        let base = match dir.ends_with('/') {
            true => Arc::from(dir),
            false => Arc::from(format!("{dir}/")),
        };
        let mut pos = 0;
        while split_entry(&output, &mut pos)?.is_some() {}
        Ok(Self {
            base,
            output,
            pos: 0,
        })
    }

    /// The next entry, or `None` once there are no more.
    pub async fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        let Some((kind, name)) = split_entry(&self.output, &mut self.pos)? else {
            return Ok(None);
        };
        let mode = match kind {
            b"f" => S_IFREG,
            b"d" => S_IFDIR,
            b"l" => S_IFLNK,
            b"p" => S_IFIFO,
            b"s" => S_IFSOCK,
            b"b" => S_IFBLK,
            b"c" => S_IFCHR,
            _ => 0,
        };
        Ok(Some(DirEntry {
            dir: Arc::clone(&self.base),
            name: String::from_utf8_lossy(name).into(),
            file_type: FileType::from_mode(mode),
        }))
    }
}

/// The type letter and name of the entry at `pos`, moving `pos` past it.
fn split_entry<'a>(output: &'a [u8], pos: &mut usize) -> Result<Option<(&'a [u8], &'a [u8])>> {
    let mut fields = output[*pos..].splitn(3, |&b| b == 0);
    let kind = fields.next().unwrap_or_default();
    if kind.is_empty() {
        *pos = output.len();
        return Ok(None);
    }
    let name = fields
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Error::unexpected("a directory entry without a name"))?;
    *pos = (*pos + kind.len() + name.len() + 2).min(output.len());
    Ok(Some((kind, name)))
}

/// One entry of a [`ReadDir`]. Entries of one listing share its directory,
/// as in `std`, so each costs about its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    dir: Arc<str>,
    name: Box<str>,
    file_type: FileType,
}

impl DirEntry {
    /// The entry's name. Bytes that are not UTF-8 are replaced with
    /// `U+FFFD`, so such a name cannot be passed back to [`Fs`](crate::Fs).
    pub fn file_name(&self) -> &str {
        &self.name
    }

    /// The directory as passed to [`Fs::read_dir`](crate::Fs::read_dir),
    /// joined with the entry's name.
    pub fn path(&self) -> String {
        format!("{}{}", self.dir, self.name)
    }

    /// The entry's type, not following a symbolic link. It came with the
    /// listing: no request is made.
    pub fn file_type(&self) -> FileType {
        self.file_type
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_output_is_read_as_metadata() {
        let meta = Metadata::parse(b"81a4 12 1000 1001 5 -7\n").unwrap();
        assert!(meta.is_file() && !meta.is_dir() && !meta.is_symlink());
        assert_eq!((meta.len(), meta.uid(), meta.gid()), (12, 1000, 1001));
        assert_eq!(meta.permissions().mode(), 0o644);
        assert_eq!(meta.mode(), 0o100_644);
        assert_eq!(
            meta.accessed().unwrap(),
            UNIX_EPOCH + Duration::from_secs(5)
        );
        assert_eq!(
            meta.modified().unwrap(),
            UNIX_EPOCH - Duration::from_secs(7)
        );
        assert_eq!((meta.atime(), meta.mtime()), (5, -7));
        assert!(Metadata::parse(b"a1ff 4 0 0 1 1").unwrap().is_symlink());
        let fifo = Metadata::parse(b"11a4 0 0 0 1 1").unwrap();
        assert!(fifo.file_type().is_fifo());
        for bad in [
            &b""[..],
            b"81a4 12 1000",
            b"zz 1 2 3 4 5",
            b"81a4 1 2 3 4 5 6",
        ] {
            assert!(Metadata::parse(bad).is_err());
        }
    }

    // Linux holds any i64 seconds, but Windows nothing before 1601: a time
    // the platform cannot hold is an error from the accessor, not a panic,
    // and the raw seconds are still there.
    #[test]
    fn out_of_range_times_are_errors() {
        let meta = Metadata::parse(b"81a4 0 0 0 -12000000000 9223372036854775807").unwrap();
        assert_eq!((meta.atime(), meta.mtime()), (-12_000_000_000, i64::MAX));
        let (accessed, modified) = (meta.accessed(), meta.modified());
        if cfg!(windows) {
            assert_eq!(accessed.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert!(modified.is_err());
        }
    }

    fn read_all(dir: &str, output: &[u8]) -> Vec<DirEntry> {
        let mut list = ReadDir::parse(dir, output.to_vec()).unwrap();
        let mut entries = Vec::new();
        let poll = |list: &mut ReadDir| {
            let mut next = std::pin::pin!(list.next_entry());
            let waker = std::task::Waker::noop();
            match next
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
            {
                std::task::Poll::Ready(entry) => entry.unwrap(),
                std::task::Poll::Pending => panic!("a parsed listing never waits"),
            }
        };
        while let Some(entry) = poll(&mut list) {
            entries.push(entry);
        }
        entries
    }

    #[test]
    fn listings_are_read_in_order_and_typed() {
        let out = b"f\0b.txt\0d\0a\0l\0\xffz\0x\0weird\0";
        let entries = read_all("/tmp/", out);
        let names: Vec<_> = entries.iter().map(DirEntry::file_name).collect();
        assert_eq!(names, ["b.txt", "a", "\u{fffd}z", "weird"]);
        assert_eq!(entries[1].path(), "/tmp/a");
        assert!(entries[0].file_type().is_file() && entries[1].file_type().is_dir());
        assert!(entries[2].file_type().is_symlink());
        let other = entries[3].file_type();
        assert!(!other.is_file() && !other.is_dir() && !other.is_symlink());
        assert!(read_all("d", b"").is_empty());
        assert_eq!(read_all("d", b"f\0x\0")[0].path(), "d/x");
        assert_eq!(read_all("d", b"f\0x\0d\0y").len(), 2);
        assert!(ReadDir::parse("d", b"f\0".to_vec()).is_err());
    }

    #[test]
    fn permissions_keep_twelve_bits() {
        let mut perms = Permissions::from_mode(0o104_755);
        assert_eq!(perms.mode(), 0o4755);
        assert!(!perms.readonly());
        perms.set_mode(0o444);
        assert!(perms.readonly());
    }
}
