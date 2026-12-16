//! The gzip-compressed tar archive `fs/write` takes, encoded as it streams.

use std::collections::VecDeque;
use std::io::Write;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_core::Stream;
use vercel_core::transfer::Source;

use crate::{Error, Result};

/// The most input compressed at once, and the size of the chunks sent.
pub(crate) const CHUNK: usize = 64 * 1024;

const BLOCK: usize = 512;

/// The default mode of a written file.
pub(crate) const DEFAULT_MODE: u32 = 0o644;

/// The largest size a ustar header holds: eleven octal digits.
const MAX_USTAR_SIZE: u64 = 0o77_777_777_777;

/// One file in an archive: where it goes, relative to `/`, and its contents.
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) mode: u32,
    pub(crate) size: u64,
    pub(crate) data: Source<Error>,
}

impl Entry {
    /// An empty directory, written as `name` with a trailing slash.
    pub(crate) fn dir(name: &str, mode: u32) -> Self {
        Self {
            name: format!("{name}/"),
            mode,
            size: 0,
            data: Box::pin(futures_util::stream::empty()),
        }
    }
}

/// A tar archive written through gzip, its output taken as it is produced.
pub(crate) struct Encoder {
    gzip: GzEncoder<Vec<u8>>,
    /// Bytes of the current entry still to come.
    remaining: u64,
    /// The current entry's size, for its padding.
    size: u64,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self {
            gzip: GzEncoder::new(Vec::new(), Compression::default()),
            remaining: 0,
            size: 0,
        }
    }

    /// Starts a regular file of `size` bytes named `name`, or a directory if
    /// `name` ends with a slash.
    pub(crate) fn start(&mut self, name: &str, mode: u32, size: u64) {
        let header = header(name, mode, size);
        self.compress(&header);
        self.remaining = size;
        self.size = size;
    }

    /// Adds `data` to the current file, which must have room for it.
    pub(crate) fn write(&mut self, data: &[u8]) {
        debug_assert!(data.len() as u64 <= self.remaining);
        self.compress(data);
        self.remaining -= data.len() as u64;
    }

    /// Bytes of the current file still to come.
    pub(crate) fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Ends the current file, which must be complete, with its padding.
    pub(crate) fn finish_entry(&mut self) {
        debug_assert_eq!(self.remaining, 0);
        let rem = (self.size % BLOCK as u64) as usize;
        if rem > 0 {
            self.compress(&[0; BLOCK][rem..]);
        }
    }

    /// Ends the archive, returning the last of its output.
    pub(crate) fn finish(self) -> Bytes {
        let mut gzip = self.gzip;
        let _ = gzip.write_all(&[0; 2 * BLOCK]);
        gzip.finish().unwrap_or_default().into()
    }

    /// The output produced so far and not yet taken.
    pub(crate) fn take(&mut self) -> Bytes {
        std::mem::take(self.gzip.get_mut()).into()
    }

    fn compress(&mut self, data: &[u8]) {
        // Writing to a `Vec` cannot fail.
        let _ = self.gzip.write_all(data);
    }
}

/// A ustar header for a regular file or a directory, after a PAX header for a name or size
/// that ustar cannot hold, as Python's `tarfile` writes in PAX format: owned
/// by root, with a modification time of 0.
fn header(name: &str, mode: u32, size: u64) -> Vec<u8> {
    let mut records = Vec::new();
    if name.len() > 100 || !name.is_ascii() {
        records.extend(pax_record("path", name));
    }
    if size > MAX_USTAR_SIZE {
        records.extend(pax_record("size", &size.to_string()));
    }
    let mut out = Vec::with_capacity(3 * BLOCK + records.len());
    if !records.is_empty() {
        out.extend(ustar(
            "././@PaxHeader",
            DEFAULT_MODE,
            records.len() as u64,
            b'x',
        ));
        let padding = (BLOCK - records.len() % BLOCK) % BLOCK;
        out.extend(records);
        out.resize(out.len() + padding, 0);
    }
    let kind = if name.ends_with('/') { b'5' } else { b'0' };
    out.extend(ustar(name, mode, size.min(MAX_USTAR_SIZE), kind));
    out
}

/// One `"<len> <key>=<value>\n"` record, whose length counts itself.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = key.len() + value.len() + 3;
    let mut len = body + 1;
    loop {
        let next = body + len.to_string().len();
        if next == len {
            break;
        }
        len = next;
    }
    format!("{len} {key}={value}\n").into_bytes()
}

fn ustar(name: &str, mode: u32, size: u64, kind: u8) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    let name = truncate(name, 100);
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], u64::from(mode));
    octal(&mut block[108..116], 0);
    octal(&mut block[116..124], 0);
    octal(&mut block[124..136], size);
    octal(&mut block[136..148], 0);
    block[156] = kind;
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

/// The longest prefix of `name` within `max` bytes that ends on a character
/// boundary; a PAX record holds the whole name.
fn truncate(name: &str, max: usize) -> &[u8] {
    let mut end = name.len().min(max);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name.as_bytes()[..end]
}

/// Zero-padded octal filling all but the field's last byte, which is NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

/// The archive of `entries` as a stream of compressed chunks, reading each
/// entry's data only as the request takes the output. An entry whose data
/// is not exactly its declared size fails the stream.
pub(crate) fn stream(entries: Vec<Entry>) -> Source<Error> {
    Box::pin(Archive {
        entries: entries.into(),
        current: None,
        pending: Bytes::new(),
        encoder: Some(Encoder::new()),
        out: VecDeque::new(),
    })
}

struct Archive {
    entries: VecDeque<Entry>,
    current: Option<Entry>,
    /// The part of the current entry's last chunk not yet compressed.
    pending: Bytes,
    /// `None` once the archive has ended.
    encoder: Option<Encoder>,
    out: VecDeque<Bytes>,
}

impl Archive {
    fn push(&mut self, chunk: Bytes) {
        let mut chunk = chunk;
        while !chunk.is_empty() {
            self.out.push_back(chunk.split_to(chunk.len().min(CHUNK)));
        }
    }
}

impl Stream for Archive {
    type Item = Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(chunk) = this.out.pop_front() {
                return Poll::Ready(Some(Ok(chunk)));
            }
            let Some(encoder) = this.encoder.as_mut() else {
                return Poll::Ready(None);
            };
            let Some(entry) = this.current.as_mut() else {
                match this.entries.pop_front() {
                    Some(entry) => {
                        encoder.start(&entry.name, entry.mode, entry.size);
                        this.current = Some(entry);
                        let chunk = encoder.take();
                        this.push(chunk);
                    }
                    None => {
                        let chunk = this.encoder.take().map(Encoder::finish);
                        this.push(chunk.unwrap_or_default());
                    }
                }
                continue;
            };
            if !this.pending.is_empty() {
                // At most one piece per poll, so a large chunk neither holds
                // the thread nor piles up compressed output.
                let piece = this.pending.split_to(this.pending.len().min(CHUNK));
                encoder.write(&piece);
                let chunk = encoder.take();
                if chunk.is_empty() {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                this.push(chunk);
                continue;
            }
            let error = match entry.data.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(data))) => {
                    if data.len() as u64 > encoder.remaining() {
                        wrong_size(format!(
                            "the reader yielded more than the declared {} bytes",
                            entry.size
                        ))
                    } else {
                        this.pending = data;
                        continue;
                    }
                }
                Poll::Ready(Some(Err(err))) => err,
                Poll::Ready(None) if encoder.remaining() > 0 => wrong_size(format!(
                    "the reader ended after {} of the declared {} bytes",
                    entry.size - encoder.remaining(),
                    entry.size
                )),
                Poll::Ready(None) => {
                    encoder.finish_entry();
                    this.current = None;
                    let chunk = encoder.take();
                    this.push(chunk);
                    continue;
                }
                Poll::Pending => return Poll::Pending,
            };
            this.encoder = None;
            this.current = None;
            this.pending = Bytes::new();
            this.entries.clear();
            return Poll::Ready(Some(Err(error)));
        }
    }
}

fn wrong_size(message: String) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use futures_util::{StreamExt, stream};

    use super::*;

    fn data(bytes: &'static [u8]) -> Source<Error> {
        Box::pin(stream::iter([Ok(Bytes::from_static(bytes))]))
    }

    async fn collect(entries: Vec<Entry>) -> Result<Vec<u8>> {
        let mut archive = stream(entries);
        let mut gz = Vec::new();
        while let Some(chunk) = archive.next().await {
            let chunk = chunk?;
            assert!(chunk.len() <= CHUNK && !chunk.is_empty());
            gz.extend_from_slice(&chunk);
        }
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut tar)
            .unwrap();
        Ok(tar)
    }

    fn field(block: &[u8], range: std::ops::Range<usize>) -> &str {
        std::str::from_utf8(&block[range])
            .unwrap()
            .trim_end_matches('\0')
    }

    // @lat: [[tests#vercel-sandbox#Archives are ustar with PAX names]]
    #[tokio::test]
    async fn archives_are_ustar_with_pax_names() {
        let long = format!("{}/é.txt", "d".repeat(120));
        let tar = collect(vec![
            Entry {
                name: "a.txt".into(),
                mode: DEFAULT_MODE,
                size: 5,
                data: data(b"hello"),
            },
            Entry {
                name: long.clone(),
                mode: 0o755,
                size: 2,
                data: data(b"hi"),
            },
            Entry::dir("d", 0o700),
        ])
        .await
        .unwrap();

        let a = &tar[..BLOCK];
        assert_eq!(field(a, 0..100), "a.txt");
        assert_eq!(field(a, 100..108), "0000644");
        assert_eq!(field(a, 108..116), "0000000");
        assert_eq!(field(a, 124..136), "00000000005");
        assert_eq!(field(a, 136..148), "00000000000");
        assert_eq!(a[156], b'0');
        assert_eq!(field(a, 257..263), "ustar");
        let sum: u32 = a
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u32::from(b)
                }
            })
            .sum();
        assert_eq!(field(a, 148..154), format!("{sum:06o}"));
        assert_eq!(&tar[BLOCK..BLOCK + 5], b"hello");
        assert!(tar[BLOCK + 5..2 * BLOCK].iter().all(|&b| b == 0));

        let pax = &tar[2 * BLOCK..3 * BLOCK];
        assert_eq!(pax[156], b'x');
        let record = format!("path={long}\n");
        let size = usize::from_str_radix(field(pax, 124..136), 8).unwrap();
        let records = std::str::from_utf8(&tar[3 * BLOCK..3 * BLOCK + size]).unwrap();
        let (len, rest) = records.split_once(' ').unwrap();
        assert_eq!(len.parse::<usize>().unwrap(), records.len());
        assert_eq!(rest, record);

        let file = &tar[4 * BLOCK..5 * BLOCK];
        assert_eq!(field(file, 100..108), "0000755");
        assert_eq!(file[156], b'0');
        assert_eq!(&tar[5 * BLOCK..5 * BLOCK + 2], b"hi");

        let dir = &tar[6 * BLOCK..7 * BLOCK];
        assert_eq!(field(dir, 0..100), "d/");
        assert_eq!(field(dir, 100..108), "0000700");
        assert_eq!(field(dir, 124..136), "00000000000");
        assert_eq!(dir[156], b'5');
        assert_eq!(tar.len(), 9 * BLOCK);
        assert!(tar[7 * BLOCK..].iter().all(|&b| b == 0));
    }

    // @lat: [[tests#vercel-sandbox#Archive entries must match their size]]
    #[tokio::test]
    async fn archive_entries_must_match_their_size() {
        for (size, bytes) in [(4, &b"hello"[..]), (6, b"hello")] {
            let entry = Entry {
                name: "a".into(),
                mode: DEFAULT_MODE,
                size,
                data: data(bytes),
            };
            let err = collect(vec![entry]).await.unwrap_err();
            assert!(err.to_string().contains("declared"), "{err}");
        }

        let entry = |data| Entry {
            name: "a".into(),
            mode: DEFAULT_MODE,
            size: 4,
            data,
        };
        let more: Source<Error> = Box::pin(stream::iter([
            Ok(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cdef")),
            Ok(Bytes::from_static(b"gh")),
        ]));
        let mut archive = stream(vec![entry(more), entry(data(b"abcd"))]);
        loop {
            match archive.next().await {
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
                None => panic!("the archive ended without an error"),
            }
        }
        assert!(archive.next().await.is_none());
    }

    // @lat: [[tests#vercel-sandbox#A large chunk is compressed a piece at a time]]
    #[test]
    fn a_large_chunk_is_compressed_a_piece_at_a_time() {
        let mut state = 1u32;
        let data: Vec<u8> = (0..1 << 20)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect();
        let entry = Entry {
            name: "big".into(),
            mode: DEFAULT_MODE,
            size: data.len() as u64,
            data: Box::pin(stream::iter([Ok(Bytes::from(data.clone()))])),
        };
        let mut archive = Archive {
            entries: VecDeque::from([entry]),
            current: None,
            pending: Bytes::new(),
            encoder: Some(Encoder::new()),
            out: VecDeque::new(),
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut gz = Vec::new();
        let mut outputs = 0;
        loop {
            match Pin::new(&mut archive).poll_next(&mut cx) {
                Poll::Ready(Some(chunk)) => {
                    let chunk = chunk.unwrap();
                    if outputs == 1 {
                        assert!(
                            archive.pending.len() > data.len() / 2,
                            "{}",
                            archive.pending.len()
                        );
                    }
                    gz.extend_from_slice(&chunk);
                    outputs += 1;
                }
                Poll::Ready(None) => break,
                Poll::Pending => {}
            }
        }
        assert!(outputs > 10, "{outputs}");
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut tar)
            .unwrap();
        assert_eq!(&tar[512..512 + data.len()], &data[..]);
    }

    #[test]
    fn pax_records_count_their_own_length() {
        for n in [1, 90, 91, 92, 995, 996, 997] {
            let record = pax_record("path", &"x".repeat(n));
            let (len, _) = std::str::from_utf8(&record)
                .unwrap()
                .split_once(' ')
                .unwrap();
            assert_eq!(len.parse::<usize>().unwrap(), record.len(), "{n}");
        }
    }
}
