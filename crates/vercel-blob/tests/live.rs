//! End-to-end tests against the real Vercel Blob service.
//!
//! Ignored by default. Run with tokens for a public and a private scratch
//! store (each test cleans up the blobs it creates):
//!
//! ```sh
//! VERCEL_BLOB_LIVE_PUBLIC_TOKEN=vercel_blob_rw_... \
//! VERCEL_BLOB_LIVE_PRIVATE_TOKEN=vercel_blob_rw_... \
//!   cargo test -p vercel-blob --test live -- --ignored --test-threads 1
//! ```
//!
//! The OIDC test instead takes a Vercel OIDC token for a project the store is
//! connected to (`vercel project token <project>`) and the store's id:
//! `VERCEL_BLOB_LIVE_OIDC_TOKEN=... VERCEL_BLOB_LIVE_OIDC_STORE_ID=store_...`.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use vercel_blob::{Access, BlobClient, Error, ListMode, Token};

const PUBLIC_TOKEN_ENV: &str = "VERCEL_BLOB_LIVE_PUBLIC_TOKEN";
const PRIVATE_TOKEN_ENV: &str = "VERCEL_BLOB_LIVE_PRIVATE_TOKEN";

fn token(var: &str) -> Token {
    vercel_blob::vercel_core::env::token(var)
        .unwrap()
        .unwrap_or_else(|| panic!("set {var} to a scratch store's read-write token"))
}

fn context() -> vercel_blob::vercel_core::Context {
    vercel_blob::vercel_core::Context::from_env().unwrap()
}

fn client(var: &str) -> BlobClient {
    BlobClient::builder(&context())
        .token(token(var))
        .build()
        .unwrap()
}

/// A unique prefix per run, so concurrent runs never collide.
fn prefix(test: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!(
        "vercel-rs-live/{test}/{millis}-{:04x}/",
        std::process::id() & 0xffff
    )
}

/// Deletes blobs under `prefix`; with `min_age`, only those uploaded at least
/// that long ago (by the server's clock, which may differ from ours).
async fn delete_under(blob: &BlobClient, prefix: &str, min_age: Option<Duration>) {
    let cutoff = min_age.map(|age| SystemTime::now() - age);
    let mut urls = Vec::new();
    let mut pages = blob.list().prefix(prefix).pages();
    while let Some(page) = pages.next_page().await {
        urls.extend(
            page.unwrap()
                .blobs
                .into_iter()
                .filter(|b| cutoff.is_none_or(|cutoff| b.uploaded_at <= cutoff))
                .map(|b| b.url),
        );
    }
    if !urls.is_empty() {
        blob.delete(urls).send().await.unwrap();
    }
}

/// Deletes everything under `prefix`.
async fn cleanup(blob: &BlobClient, prefix: &str) {
    delete_under(blob, prefix, None).await;
}

/// A client for `var`'s store, after sweeping blobs left behind by earlier
/// runs of `test` that failed before cleaning up. Only runs older than an hour
/// are swept, so concurrent runs never delete each other's blobs.
async fn client_for(var: &str, test: &str) -> BlobClient {
    let blob = client(var);
    delete_under(
        &blob,
        &format!("vercel-rs-live/{test}/"),
        Some(Duration::from_secs(3600)),
    )
    .await;
    blob
}

// @lat: [[tests#vercel-blob#Public store round trip]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PUBLIC_TOKEN"]
async fn public_store_round_trip() {
    let blob = client_for(PUBLIC_TOKEN_ENV, "public").await;
    let prefix = prefix("public");
    let path = format!("{prefix}hello world.txt");

    // put
    let put = blob
        .put(&path, "hello, blob")
        .content_type("text/plain")
        .send()
        .await
        .unwrap();
    assert_eq!(put.pathname, path);
    assert_eq!(put.content_type, "text/plain");
    assert!(
        put.url.contains(".public.blob.vercel-storage.com/"),
        "{put:?}"
    );
    assert!(put.download_url.contains("download=1"), "{put:?}");
    assert!(put.etag.is_some(), "API v12 returns ETags: {put:?}");

    // A second put to the same pathname fails unless overwriting is allowed.
    let err = blob.put(&path, "again").send().await.unwrap_err();
    assert!(
        matches!(err, Error::BadRequest(_)),
        "duplicate put: {err:?}"
    );
    blob.put(&path, "hello, blob!")
        .allow_overwrite(true)
        .content_type("text/plain")
        .send()
        .await
        .unwrap();

    let suffixed = blob
        .put(&path, "x")
        .add_random_suffix(true)
        .send()
        .await
        .unwrap();
    assert_ne!(suffixed.pathname, path);
    assert!(
        suffixed
            .pathname
            .starts_with(&format!("{prefix}hello world-"))
    );

    // head, by URL and by pathname
    let head = blob.head(&put.url).send().await.unwrap();
    assert_eq!(head.pathname, path);
    assert_eq!(head.size, 12);
    assert!(head.etag.is_some(), "{head:?}");
    let age = SystemTime::now()
        .duration_since(head.uploaded_at)
        .unwrap_or_default();
    assert!(age < Duration::from_secs(600), "uploaded_at {age:?} ago");
    assert_eq!(blob.head(&path).send().await.unwrap().url, head.url);

    // get, by pathname (URL built from the token's store id), bypassing the cache
    let got = blob.get(&path).use_cache(false).send().await.unwrap();
    assert_eq!(got.url(), put.url);
    assert_eq!(got.content_type(), Some("text/plain"));
    let etag = got.etag().map(str::to_owned);
    assert_eq!(got.bytes().await.unwrap(), "hello, blob!");

    // Conditional get with the ETag.
    if let Some(etag) = etag {
        let got = blob
            .get(&put.url)
            .use_cache(false)
            .if_none_match(etag)
            .send()
            .await
            .unwrap();
        assert!(got.is_not_modified(), "status {}", got.status());
    }

    // copy and create_folder
    let copy_path = format!("{prefix}copy.txt");
    let copied = blob.copy(&path, &copy_path).send().await.unwrap();
    assert_eq!(copied.pathname, copy_path);
    assert_eq!(blob.head(&copied.url).send().await.unwrap().size, 12);
    let folder = blob
        .create_folder(format!("{prefix}dir"))
        .send()
        .await
        .unwrap();
    assert_eq!(folder.pathname, format!("{prefix}dir/"));
    blob.put(format!("{prefix}dir/nested.txt"), "n")
        .send()
        .await
        .unwrap();

    // list: paginated and folded
    let mut pathnames = Vec::new();
    let mut page_count = 0;
    let mut pages = blob.list().prefix(&prefix).limit(2).pages();
    while let Some(page) = pages.next_page().await {
        let page = page.unwrap();
        page_count += 1;
        pathnames.extend(page.blobs.into_iter().map(|b| b.pathname));
    }
    pathnames.sort();
    let mut expected = vec![
        copy_path.clone(),
        format!("{prefix}dir/"),
        format!("{prefix}dir/nested.txt"),
        path.clone(),
        suffixed.pathname.clone(),
    ];
    expected.sort();
    assert_eq!(pathnames, expected);
    assert!(
        page_count >= 3,
        "limit 2 over 5 blobs gave {page_count} pages"
    );

    let folded = blob
        .list()
        .prefix(&prefix)
        .mode(ListMode::Folded)
        .send()
        .await
        .unwrap();
    assert_eq!(folded.folders, [format!("{prefix}dir/")]);
    assert!(
        folded
            .blobs
            .iter()
            .all(|b| !b.pathname.contains("/dir/nested")),
        "{folded:?}"
    );

    // delete, then the blob is gone
    cleanup(&blob, &prefix).await;
    let err = blob.head(&put.url).send().await.unwrap_err();
    assert!(err.is_not_found(), "head after delete: {err:?}");
    let err = blob
        .get(&put.url)
        .use_cache(false)
        .send()
        .await
        .unwrap_err();
    assert!(err.is_not_found(), "get after delete: {err:?}");
    assert!(
        blob.list()
            .prefix(&prefix)
            .send()
            .await
            .unwrap()
            .blobs
            .is_empty()
    );
}

// @lat: [[tests#vercel-blob#Private store requires the token]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PRIVATE_TOKEN"]
async fn private_store_requires_the_token() {
    let blob = client_for(PRIVATE_TOKEN_ENV, "private").await;
    let prefix = prefix("private");
    let path = format!("{prefix}secret.json");

    let put = blob
        .put(&path, r#"{"ok":true}"#)
        .access(Access::Private)
        .content_type("application/json")
        .send()
        .await
        .unwrap();
    assert!(
        put.url.contains(".private.blob.vercel-storage.com/"),
        "{put:?}"
    );

    let got = blob
        .get(&path)
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap(), r#"{"ok":true}"#);
    // By URL, the private host alone selects the token.
    let got = blob.get(&put).send().await.unwrap();
    assert_eq!(got.bytes().await.unwrap(), r#"{"ok":true}"#);

    // Without credentials the blob is not readable.
    let anonymous = blob.get(&put.url).access(Access::Public).send().await;
    assert!(anonymous.is_err(), "private blob readable without token");
    eprintln!("anonymous private get: {:?}", anonymous.err());

    cleanup(&blob, &prefix).await;
}

// @lat: [[tests#vercel-blob#OIDC round trip]]
#[tokio::test]
#[ignore = "requires network, VERCEL_BLOB_LIVE_OIDC_TOKEN and VERCEL_BLOB_LIVE_OIDC_STORE_ID"]
async fn oidc_round_trip() {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| panic!("set {name}"))
    };
    // Only the OIDC token and the store id: no read-write token to fall back on.
    let context = vercel_blob::vercel_core::Context::builder()
        .env(vercel_blob::vercel_core::env::Env::from_iter([
            ("BLOB_STORE_ID", var("VERCEL_BLOB_LIVE_OIDC_STORE_ID")),
            ("VERCEL_OIDC_TOKEN", var("VERCEL_BLOB_LIVE_OIDC_TOKEN")),
        ]))
        .build()
        .unwrap();
    let blob = BlobClient::new(&context).unwrap();
    delete_under(
        &blob,
        "vercel-rs-live/oidc/",
        Some(Duration::from_secs(3600)),
    )
    .await;
    let prefix = prefix("oidc");
    let path = format!("{prefix}hello.txt");

    let put = blob
        .put(&path, "hello over OIDC")
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    let head = blob.head(&put).await.unwrap();
    assert_eq!(head.size, 15);
    // By pathname: the URL is built from BLOB_STORE_ID, then downloaded with
    // the OIDC token.
    let got = blob
        .get(&path)
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap(), "hello over OIDC");
    let page = blob.list().prefix(&prefix).send().await.unwrap();
    assert_eq!(page.blobs.len(), 1);

    cleanup(&blob, &prefix).await;
    let page = blob.list().prefix(&prefix).send().await.unwrap();
    assert!(page.blobs.is_empty(), "{page:?}");
}

// @lat: [[tests#vercel-blob#Invalid token is rejected without retries]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PUBLIC_TOKEN"]
async fn invalid_token_is_rejected() {
    // Same store id, wrong secret: the service must refuse without retrying.
    let real = token(PUBLIC_TOKEN_ENV);
    let store_id = real.expose().split('_').nth(3).unwrap().to_owned();
    let blob = BlobClient::builder(&context())
        .token(format!("vercel_blob_rw_{store_id}_notthesecret"))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let err = blob
        .put(prefix("invalid") + "x.txt", "x")
        .send()
        .await
        .unwrap_err();
    eprintln!("invalid token: {err:?}");
    assert!(matches!(err, Error::Forbidden(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "was retried");
}

/// Incompressible bytes, so the CDN cannot shrink the transfer.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

// @lat: [[tests#vercel-blob#Multipart upload round trip]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PUBLIC_TOKEN"]
async fn multipart_upload_round_trip() {
    let client = client_for(PUBLIC_TOKEN_ENV, "multipart").await;
    let prefix = prefix("multipart");
    let body = noise(BlobClient::MULTIPART_PART_SIZE + 1024 * 1024);

    let put = client
        .put(format!("{prefix}auto.bin"), body.clone())
        .content_type("application/octet-stream")
        .multipart(true)
        .send()
        .await
        .unwrap();
    assert_eq!(client.head(&put).await.unwrap().size, body.len() as u64);
    let got = client.get(&put).await.unwrap().bytes().await.unwrap();
    assert!(got == body, "multipart blob differs from the upload");

    // Manual parts, completed out of order.
    let upload = client
        .create_multipart_upload(format!("{prefix}manual.bin"))
        .await
        .unwrap();
    let (first, second) = body.split_at(BlobClient::MULTIPART_MIN_PART_SIZE);
    let p2 = upload.upload_part(2, second.to_vec()).await.unwrap();
    let p1 = upload.upload_part(1, first.to_vec()).await.unwrap();
    let manual = upload.complete([p2, p1]).await.unwrap();
    assert_eq!(client.head(&manual).await.unwrap().size, body.len() as u64);

    cleanup(&client, &prefix).await;
}

// @lat: [[tests#vercel-blob#Blocking round trip]]
#[cfg(feature = "blocking")]
#[test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PRIVATE_TOKEN"]
fn blocking_round_trip() {
    use std::io::Read;

    let client = vercel_blob::blocking::BlobClient::builder(
        &vercel_blob::vercel_core::blocking::Context::from_env().unwrap(),
    )
    .token(token(PRIVATE_TOKEN_ENV))
    .build()
    .unwrap();
    let prefix = prefix("blocking");
    let put = client
        .put(format!("{prefix}sync.txt"), "written synchronously")
        .access(Access::Private)
        .send()
        .unwrap();
    let mut text = String::new();
    client
        .get(&put)
        .send()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "written synchronously");
    let listed: Vec<_> = client
        .list()
        .prefix(&prefix)
        .pages()
        .flat_map(|page| page.unwrap().blobs)
        .collect();
    assert_eq!(listed.len(), 1);
    client.delete(listed.iter()).send().unwrap();
    assert!(client.head(&put).send().unwrap_err().is_not_found());
}

// @lat: [[tests#vercel-blob#Literal pathnames round trip]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PUBLIC_TOKEN"]
async fn literal_pathnames_round_trip() {
    let client = client_for(PUBLIC_TOKEN_ENV, "pathnames").await;
    let prefix = prefix("pathnames");
    let names = [
        "a%20b.txt",
        "a b.txt",
        "back\\slash.txt",
        "q?x=1#frag.txt",
        "plus+sign.txt",
        "naïve/ü€😀.txt",
        "trailing.",
        "space .txt",
        "empty.bin",
    ];
    for (i, name) in names.iter().enumerate() {
        let pathname = format!("{prefix}{name}");
        let body = if *name == "empty.bin" {
            String::new()
        } else {
            format!("blob #{i}")
        };
        let put = client.put(&pathname, body.clone()).send().await.unwrap();
        assert_eq!(put.pathname, pathname, "service kept the literal pathname");

        // By pathname: our URL must address the same blob as the service's.
        let by_path = client.get(&pathname).send().await.unwrap();
        assert_eq!(by_path.url(), put.url, "{name:?}: constructed URL differs");
        assert_eq!(by_path.pathname(), pathname);
        assert_eq!(by_path.bytes().await.unwrap(), body, "{name:?} by pathname");

        // By the returned URL: same blob, same decoded pathname.
        let by_url = client.get(&put).send().await.unwrap();
        assert_eq!(by_url.pathname(), pathname, "{name:?}: pathname metadata");
        assert_eq!(by_url.bytes().await.unwrap(), body, "{name:?} by URL");
    }
    cleanup(&client, &prefix).await;
}

/// A stream of fixed chunks.
struct Chunks(std::collections::VecDeque<bytes::Bytes>);

impl futures_core::Stream for Chunks {
    type Item = Result<bytes::Bytes, std::io::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.pop_front().map(Ok))
    }
}

// @lat: [[tests#vercel-blob#File and stream uploads round trip]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PUBLIC_TOKEN"]
async fn file_and_stream_uploads_round_trip() {
    let client = client_for(PUBLIC_TOKEN_ENV, "files").await;
    let prefix = prefix("files");
    let body = noise(BlobClient::MULTIPART_PART_SIZE + 3 * 1024 * 1024);
    let path = std::env::temp_dir().join(format!("vercel-rs-live-{}.bin", std::process::id()));
    std::fs::write(&path, &body).unwrap();
    let chunks = || {
        Chunks(
            body.chunks(256 * 1024)
                .map(bytes::Bytes::copy_from_slice)
                .collect(),
        )
    };

    let uploads = [
        client
            .put_file(format!("{prefix}file.bin"), &path)
            .await
            .unwrap(),
        client
            .put_file(format!("{prefix}file-mp.bin"), &path)
            .multipart(true)
            .await
            .unwrap(),
        client
            .put_stream(format!("{prefix}stream.bin"), chunks())
            .await
            .unwrap(),
        client
            .put_stream(format!("{prefix}stream-mp.bin"), chunks())
            .multipart(true)
            .await
            .unwrap(),
    ];
    for put in &uploads {
        let target = path.with_extension("download");
        let written = client
            .get(put)
            .await
            .unwrap()
            .save_to(&target)
            .await
            .unwrap();
        assert_eq!(written, body.len() as u64, "{}", put.pathname);
        assert!(
            std::fs::read(&target).unwrap() == body,
            "{} differs",
            put.pathname
        );
        std::fs::remove_file(&target).unwrap();
    }
    std::fs::remove_file(&path).unwrap();
    cleanup(&client, &prefix).await;
}

// @lat: [[tests#vercel-blob#Empty multipart uploads preserve put semantics]]
#[tokio::test]
#[ignore = "requires network and VERCEL_BLOB_LIVE_PRIVATE_TOKEN"]
async fn empty_multipart_uploads_preserve_put_semantics() {
    let client = client_for(PRIVATE_TOKEN_ENV, "empty-multipart").await;
    let prefix = prefix("empty-multipart");
    let put = client
        .put(format!("{prefix}empty.bin"), "")
        .access(Access::Private)
        .multipart(true)
        .send()
        .await
        .unwrap();
    let read = client.get(&put).use_cache(false).send().await.unwrap();
    assert!(read.bytes().await.unwrap().is_empty());
    cleanup(&client, &prefix).await;
}

// @lat: [[tests#vercel-blob#Sync replaces edits that preserve file size]]
#[tokio::test]
#[ignore = "requires network, VERCEL_BLOB_LIVE_PRIVATE_TOKEN and `cargo build --example sync`"]
async fn sync_replaces_edits_that_preserve_file_size() {
    let client = client_for(PRIVATE_TOKEN_ENV, "sync").await;
    let prefix = prefix("sync");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("same-size.txt");
    std::fs::write(&file, "hello").unwrap();
    let sync =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/examples/sync");
    let run = || {
        let output = std::process::Command::new(&sync)
            .arg(dir.path())
            .arg(prefix.trim_end_matches('/'))
            .env("BLOB_READ_WRITE_TOKEN", token(PRIVATE_TOKEN_ENV).expose())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run();
    std::fs::write(&file, "jello").unwrap();
    run();
    let stored = client
        .get(format!("{prefix}same-size.txt"))
        .access(Access::Private)
        .use_cache(false)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    cleanup(&client, &prefix).await;
    assert_eq!(stored, "jello");
}
