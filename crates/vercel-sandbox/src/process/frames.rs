//! Command streams: RFC 8742 CBOR Sequences of `[type, payload]` items, cut
//! from a byte stream as they complete.

use std::io::ErrorKind;

use bytes::{Buf, Bytes, BytesMut};
use ciborium::Value;
use ciborium::de::Error as CborError;
use ciborium_ll::{Decoder, Header};
use serde::Deserialize;

use super::types::{CommandInfo, WireCommand};
use crate::{Error, Result};

const STDOUT: u64 = 1;
const STDERR: u64 = 2;
const ERROR: u64 = 3;
const COMMAND: u64 = 0x80;

/// Output is sent in small chunks; an item longer than this is not buffered.
const MAX_ITEM_BYTES: usize = 16 * 1024 * 1024;

/// Payloads are at most a few levels deep.
const MAX_DEPTH: usize = 16;

/// One item of a command stream.
#[derive(Debug)]
pub(crate) enum Frame {
    Stdout(Bytes),
    Stderr(Bytes),
    /// An in-band failure; see [`Error::Stream`].
    Error {
        code: String,
        message: String,
    },
    /// The command's record, decoded only when it is used.
    Command(Record),
    /// An item of a type the SDK does not know.
    Other,
}

/// The payload of a command record.
#[derive(Debug)]
pub(crate) struct Record(Value);

impl Record {
    pub(crate) fn decode(self) -> Result<CommandInfo> {
        if !self.0.is_map() {
            return Err(malformed("a command record is not a map"));
        }
        let wire: WireCommand = self
            .0
            .deserialized()
            .map_err(|err| malformed(&format!("a command record: {err}")))?;
        Ok(wire.into())
    }
}

fn malformed(what: &str) -> Error {
    Error::unexpected(format!("malformed command stream: {what}"))
}

/// Cuts [`Frame`]s from the bytes of a command stream as they arrive.
#[derive(Debug, Default)]
pub(crate) struct FrameDecoder {
    buf: BytesMut,
    /// How long `buf` must be before the item at its start can be complete.
    need: usize,
}

impl FrameDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// The next complete item, or `None` until more bytes arrive.
    pub(crate) fn next_frame(&mut self) -> Result<Option<Frame>> {
        if self.buf.is_empty() || self.buf.len() < self.need {
            return Ok(None);
        }
        let mut rest: &[u8] = &self.buf;
        match ciborium::de::from_reader_with_recursion_limit::<Value, _>(&mut rest, MAX_DEPTH) {
            Ok(value) => {
                let consumed = self.buf.len() - rest.len();
                self.buf.advance(consumed);
                self.need = 0;
                frame(value).map(Some)
            }
            Err(CborError::Io(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                self.need = output_len(&self.buf).unwrap_or(0);
                match self.need.max(self.buf.len()) > MAX_ITEM_BYTES {
                    true => Err(Error::ResponseTooLarge {
                        limit: MAX_ITEM_BYTES,
                    }),
                    false => Ok(None),
                }
            }
            Err(CborError::RecursionLimitExceeded) => {
                Err(malformed("values are nested too deeply"))
            }
            Err(CborError::Syntax(offset)) => {
                Err(malformed(&format!("invalid CBOR at byte {offset}")))
            }
            Err(CborError::Semantic(_, what)) => Err(malformed(&what)),
            Err(CborError::Io(err)) => Err(malformed(&err.to_string())),
        }
    }

    /// Checks that the stream did not end in the middle of an item.
    pub(crate) fn finish(&self) -> Result<()> {
        match self.buf.is_empty() {
            true => Ok(()),
            false => Err(Error::Truncated(
                "the command stream ended in the middle of an item".into(),
            )),
        }
    }
}

/// The length of an output item, from its first headers: the only items
/// that get large, so they are not parsed again for every chunk.
fn output_len(buf: &[u8]) -> Option<usize> {
    let mut decoder = Decoder::from(buf);
    let (Header::Array(Some(2)), Header::Positive(STDOUT | STDERR), Header::Bytes(Some(len))) = (
        decoder.pull().ok()?,
        decoder.pull().ok()?,
        decoder.pull().ok()?,
    ) else {
        return None;
    };
    Some(decoder.offset().saturating_add(len))
}

fn frame(value: Value) -> Result<Frame> {
    let Value::Array(items) = value else {
        return Err(malformed("an item is not an array"));
    };
    let Ok([kind, payload]) = <[Value; 2]>::try_from(items) else {
        return Err(malformed("an item is not a [type, payload] pair"));
    };
    let Value::Integer(kind) = kind else {
        return Err(malformed("an item's type is not an integer"));
    };
    match u64::try_from(kind) {
        Ok(kind @ (STDOUT | STDERR)) => {
            let Value::Bytes(data) = payload else {
                return Err(malformed("output is not a byte string"));
            };
            Ok(match kind {
                STDOUT => Frame::Stdout(data.into()),
                _ => Frame::Stderr(data.into()),
            })
        }
        Ok(ERROR) => error_record(&payload),
        Ok(COMMAND) => Ok(Frame::Command(Record(payload))),
        _ => Ok(Frame::Other),
    }
}

fn error_record(payload: &Value) -> Result<Frame> {
    #[derive(Deserialize)]
    struct ErrorRecord {
        code: String,
        message: String,
    }
    let ErrorRecord { code, message } = payload
        .deserialized()
        .map_err(|_| malformed("an error record lacks a text code or message"))?;
    Ok(Frame::Error { code, message })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(major: u8, n: u64) -> Vec<u8> {
        let major = major << 5;
        match n {
            0..=23 => vec![major | n as u8],
            24..=0xff => vec![major | 24, n as u8],
            0x100..=0xffff => [vec![major | 25], (n as u16).to_be_bytes().to_vec()].concat(),
            0x1_0000..=0xffff_ffff => {
                [vec![major | 26], (n as u32).to_be_bytes().to_vec()].concat()
            }
            _ => [vec![major | 27], n.to_be_bytes().to_vec()].concat(),
        }
    }

    fn uint(n: u64) -> Vec<u8> {
        head(0, n)
    }

    fn bytes(data: &[u8]) -> Vec<u8> {
        [head(2, data.len() as u64), data.to_vec()].concat()
    }

    fn text(s: &str) -> Vec<u8> {
        [head(3, s.len() as u64), s.as_bytes().to_vec()].concat()
    }

    fn array(items: &[Vec<u8>]) -> Vec<u8> {
        [head(4, items.len() as u64), items.concat()].concat()
    }

    fn map(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let body: Vec<u8> = entries
            .iter()
            .flat_map(|(key, value)| [text(key), value.clone()].concat())
            .collect();
        [head(5, entries.len() as u64), body].concat()
    }

    const NULL: u8 = 0xf6;

    fn record(exit_code: Option<u64>) -> Vec<u8> {
        array(&[
            uint(COMMAND),
            map(&[
                ("id", text("cmd_1")),
                ("name", text("sh")),
                ("args", array(&[text("-c"), text("exit 3")])),
                ("cwd", text("/vercel/sandbox")),
                ("sessionId", text("sbx_1")),
                ("exitCode", exit_code.map_or(vec![NULL], uint)),
                ("startedAt", uint(1_700_000_000_000)),
                ("futureField", array(&[bytes(b"x"), vec![0xf5]])),
            ]),
        ])
    }

    fn stream() -> Vec<u8> {
        [
            record(None),
            array(&[uint(STDOUT), bytes(b"out \xff\n")]),
            array(&[uint(STDERR), bytes(b"")]),
            array(&[uint(STDERR), bytes(&[b'e'; 300])]),
            record(Some(3)),
        ]
        .concat()
    }

    fn decode_in(chunks: &[&[u8]]) -> Result<Vec<Frame>> {
        let mut decoder = FrameDecoder::default();
        let mut frames = Vec::new();
        for chunk in chunks {
            decoder.push(chunk);
            while let Some(frame) = decoder.next_frame()? {
                frames.push(frame);
            }
        }
        decoder.finish()?;
        Ok(frames)
    }

    fn summary(frames: Vec<Frame>) -> Vec<String> {
        frames
            .into_iter()
            .map(|frame| match frame {
                Frame::Stdout(data) => format!("out {data:?}"),
                Frame::Stderr(data) => format!("err {}", data.len()),
                Frame::Error { code, message } => format!("error {code} {message}"),
                Frame::Command(record) => {
                    let info = record.decode().unwrap();
                    format!("cmd {} {:?} {:?}", info.id, info.args, info.exit_code)
                }
                Frame::Other => "other".to_owned(),
            })
            .collect()
    }

    // @lat: [[tests#vercel-sandbox#Command stream frames are cut at any byte boundary]]
    #[test]
    fn frames_are_cut_at_any_byte_boundary() {
        let body = stream();
        let whole = summary(decode_in(&[&body]).unwrap());
        assert_eq!(
            whole,
            [
                r#"cmd cmd_1 ["-c", "exit 3"] None"#,
                r#"out b"out \xff\n""#,
                "err 0",
                "err 300",
                r#"cmd cmd_1 ["-c", "exit 3"] Some(3)"#,
            ]
        );
        for split in 0..=body.len() {
            let (a, b) = body.split_at(split);
            assert_eq!(
                summary(decode_in(&[a, b]).unwrap()),
                whole,
                "split at {split}"
            );
        }
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        assert_eq!(summary(decode_in(&bytes).unwrap()), whole);
    }

    // @lat: [[tests#vercel-sandbox#Command stream truncation is told from malformed data]]
    #[test]
    fn truncation_is_told_from_malformed_data() {
        let body = stream();
        let mut clean_ends = Vec::new();
        for end in 1..=body.len() {
            match decode_in(&[body.get(..end).unwrap()]) {
                Ok(frames) => clean_ends.push(frames.len()),
                Err(Error::Truncated(_)) => {}
                Err(err) => panic!("cut at {end}: {err}"),
            }
        }
        assert_eq!(
            clean_ends,
            [1, 2, 3, 4, 5],
            "only item boundaries end cleanly"
        );

        let cases: [(&str, Vec<u8>); 9] = [
            ("not an array", uint(1)),
            ("pair", array(&[uint(STDOUT)])),
            ("pair", array(&[uint(STDOUT), bytes(b"a"), bytes(b"b")])),
            ("byte string", array(&[uint(STDOUT), text("text")])),
            ("not an integer", array(&[text("1"), bytes(b"a")])),
            (
                "invalid CBOR",
                array(&[uint(ERROR), vec![0x62, 0xc3, 0x28]]),
            ),
            ("malformed command stream", vec![0x1c]),
            ("malformed command stream", vec![0xff]),
            (
                "code or message",
                array(&[uint(ERROR), map(&[("code", uint(1))])]),
            ),
        ];
        for (what, body) in cases {
            let err = decode_in(&[&body]).unwrap_err();
            assert!(matches!(err, Error::UnexpectedResponse(_)), "{what}: {err}");
            assert!(err.to_string().contains(what), "{what}: {err}");
        }

        let mut nested = vec![0x81; 40];
        nested.push(0x01);
        let err = decode_in(&[&nested]).unwrap_err();
        assert!(err.to_string().contains("nested"), "{err}");

        let huge = [head(4, 2), uint(STDOUT), head(2, 1 << 40)].concat();
        let err = decode_in(&[&huge]).unwrap_err();
        assert!(matches!(err, Error::ResponseTooLarge { .. }), "{err}");
    }

    // @lat: [[tests#vercel-sandbox#Command stream output is sized from its headers]]
    #[test]
    fn output_is_sized_from_its_headers() {
        let item = array(&[uint(STDERR), bytes(&[b'e'; 5000])]);
        let mut decoder = FrameDecoder::default();
        decoder.push(item.get(..10).unwrap());
        assert!(decoder.next_frame().unwrap().is_none());
        assert_eq!(decoder.need, item.len());

        decoder.push(item.get(10..).unwrap());
        assert!(
            matches!(decoder.next_frame().unwrap(), Some(Frame::Stderr(data)) if data.len() == 5000)
        );
        assert_eq!(decoder.need, 0);

        let mut decoder = FrameDecoder::default();
        decoder.push(&[head(4, 2), uint(STDOUT)].concat());
        assert!(decoder.next_frame().unwrap().is_none());
        assert_eq!(decoder.need, 0, "not yet sized");
        decoder.push(&[head(5, 1), text("a")].concat());
        assert!(decoder.next_frame().unwrap().is_none());
        assert_eq!(decoder.need, 0, "not output");
    }

    // @lat: [[tests#vercel-sandbox#Command stream items of other types and encodings are read]]
    #[test]
    fn other_types_and_encodings_are_read() {
        let error = array(&[
            uint(ERROR),
            map(&[
                ("code", text("sandbox_stopped")),
                ("message", text("gone")),
                ("extra", uint(1)),
            ]),
        ]);
        // Indefinite-length byte and text strings, an indefinite array, a
        // tag, negative integers and floats.
        let indefinite = [
            vec![0x9f],
            uint(STDOUT),
            vec![0x5f],
            bytes(b"ab"),
            bytes(b"c"),
            vec![0xff, 0xff],
        ]
        .concat();
        let unknown = [
            array(&[uint(4), map(&[("a", vec![0xc1, 0x1a, 0, 0, 0, 1])])]),
            array(&[vec![0x20], vec![0xf9, 0x3c, 0x00]]),
            array(&[uint(0x81), vec![0xfb, 0, 0, 0, 0, 0, 0, 0, 0]]),
            array(&[uint(9), vec![0x7f, 0x61, b'h', 0x61, b'i', 0xff]]),
        ]
        .concat();
        let body = [error, indefinite, unknown].concat();
        assert_eq!(
            summary(decode_in(&[&body]).unwrap()),
            [
                "error sandbox_stopped gone",
                r#"out b"abc""#,
                "other",
                "other",
                "other",
                "other",
            ]
        );

        // Records are maps with the fields the SDK needs.
        let bad = [
            map(&[("id", text("cmd_1"))]),
            uint(1),
            map(&[("id", bytes(b"cmd_1"))]),
        ];
        for payload in bad {
            let body = array(&[uint(COMMAND), payload]);
            let frames = decode_in(&[&body]).unwrap();
            let Some(Frame::Command(record)) = frames.into_iter().next() else {
                panic!("not a record");
            };
            let err = record.decode().unwrap_err();
            assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
        }
    }
}
