//! Additional live probes for API contracts that ordinary round trips miss.
//! Run explicitly against a private scratch store, after building `sync`.
#![allow(clippy::unwrap_used)] // Test helpers report configuration failures by panicking.

use std::time::{SystemTime, UNIX_EPOCH};

use vercel_blob::{Access, BlobClient, BlobRef, RetryPolicy, Token};

fn token() -> Token {
    vercel_blob::vercel_core::env::token("VERCEL_BLOB_LIVE_PRIVATE_TOKEN")
        .unwrap()
        .unwrap()
}

fn client() -> BlobClient {
    BlobClient::builder()
        .token(token())
        .retry(RetryPolicy::none())
        .build()
        .unwrap()
}

fn prefix(name: &str) -> String {
    format!(
        "vercel-rs-review/{name}/{}-{}/",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        std::process::id()
    )
}

// @lat: [[tests#vercel-blob#Upload and download pathname contracts agree]]
#[tokio::test]
#[ignore = "requires VERCEL_BLOB_LIVE_PRIVATE_TOKEN and network"]
async fn upload_and_download_pathname_contracts_agree() {
    let client = client();
    let prefix = prefix("edges");
    let mut failures = Vec::new();
    for (index, name) in [
        "plain.txt",
        "dot/../parent.txt",
        "dot/./current.txt",
        "trailing.",
        "space .txt",
        "control\nline.txt",
        "%2e%2e/literal.txt",
        "empty.bin",
    ]
    .iter()
    .enumerate()
    {
        let pathname = format!("{prefix}{name}");
        let body = if *name == "empty.bin" {
            String::new()
        } else {
            format!("body {index}")
        };
        let uploaded = client
            .put(&pathname, body.clone())
            .access(Access::Private)
            .await;
        match uploaded {
            Err(error) => eprintln!("{name:?}: upload rejected: {error}"),
            Ok(put) => {
                eprintln!(
                    "{name:?}: upload accepted, pathname={:?}, URL={}",
                    put.pathname, put.url
                );
                for (kind, target) in [
                    ("pathname", BlobRef::pathname(&put.pathname)),
                    ("result", BlobRef::from(&put)),
                ] {
                    match client
                        .get(target)
                        .access(Access::Private)
                        .use_cache(false)
                        .await
                    {
                        Ok(got) => {
                            if got.pathname() != put.pathname {
                                failures.push(format!(
                                    "{name:?} by {kind}: pathname {:?} != {:?}",
                                    got.pathname(),
                                    put.pathname
                                ));
                            }
                            match got.bytes().await {
                                Ok(bytes) if bytes == body => (),
                                result => {
                                    failures.push(format!("{name:?} by {kind}: bytes {result:?}"))
                                }
                            }
                        }
                        Err(error) => failures.push(format!("{name:?} by {kind}: {error}")),
                    }
                }
                // Encode separators as well for cleanup: this keeps a URL
                // parser from normalizing dot segments before the service
                // decodes the storage key. Ordinary deletes of these names
                // are acknowledged without actually removing them.
                let mut cleanup_url = vercel_blob::Url::parse(&put.url).unwrap();
                cleanup_url.set_path(
                    &percent_encoding::utf8_percent_encode(
                        &put.pathname,
                        percent_encoding::NON_ALPHANUMERIC,
                    )
                    .to_string(),
                );
                client.delete([cleanup_url]).await.unwrap();
            }
        }
    }
    assert!(
        client
            .list()
            .prefix(&prefix)
            .await
            .unwrap()
            .blobs
            .is_empty()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// @lat: [[tests#vercel-blob#Empty multipart uploads preserve put semantics]]
#[tokio::test]
#[ignore = "requires VERCEL_BLOB_LIVE_PRIVATE_TOKEN and network"]
async fn empty_multipart_uploads_preserve_put_semantics() {
    let client = client();
    let prefix = prefix("empty");
    // The automatic multipart API should also support the empty body accepted by put.
    let empty = client
        .put(format!("{prefix}empty-multipart.bin"), "")
        .access(Access::Private)
        .multipart(true)
        .await;
    match empty {
        Ok(put) => {
            let result = client
                .get(&put)
                .use_cache(false)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            assert!(result.is_empty());
            client.delete([&put]).await.unwrap();
        }
        Err(error) => panic!("empty multipart: {error}"),
    }
}

// @lat: [[tests#vercel-blob#Sync replaces edits that preserve file size]]
#[tokio::test]
#[ignore = "requires private scratch token, network, and cargo build --example sync"]
async fn sync_replaces_edits_that_preserve_file_size() {
    let client = client();
    let prefix = prefix("sync");
    let dir = std::env::temp_dir().join(format!("vercel-rs-review-sync-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("same-size.txt");
    std::fs::write(&file, "hello").unwrap();
    let executable =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/examples/sync");
    let run = || {
        std::process::Command::new(&executable)
            .arg(&dir)
            .arg(prefix.trim_end_matches('/'))
            .arg("--private")
            .env("BLOB_READ_WRITE_TOKEN", token().expose())
            .output()
            .unwrap()
    };
    let first = run();
    std::fs::write(&file, "jello").unwrap();
    let second = run();
    let pathname = format!("{prefix}same-size.txt");
    let stored = client
        .get(&pathname)
        .access(Access::Private)
        .use_cache(false)
        .await;
    let stored = match stored {
        Ok(blob) => blob.bytes().await,
        Err(error) => Err(error),
    };
    client.delete([BlobRef::pathname(pathname)]).await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "stdout: {}\nstderr: {}\nstored bytes: {stored:?}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(stored.unwrap(), "jello");
}
