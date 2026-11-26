//! The blocking API against the scripted local server.
#![cfg(feature = "blocking")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::io::Read;

use serde_json::json;
use support::{MockServer, Reply, TOKEN, head_response, put_response};
use vercel_blob::blocking;

/// Runs the mock server on its own runtime; the test thread stays sync.
fn server(replies: impl IntoIterator<Item = Reply>) -> (tokio::runtime::Runtime, MockServer) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start(replies));
    (rt, server)
}

fn item(name: &str) -> serde_json::Value {
    json!({
        "url": format!("https://store123.public.blob.vercel-storage.com/{name}"),
        "downloadUrl": "d", "pathname": name, "size": 1,
        "uploadedAt": "2024-01-15T10:30:00.000Z",
    })
}

// @lat: [[tests#vercel-blob#Blocking client mirrors the async API]]
#[test]
fn blocking_client_mirrors_the_async_api() {
    let url = "https://store123.public.blob.vercel-storage.com/a.txt";
    let (_rt, server) = server([
        Reply::json(200, put_response("a.txt")),
        Reply::json(200, head_response(url, "a.txt")),
        Reply::body(200, "text/plain", "hello, blocking world"),
        Reply::json(
            200,
            json!({ "blobs": [item("a")], "cursor": "c1", "hasMore": true }),
        ),
        Reply::json(200, json!({ "blobs": [item("b")], "hasMore": false })),
        Reply::json(
            200,
            json!({ "blobs": [item("c")], "cursor": "c1", "hasMore": true }),
        ),
        Reply::json(200, json!({ "blobs": [item("d")], "hasMore": false })),
        Reply::json(200, json!({ "uploadId": "u", "key": "k" })),
        Reply::json(200, json!({ "etag": "e1" })),
        Reply::json(200, put_response("big.bin")),
        Reply::body(200, "application/json", "{}"),
    ]);
    let client = server.blocking_client();

    let put = client
        .put("a.txt", "hello")
        .allow_overwrite(true)
        .send()
        .unwrap();
    assert_eq!(put.pathname, "a.txt");
    assert_eq!(client.head(&put).send().unwrap().size, 5);

    // Downloads implement `io::Read`; the private URL selects the token.
    let mut got = client
        .get(server.blob_url("private", "a.txt"))
        .send()
        .unwrap();
    let mut text = String::new();
    got.read_to_string(&mut text).unwrap();
    assert_eq!(text, "hello, blocking world");
    assert_eq!(
        server.request(2).header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );

    let names: Vec<String> = client
        .list()
        .pages()
        .flat_map(|page| page.unwrap().blobs.into_iter().map(|b| b.pathname))
        .collect();
    assert_eq!(names, ["a", "b"]);
    let names: Vec<String> = client
        .list()
        .blobs()
        .map(|blob| blob.unwrap().pathname)
        .collect();
    assert_eq!(names, ["c", "d"]);

    let upload = client.create_multipart_upload("big.bin").send().unwrap();
    let part = upload.upload_part(1, vec![1u8; 10]).send().unwrap();
    assert_eq!(upload.complete([part]).send().unwrap().pathname, "big.bin");

    client.delete([&put]).send().unwrap();
    assert_eq!(server.requests().len(), 11);
}

// @lat: [[tests#vercel-blob#Blocking calls work from any thread without panicking]]
#[test]
fn blocking_calls_work_from_any_thread_without_panicking() {
    let url = "https://store123.public.blob.vercel-storage.com/a.txt";
    // The server runs on its own runtime: in real use it is remote.
    let (_server_rt, server) = server([
        Reply::json(200, head_response(url, "a.txt")),
        Reply::json(200, head_response(url, "a.txt")),
    ]);
    let client = blocking::BlobClient::builder(&server.blocking_context())
        .token(TOKEN)
        .api_url(server.api_url())
        .retry(vercel_blob::RetryPolicy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    // A current_thread runtime: blocking it must not starve the client.
    let app = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    app.block_on(async move {
        // Directly inside async code: holds up this thread, but the work
        // runs on the client's own runtime thread, so it completes.
        assert_eq!(client.head(url).send().unwrap().size, 5);

        // From `spawn_blocking`, the recommended way.
        let moved = client.clone();
        let head = tokio::task::spawn_blocking(move || moved.head(url).send())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.pathname, "a.txt");

        // Dropping the last clone inside a runtime must not panic.
        drop(client);
    });
    assert_eq!(server.requests().len(), 2);
}

// @lat: [[tests#vercel-blob#Empty reads return without waiting]]
#[test]
fn empty_reads_return_without_waiting() {
    let (_rt, server) = server([Reply::Partial {
        status: 200,
        total: 1024,
        body: b"first".to_vec(),
    }]);
    let client = blocking::BlobClient::builder(&server.blocking_context())
        .token(TOKEN)
        .api_url(server.api_url())
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    let mut got = client
        .get(server.blob_url("public", "slow.bin"))
        .send()
        .unwrap();

    // Before anything is buffered, and with the body stalled.
    let started = std::time::Instant::now();
    assert_eq!(got.read(&mut []).unwrap(), 0);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "empty read waited on the network: {:?}",
        started.elapsed()
    );

    // The body is intact: the bytes that did arrive are still readable.
    let mut buf = [0u8; 5];
    got.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"first");
    // Also with data buffered.
    assert_eq!(got.read(&mut []).unwrap(), 0);
}

// @lat: [[tests#vercel-blob#Blocking file and reader uploads]]
#[test]
fn blocking_file_and_reader_uploads() {
    let data: Vec<u8> = (0..9 * 1024 * 1024).map(|i| (i % 233) as u8).collect();
    let (_rt, server) = server([
        Reply::json(200, put_response("f.bin")),
        Reply::json(200, put_response("r.bin")),
        Reply::json(200, json!({ "uploadId": "u", "key": "k" })),
        Reply::json(200, json!({ "etag": "e1" })),
        Reply::json(200, json!({ "etag": "e2" })),
        Reply::json(200, put_response("r.bin")),
        Reply::body(200, "application/octet-stream", data.clone()),
    ]);
    let client = server.blocking_client();
    let path =
        std::env::temp_dir().join(format!("vercel-blob-blocking-{}.bin", std::process::id()));
    std::fs::write(&path, &data).unwrap();

    client.put_file("f.bin", &path).send().unwrap();
    assert!(server.request(0).body == data);

    // Any `Read`: one request by default, parts with `multipart`.
    client
        .put_reader("r.bin", std::io::Cursor::new(data.clone()))
        .send()
        .unwrap();
    assert!(server.request(1).body == data);
    client
        .put_reader("r.bin", std::fs::File::open(&path).unwrap())
        .multipart(true)
        .send()
        .unwrap();
    let parts: Vec<_> = server.requests()[3..5]
        .iter()
        .map(|r| r.body.len())
        .collect();
    assert_eq!(parts.iter().sum::<usize>(), data.len());

    let target = path.with_extension("saved");
    let written = client
        .get(server.blob_url("public", "f.bin"))
        .send()
        .unwrap()
        .save_to(&target)
        .unwrap();
    assert_eq!(written, data.len() as u64);
    assert!(std::fs::read(&target).unwrap() == data);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&target).unwrap();
}

// @lat: [[tests#vercel-blob#Buffered blocking saves share atomic persistence]]
#[test]
fn buffered_blocking_saves_share_atomic_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("saved.bin");
    std::fs::write(&target, b"old").unwrap();
    #[cfg(unix)]
    let default_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&target).unwrap().permissions().mode()
    };
    let download = || {
        blocking::GetBlob::from_response(
            "https://store123.public.blob.vercel-storage.com/a.bin",
            http::Response::new(bytes::Bytes::from_static(b"new")),
        )
        .unwrap()
    };
    assert_eq!(download().save_to(&target).unwrap(), 3);
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode(),
            default_mode
        );
    }

    // Persistence over a directory must fail without deleting the target or
    // any pre-existing neighboring file, and without leaking its own temp file.
    let directory = dir.path().join("directory");
    std::fs::create_dir(&directory).unwrap();
    let sentinel = dir.path().join("directory.existing.part");
    std::fs::write(&sentinel, b"keep").unwrap();
    assert!(download().save_to(&directory).is_err());
    assert!(directory.is_dir());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
}

// @lat: [[tests#vercel-blob#Blocking saves preserve destination permissions]]
#[cfg(unix)]
#[test]
fn blocking_saves_preserve_destination_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let modes = [None, Some(0o600), Some(0o640), Some(0o644)];
    let (_rt, server) = server(
        modes
            .iter()
            .map(|_| Reply::body(200, "application/octet-stream", "new")),
    );
    let client = server.blocking_client();
    let dir = tempfile::tempdir().unwrap();
    for buffered in [false, true] {
        for mode in modes {
            let target = dir
                .path()
                .join(format!("saved-{buffered}-{:o}.bin", mode.unwrap_or(0)));
            if let Some(mode) = mode {
                std::fs::write(&target, b"old").unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            let download = if buffered {
                blocking::GetBlob::from_response(
                    "https://store123.public.blob.vercel-storage.com/a.bin",
                    http::Response::new(bytes::Bytes::from_static(b"new")),
                )
                .unwrap()
            } else {
                client
                    .get(server.blob_url("public", "a.bin"))
                    .send()
                    .unwrap()
            };
            assert_eq!(download.save_to(&target).unwrap(), 3);
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                mode.unwrap_or(0o600),
                "buffered={buffered}, original permissions={mode:?}"
            );
        }
    }
}

// @lat: [[tests#vercel-blob#Blocking reads stay failed after an error]]
#[test]
fn blocking_reads_stay_failed_after_an_error() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start([Reply::Partial {
        status: 200,
        total: 100,
        body: b"0123456789".to_vec(),
    }]));
    let client = blocking::BlobClient::builder(&server.blocking_context())
        .token(TOKEN)
        .api_url(server.api_url())
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    let mut download = client
        .get(server.blob_url("public", "a.bin"))
        .send()
        .unwrap();
    let mut out = Vec::new();
    assert!(
        download.read_to_end(&mut out).is_err(),
        "the stalled body must fail"
    );
    // A later read must not look like a clean end of the blob.
    let mut buf = [0u8; 16];
    assert!(
        download.read(&mut buf).is_err(),
        "read after failure returned Ok"
    );
    assert!(download.chunk().is_err(), "chunk after failure returned Ok");
}

// @lat: [[tests#vercel-blob#Blocking not modified saves keep the target]]
#[test]
fn blocking_not_modified_saves_keep_the_target() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start([Reply::Respond {
        status: 304,
        headers: Vec::new(),
        body: Vec::new(),
    }]));
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("cached.txt");
    std::fs::write(&target, "cached copy").unwrap();
    let download = server
        .blocking_client()
        .get(server.blob_url("public", "a.txt"))
        .if_none_match("\"v1\"")
        .send()
        .unwrap();
    assert_eq!(download.save_to(&target).unwrap(), 0);
    assert_eq!(std::fs::read(&target).unwrap(), b"cached copy");
}

// @lat: [[tests#vercel-blob#Blocking uploads report progress]]
#[test]
fn blocking_uploads_report_progress() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start([Reply::json(200, put_response("a.bin"))]));
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    let reader = std::io::Cursor::new(vec![0u8; 100 * 1024]);
    server
        .blocking_client()
        .put_reader("a.bin", reader)
        .on_progress(move |p| sink.lock().unwrap().push((p.loaded, p.total)))
        .send()
        .unwrap();
    let events = events.lock().unwrap().clone();
    assert_eq!(events.first(), Some(&(0, None)));
    assert_eq!(events.last(), Some(&(100 * 1024, Some(100 * 1024))));
}

// @lat: [[tests#vercel-blob#Blocking callbacks cannot reenter the runtime]]
#[test]
fn blocking_callbacks_cannot_reenter_the_runtime() {
    let (_rt, server) = server([Reply::json(200, put_response("a.txt"))]);
    let client = server.blocking_client();
    let same_client = client.clone();
    let (results, received) = std::sync::mpsc::channel();
    client
        .put("a.txt", "hello")
        .on_progress(move |_| {
            // The callback runs on the runtime this nested call would need.
            let result = same_client.head("").send();
            results.send(result.map(drop)).unwrap();
        })
        .send()
        .unwrap();
    let err = received
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("nested call returned promptly")
        .unwrap_err();
    assert!(
        err.to_string().contains("cannot make a blocking SDK call"),
        "{err}"
    );
    assert_eq!(server.requests().len(), 1, "nested call sent nothing");
}
