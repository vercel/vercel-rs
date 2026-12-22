//! What `Rt` puts on the wire.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use vercel_runtime_ipc::{Level, Rt};

/// A writer the test can read back, which fails once `fail` is set.
#[derive(Clone, Default)]
struct Wire {
    bytes: Arc<Mutex<Vec<u8>>>,
    fail: Arc<Mutex<bool>>,
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if *self.fail.lock().unwrap() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.bytes.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn frames(bytes: &[u8]) -> Vec<Value> {
    assert_eq!(bytes.last(), Some(&0), "the last message is terminated");
    bytes[..bytes.len() - 1]
        .split(|b| *b == 0)
        .map(|frame| serde_json::from_slice(frame).unwrap())
        .collect()
}

// @lat: [[tests#vercel-runtime-ipc#Messages are NUL-delimited JSON in call order]]
#[test]
fn messages_are_nul_delimited_json_in_call_order() {
    let wire = Wire::default();
    let rt = Rt::from_writer(wire.clone());
    rt.server_started(Duration::from_millis(12), 3000).unwrap();
    let request = rt.clone().request("inv_1", 7);
    request.log(Level::Warn, "a\0b").unwrap();
    request.end().unwrap();

    let context = json!({ "invocationId": "inv_1", "requestId": 7 });
    assert_eq!(
        frames(&wire.bytes.lock().unwrap()),
        [
            json!({ "type": "server-started", "payload": { "initDuration": 12, "httpPort": 3000 } }),
            // The text is base64, so a NUL in it cannot end the message early.
            json!({ "type": "log", "payload": { "context": context, "message": "YQBi", "level": "warn" } }),
            json!({ "type": "end", "payload": { "context": context, "error": null } }),
        ]
    );
}

// @lat: [[tests#vercel-runtime-ipc#A failed write closes the connection]]
#[test]
fn a_failed_write_closes_the_connection() {
    let wire = Wire::default();
    let rt = Rt::from_writer(wire.clone());
    let request = rt.request("inv_1", 1);
    *wire.fail.lock().unwrap() = true;
    assert_eq!(request.end().unwrap_err().kind(), io::ErrorKind::TimedOut);

    // Nothing is written after the failure, even once the writer would work.
    *wire.fail.lock().unwrap() = false;
    assert_eq!(request.end().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(wire.bytes.lock().unwrap().is_empty());
}

// @lat: [[tests#vercel-runtime-ipc#Connects to the platform's socket]]
#[cfg(unix)]
#[test]
fn connects_to_the_platforms_socket() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();

    let rt = Rt::connect(&path).unwrap();
    let (mut platform, _) = listener.accept().unwrap();
    rt.request("inv_1", 2).end().unwrap();
    drop(rt);

    let mut received = Vec::new();
    platform.read_to_end(&mut received).unwrap();
    assert_eq!(frames(&received).len(), 1);
}
