//! Wire-level tests of every Blob operation against a scripted local server.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;
use support::{MockServer, Reply, TOKEN, head_response, put_response};
use vercel_blob::credentials::{self, BlobCredentials};
use vercel_blob::{
    Access, BlobClient, BlobRef, Error, Folder, HeadBlob, HeadBlobHeaders, ListBlob, ListMode,
    ListPage, Part, PutBlob, UploadProgress,
};

// @lat: [[tests#vercel-blob#Put sends the Blob wire format]]
#[tokio::test]
async fn put_sends_wire_format() {
    let server = MockServer::start([Reply::json(200, put_response("docs/a b.txt"))]).await;
    let put = server
        .client()
        .put("docs/a b.txt", "hello")
        .access(Access::Private)
        .content_type("text/plain")
        .add_random_suffix(true)
        .cache_control_max_age(Duration::from_secs(60))
        .send()
        .await
        .unwrap();
    assert_eq!(put.pathname, "docs/a b.txt");
    assert!(put.download_url.ends_with("?download=1"));

    let req = server.request(0);
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path(), "/api/blob");
    assert_eq!(req.param("pathname").as_deref(), Some("docs/a b.txt"));
    assert_eq!(req.body, b"hello");
    let expected = [
        ("authorization", format!("Bearer {TOKEN}")),
        ("x-api-version", "12".into()),
        ("x-api-blob-request-attempt", "0".into()),
        ("x-vercel-blob-access", "private".into()),
        ("x-content-type", "text/plain".into()),
        ("x-add-random-suffix", "1".into()),
        ("x-allow-overwrite", "0".into()),
        ("x-cache-control-max-age", "60".into()),
    ];
    for (name, value) in expected {
        assert_eq!(req.header(name), Some(value.as_str()), "{name}");
    }
    assert_eq!(req.header("x-vercel-blob-store-id"), Some("store123"));
    let request_id = req.header("x-api-blob-request-id").unwrap();
    assert!(request_id.starts_with("store123:"), "{request_id}");
    assert!(
        req.header("user-agent")
            .unwrap()
            .starts_with("vercel-rs-blob/")
    );
    assert_eq!(req.header("x-content-length"), None);
}

#[tokio::test]
async fn put_validates_before_sending() {
    let server = MockServer::start([]).await;
    let blob = server.client();
    for pathname in ["", "a//b", &"x".repeat(951)] {
        let err = blob.put(pathname, "x").send().await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{pathname:?}: {err}");
    }
    assert!(server.requests().is_empty());
}

// @lat: [[tests#vercel-blob#Retries transient failures with one request id]]
#[tokio::test]
async fn retries_transient_failures_with_one_request_id() {
    let server = MockServer::start([
        Reply::error(500, "internal_server_error", "boom"),
        Reply::body(502, "text/html", "<html>bad gateway</html>"),
        Reply::Drop,
        Reply::error(503, "service_unavailable", "busy"),
        Reply::json(200, put_response("a.txt")),
    ])
    .await;
    server
        .client_with_retries(4)
        .put("a.txt", "hello")
        .send()
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let id = requests[0].header("x-api-blob-request-id").unwrap();
    for (attempt, req) in requests.iter().enumerate() {
        assert_eq!(req.header("x-api-blob-request-id"), Some(id));
        assert_eq!(
            req.header("x-api-blob-request-attempt"),
            Some(attempt.to_string().as_str())
        );
        assert_eq!(req.body, b"hello", "body is resent on every attempt");
    }
}

// @lat: [[tests#vercel-blob#Does not retry client errors]]
#[tokio::test]
async fn does_not_retry_client_errors() {
    for (reply, check) in [
        (
            Reply::error(403, "forbidden", "no"),
            (|e: &Error| matches!(e, Error::Forbidden(_))) as fn(&Error) -> bool,
        ),
        (
            Reply::error(429, "rate_limited", "slow down").header("retry-after", "3"),
            |e| e.retry_after() == Some(Duration::from_secs(3)),
        ),
        (Reply::error(400, "something_new", "?"), |e| {
            matches!(e, Error::Api(_))
        }),
    ] {
        let server = MockServer::start([reply]).await;
        let err = server.client().put("a.txt", "x").send().await.unwrap_err();
        assert!(check(&err), "{err:?}");
        assert_eq!(server.requests().len(), 1, "{err:?} must not be retried");
    }
}

#[tokio::test]
async fn returns_last_error_when_retries_are_exhausted() {
    let server = MockServer::start([
        Reply::error(503, "service_unavailable", "busy"),
        Reply::error(503, "service_unavailable", "busy"),
        Reply::error(503, "service_unavailable", "still busy"),
    ])
    .await;
    let err = server
        .client_with_retries(2)
        .head("a.txt")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ServiceUnavailable(_)), "{err:?}");
    assert_eq!(err.api_error().unwrap().message, "still busy");
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn head_returns_metadata_and_not_found() {
    let url = "https://store123.public.blob.vercel-storage.com/a.txt";
    let server = MockServer::start([
        Reply::json(200, head_response(url, "a.txt")),
        Reply::error(404, "not_found", "The requested blob does not exist"),
    ])
    .await;
    let blob = server.client();
    let head = blob.head(url).send().await.unwrap();
    assert_eq!(head.size, 5);
    assert_eq!(
        head.uploaded_at,
        UNIX_EPOCH + Duration::from_secs(1_705_314_600)
    );
    let req = server.request(0);
    assert_eq!(req.method, "GET");
    assert_eq!(req.param("url").as_deref(), Some(url));

    let err = blob.head("missing.txt").send().await.unwrap_err();
    assert!(err.is_not_found(), "{err:?}");
    assert_eq!(err.status().map(|s| s.as_u16()), Some(404));
}

#[tokio::test]
async fn rejects_unexpected_success_bodies() {
    let server = MockServer::start([
        Reply::body(200, "text/html", "<html>login</html>"),
        Reply::body(200, "application/json", "{\"url\": 1}"),
    ])
    .await;
    let blob = server.client();
    let err = blob.head("a.txt").send().await.unwrap_err();
    assert!(
        matches!(&err, Error::UnexpectedContentType(Some(ct)) if ct == "text/html"),
        "{err:?}"
    );
    let err = blob.head("a.txt").send().await.unwrap_err();
    assert!(matches!(err, Error::Decode(_)), "{err:?}");
}

// @lat: [[tests#vercel-blob#List pages follow the cursor]]
#[tokio::test]
async fn list_pages_follow_the_cursor() {
    let item = |name: &str| {
        json!({
            "url": format!("https://store123.public.blob.vercel-storage.com/{name}"),
            "downloadUrl": "d", "pathname": name, "size": 1,
            "uploadedAt": "2024-01-15T10:30:00.000Z",
        })
    };
    let server = MockServer::start([
        Reply::json(
            200,
            json!({ "blobs": [item("a"), item("b")], "cursor": "c1", "hasMore": true }),
        ),
        Reply::json(
            200,
            json!({ "blobs": [item("c")], "cursor": "c2", "hasMore": false, "folders": ["x/"] }),
        ),
    ])
    .await;
    let mut pages = server
        .client()
        .list()
        .prefix("p/")
        .limit(2)
        .mode(ListMode::Folded)
        .pages();
    let mut names = Vec::new();
    let mut folders = Vec::new();
    while let Some(page) = pages.next_page().await {
        let page = page.unwrap();
        names.extend(page.blobs.into_iter().map(|b| b.pathname));
        folders.extend(page.folders);
    }
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(folders, ["x/"]);
    assert!(pages.next_page().await.is_none(), "stream stays finished");

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "stops when hasMore is false");
    for req in &requests {
        assert_eq!(req.param("prefix").as_deref(), Some("p/"));
        assert_eq!(req.param("limit").as_deref(), Some("2"));
        assert_eq!(req.param("mode").as_deref(), Some("folded"));
    }
    assert_eq!(requests[0].param("cursor"), None);
    assert_eq!(requests[1].param("cursor").as_deref(), Some("c1"));
}

// @lat: [[tests#vercel-blob#Blob streams flatten pages]]
#[tokio::test]
async fn blob_streams_flatten_pages() {
    let item = |name: &str| {
        json!({
            "url": format!("https://store123.public.blob.vercel-storage.com/{name}"),
            "downloadUrl": "d", "pathname": name, "size": 1,
            "uploadedAt": "2024-01-15T10:30:00.000Z",
        })
    };
    let server = MockServer::start([
        Reply::json(
            200,
            json!({ "blobs": [item("a"), item("b")], "cursor": "c1", "hasMore": true }),
        ),
        // A folded page may hold only folders; the stream moves past it.
        Reply::json(
            200,
            json!({ "blobs": [], "folders": ["x/"], "cursor": "c2", "hasMore": true }),
        ),
        Reply::json(
            200,
            json!({ "blobs": [item("c")], "cursor": "c3", "hasMore": true }),
        ),
        Reply::error(403, "forbidden", "no"),
    ])
    .await;
    let mut blobs = server.client().list().mode(ListMode::Folded).blobs();
    assert!(server.requests().is_empty(), "nothing is sent until polled");
    let mut names = Vec::new();
    let mut errors = 0;
    while let Some(item) = blobs.next_blob().await {
        match item {
            Ok(item) => names.push(item.pathname),
            Err(Error::Forbidden(_)) => errors += 1,
            Err(err) => panic!("{err:?}"),
        }
    }
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(errors, 1, "the failed page is the last item");
    let cursors: Vec<_> = server
        .requests()
        .iter()
        .map(|req| req.param("cursor"))
        .collect();
    assert_eq!(
        cursors,
        [
            None,
            Some("c1".into()),
            Some("c2".into()),
            Some("c3".into())
        ]
    );
}

#[tokio::test]
async fn list_pages_end_after_an_error() {
    let server = MockServer::start([Reply::error(403, "forbidden", "no")]).await;
    let mut pages = server.client().list().pages();
    assert!(matches!(
        pages.next_page().await,
        Some(Err(Error::Forbidden(_)))
    ));
    assert!(pages.next_page().await.is_none());
}

#[tokio::test]
async fn delete_posts_urls_as_json() {
    let server = MockServer::start([Reply::body(200, "application/json", "")]).await;
    server
        .client()
        .delete([
            "https://store123.public.blob.vercel-storage.com/a.txt",
            "b.txt",
        ])
        .send()
        .await
        .unwrap();
    let req = server.request(0);
    assert_eq!(req.method, "POST");
    assert_eq!(req.path(), "/api/blob/delete");
    assert_eq!(req.header("content-type"), Some("application/json"));
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body,
        json!({ "urls": ["https://store123.public.blob.vercel-storage.com/a.txt", "b.txt"] })
    );
}

#[tokio::test]
async fn copy_resolves_source_pathname_with_head() {
    let src = "https://store123.public.blob.vercel-storage.com/src.txt";
    let server = MockServer::start([
        Reply::json(200, head_response(src, "src.txt")),
        Reply::json(200, put_response("dst.txt")),
    ])
    .await;
    let copied = server
        .client()
        .copy("src.txt", "dst.txt")
        .allow_overwrite(true)
        .send()
        .await
        .unwrap();
    assert_eq!(copied.pathname, "dst.txt");

    assert_eq!(server.request(0).param("url").as_deref(), Some("src.txt"));
    let put = server.request(1);
    assert_eq!(put.method, "PUT");
    assert_eq!(put.param("pathname").as_deref(), Some("dst.txt"));
    assert_eq!(put.param("fromUrl").as_deref(), Some(src));
    assert_eq!(put.header("x-allow-overwrite"), Some("1"));
    assert!(put.body.is_empty());
}

#[tokio::test]
async fn create_folder_appends_slash() {
    let server = MockServer::start([Reply::json(
        200,
        json!({ "pathname": "photos/", "url": "https://store123.public.blob.vercel-storage.com/photos/" }),
    )])
    .await;
    let folder = server
        .client()
        .create_folder("photos")
        .send()
        .await
        .unwrap();
    assert_eq!(folder.pathname, "photos/");
    let req = server.request(0);
    assert_eq!(req.param("pathname").as_deref(), Some("photos/"));
    assert_eq!(req.header("x-add-random-suffix"), Some("0"));
    assert_eq!(req.header("x-allow-overwrite"), Some("0"));
    // As in `@vercel/blob` 2.8 and vercel-py: the access is always sent, and
    // private stores need it.
    assert_eq!(req.header("x-vercel-blob-access"), Some("public"));
    server.push(Reply::json(200, json!({ "pathname": "photos/", "url": "https://store123.private.blob.vercel-storage.com/photos/" })));
    server
        .client()
        .create_folder("photos")
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    assert_eq!(
        server.request(1).header("x-vercel-blob-access"),
        Some("private")
    );
}

// @lat: [[tests#vercel-blob#Get streams private blobs with the token]]
// Also covers access inference: the private URL alone selects the token.
#[tokio::test]
async fn get_streams_private_blobs_with_the_token() {
    let body = vec![7u8; 100_000];
    let server = MockServer::start([Reply::body(200, "image/png", body.clone())
        .header("etag", "\"abc\"")
        .header("last-modified", "Mon, 15 Jan 2024 10:30:00 GMT")])
    .await;
    let url = server.blob_url("private", "img.png?v=1");
    let got = server
        .client()
        .get(&url)
        .use_cache(false)
        .send()
        .await
        .unwrap();
    assert_eq!(got.pathname(), "img.png");
    assert_eq!(got.content_type(), Some("image/png"));
    assert_eq!(got.size(), Some(100_000));
    assert_eq!(got.etag(), Some("\"abc\""));
    assert_eq!(
        got.uploaded_at(),
        Some(UNIX_EPOCH + Duration::from_secs(1_705_314_600))
    );
    assert!(got.download_url().ends_with("v=1&download=1"));
    assert_eq!(got.url(), url, "reported URL has no cache-busting param");

    let mut stream = got.into_stream();
    let mut received = Vec::new();
    while let Some(chunk) = std::future::poll_fn(|cx| {
        futures_core::Stream::poll_next(std::pin::Pin::new(&mut stream), cx)
    })
    .await
    {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, body);

    let req = server.request(0);
    assert_eq!(req.method, "GET");
    assert_eq!(req.path(), "/img.png");
    assert_eq!(req.param("cache").as_deref(), Some("0"));
    assert_eq!(req.param("v").as_deref(), Some("1"));
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[tokio::test]
async fn get_public_blobs_without_credentials() {
    let server = MockServer::start([
        Reply::body(200, "text/plain", "hello"),
        Reply::body(404, "text/plain", "nope"),
        Reply::body(304, "text/plain", "").header("etag", "\"abc\""),
    ])
    .await;
    let blob = server.client();
    let url = server.blob_url("public", "a.txt");

    let got = blob.get(&url).use_cache(false).send().await.unwrap();
    assert!(!got.is_not_modified());
    assert_eq!(got.bytes().await.unwrap(), "hello");
    let req = server.request(0);
    assert_eq!(req.header("authorization"), None);
    assert_eq!(req.param("cache"), None, "public stores reject cache=0");

    let err = blob.get(&url).send().await.unwrap_err();
    assert!(err.is_not_found(), "{err:?}");

    let got = blob
        .get(&url)
        .if_none_match("\"abc\"")
        .send()
        .await
        .unwrap();
    assert!(got.is_not_modified());
    assert_eq!(server.request(2).header("if-none-match"), Some("\"abc\""));
    assert_eq!(server.requests().len(), 3, "downloads are not retried");

    // URLs outside Vercel Blob are refused before any request (and token) is sent.
    let err = blob
        .get(format!("{}/a.txt", server.url()))
        .access(Access::Private)
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert_eq!(server.requests().len(), 3);
}

// @lat: [[tests#vercel-blob#Operation futures are Send and 'static]]
#[tokio::test]
async fn operation_futures_are_send_and_static() {
    let server = MockServer::start([Reply::json(200, put_response("a.txt"))]).await;
    let future = {
        let blob = server.client();
        blob.put("a.txt", String::from("hello")).send()
    };
    let put = tokio::spawn(future).await.unwrap().unwrap();
    assert_eq!(put.pathname, "a.txt");
}

// @lat: [[tests#vercel-blob#Reads configuration from the environment]]
#[tokio::test]
async fn reads_configuration_from_the_environment() {
    let server = MockServer::start([
        Reply::error(503, "service_unavailable", "busy"),
        Reply::error(503, "service_unavailable", "busy"),
        Reply::json(200, put_response("a.txt")),
    ])
    .await;
    // Re-run this test binary with the variables set (tests never mutate their
    // own environment), executing only the child test below.
    let exe = std::env::current_exe().unwrap();
    let api_url = server.api_url();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["env_child", "--exact", "--ignored", "--nocapture"])
            .env_remove("BLOB_READ_WRITE_TOKEN")
            .env("VERCEL_BLOB_READ_WRITE_TOKEN", TOKEN)
            .env("VERCEL_BLOB_API_URL", api_url)
            .env("VERCEL_BLOB_RETRIES", "1")
            .env("VERCEL_BLOB_API_VERSION_OVERRIDE", "99")
            .env("VERCEL_BLOB_USE_X_CONTENT_LENGTH", "1")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "VERCEL_BLOB_RETRIES=1 allows one retry");
    let req = &requests[0];
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(req.header("x-api-version"), Some("99"));
    assert_eq!(req.header("x-content-length"), Some("5"));

    // Without any token variable, building fails with a clear error.
    let exe = std::env::current_exe().unwrap();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["missing_token_child", "--exact", "--ignored", "--nocapture"])
            .env_remove("BLOB_READ_WRITE_TOKEN")
            .env_remove("VERCEL_BLOB_READ_WRITE_TOKEN")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// @lat: [[tests#vercel-blob#Reads configuration from the shared context]]
#[tokio::test]
async fn reads_configuration_from_the_shared_context() {
    let server = MockServer::start([
        Reply::error(503, "service_unavailable", "busy"),
        Reply::json(200, put_response("a.txt")),
    ])
    .await;
    let api_url = server.api_url();
    let context = vercel_core::Context::builder()
        .env(vercel_core::env::Env::from_iter([
            ("VERCEL_BLOB_READ_WRITE_TOKEN", TOKEN),
            ("VERCEL_BLOB_API_URL", api_url.as_str()),
            ("VERCEL_BLOB_RETRIES", "1"),
        ]))
        .build()
        .unwrap();
    BlobClient::new(&context)
        .unwrap()
        .put("a.txt", "hello")
        .send()
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    // Nothing comes from the process environment: the first request fails
    // before anything is sent.
    let err = BlobClient::new(
        &vercel_core::Context::builder()
            .env(vercel_core::env::Env::default())
            .build()
            .unwrap(),
    )
    .unwrap()
    .head("a.txt")
    .await
    .unwrap_err();
    assert!(err.is_missing_credentials(), "{err:?}");
}

/// A client for `server` built from a context holding only `vars`.
fn client_with(server: &MockServer, vars: &[(&str, &str)]) -> (BlobClient, vercel_core::Context) {
    let context = server.context_with(vars);
    let client = BlobClient::builder(&context)
        .api_url(server.api_url())
        .retry(vercel_blob::RetryPolicy::none())
        .build()
        .unwrap();
    (client, context)
}

// @lat: [[tests#vercel-blob#OIDC tokens authenticate with BLOB_STORE_ID]]
#[tokio::test]
async fn oidc_tokens_authenticate_with_blob_store_id() {
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::body(200, "text/plain", b"hi".to_vec()),
    ])
    .await;
    let (client, _) = client_with(
        &server,
        &[
            ("BLOB_STORE_ID", "store_store123"),
            ("VERCEL_OIDC_TOKEN", "oidc-token"),
        ],
    );
    client.put("a.txt", "hello").send().await.unwrap();
    let put = server.request(0);
    assert_eq!(put.header("authorization"), Some("Bearer oidc-token"));
    assert_eq!(put.header("x-vercel-blob-store-id"), Some("store123"));
    assert!(
        put.header("x-api-blob-request-id")
            .unwrap()
            .starts_with("store123:")
    );
    // A pathname resolves to the store's URL with no lookup first.
    let got = client
        .get("a.txt")
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap().as_ref(), b"hi");
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "no `head` before the download");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path(), "/a.txt");
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer oidc-token")
    );
}

// @lat: [[tests#vercel-blob#Request contexts bring their OIDC token]]
#[tokio::test]
async fn request_contexts_bring_their_oidc_token() {
    let server = MockServer::start([Reply::json(200, put_response("a.txt"))]).await;
    let (client, context) = client_with(&server, &[("BLOB_STORE_ID", "store123")]);
    // Outside a request there is no token, and no request is made.
    let err = client.put("a.txt", "hello").send().await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err:?}");
    assert!(err.to_string().contains("BLOB_STORE_ID"), "{err}");
    assert!(server.requests().is_empty());
    // The request's copy sends the request's token.
    let mut headers = http::HeaderMap::new();
    headers.insert("x-vercel-oidc-token", "request-token".parse().unwrap());
    client
        .with_context(&context.with_headers(&headers))
        .put("a.txt", "hello")
        .send()
        .await
        .unwrap();
    assert_eq!(
        server.request(0).header("authorization"),
        Some("Bearer request-token")
    );
}

// @lat: [[tests#vercel-blob#Read-write tokens back up OIDC; explicit tokens win]]
#[tokio::test]
async fn read_write_tokens_back_up_oidc_and_explicit_tokens_win() {
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::json(200, put_response("a.txt")),
        Reply::json(200, put_response("a.txt")),
    ])
    .await;
    // No OIDC token: the read-write token, with its own store id.
    let (client, _) = client_with(
        &server,
        &[("BLOB_STORE_ID", "other"), ("BLOB_READ_WRITE_TOKEN", TOKEN)],
    );
    client.put("a.txt", "hello").send().await.unwrap();
    let req = server.request(0);
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(req.header("x-vercel-blob-store-id"), Some("store123"));
    // An explicit token beats the context's OIDC token.
    let context = server.context_with(&[
        ("BLOB_STORE_ID", "store123"),
        ("VERCEL_OIDC_TOKEN", "oidc-token"),
    ]);
    let explicit = BlobClient::builder(&context)
        .token(TOKEN)
        .api_url(server.api_url())
        .build()
        .unwrap();
    explicit.put("a.txt", "hello").send().await.unwrap();
    assert_eq!(
        server.request(1).header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    // A token without a store id sends no store-id header.
    let unnamed = BlobClient::builder(&server.context())
        .token("token-without-store-id")
        .api_url(server.api_url())
        .build()
        .unwrap();
    unnamed.put("a.txt", "hello").send().await.unwrap();
    assert_eq!(server.request(2).header("x-vercel-blob-store-id"), None);
}

// @lat: [[tests#vercel-blob#Custom credential providers get the client's context]]
#[tokio::test]
async fn custom_credential_providers_get_the_clients_context() {
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::body(200, "text/plain", b"hi".to_vec()),
        Reply::json(200, put_response("a.txt")),
    ])
    .await;
    // A custom provider of tokens without a store id, such as OIDC tokens.
    let custom = BlobClient::builder(&server.context())
        .credentials(credentials::from_fn(|_ctx| async {
            BlobCredentials::new("custom-oidc-token", "store_store123")
        }))
        .api_url(server.api_url())
        .build()
        .unwrap();
    custom.put("a.txt", "hello").send().await.unwrap();
    let put = server.request(0);
    assert_eq!(
        put.header("authorization"),
        Some("Bearer custom-oidc-token")
    );
    assert_eq!(put.header("x-vercel-blob-store-id"), Some("store123"));
    // The store id builds pathname URLs, with no `head` first.
    let got = custom
        .get("a.txt")
        .access(Access::Private)
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap().as_ref(), b"hi");
    assert_eq!(server.request(1).path(), "/a.txt");
    // A provider gets the client's context: here a request's, from
    // `with_context`, whose OIDC token it uses for a store of its choosing.
    let context = server.context();
    let from_context = BlobClient::builder(&context)
        .credentials(credentials::from_fn(|ctx| {
            let ctx = ctx.clone();
            async move { BlobCredentials::new(ctx.oidc_token().await?, "store123") }
        }))
        .api_url(server.api_url())
        .build()
        .unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert("x-vercel-oidc-token", "request-token".parse().unwrap());
    from_context
        .with_context(&context.with_headers(&headers))
        .put("a.txt", "hello")
        .send()
        .await
        .unwrap();
    let put = server.request(2);
    assert_eq!(put.header("authorization"), Some("Bearer request-token"));
    assert_eq!(put.header("x-vercel-blob-store-id"), Some("store123"));
    assert_eq!(server.requests().len(), 3);
}

/// Spawned by `reads_configuration_from_the_environment`.
#[tokio::test]
#[ignore = "spawned by reads_configuration_from_the_environment"]
async fn env_child() {
    let err = BlobClient::new(&vercel_core::Context::from_env().unwrap())
        .unwrap()
        .put("a.txt", "hello")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ServiceUnavailable(_)), "{err:?}");
}

/// Spawned by `reads_configuration_from_the_environment`.
#[tokio::test]
#[ignore = "spawned by reads_configuration_from_the_environment"]
async fn missing_token_child() {
    let err = BlobClient::new(&vercel_core::Context::from_env().unwrap())
        .unwrap()
        .head("a.txt")
        .await
        .unwrap_err();
    assert!(err.is_missing_credentials(), "{err:?}");
    assert!(err.to_string().contains("BLOB_READ_WRITE_TOKEN"), "{err}");
}

#[cfg(feature = "compression")]
fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// @lat: [[tests#vercel-blob#Decodes compressed responses]]
#[cfg(feature = "compression")]
#[tokio::test]
async fn decodes_compressed_responses() {
    let url = "https://store123.public.blob.vercel-storage.com/data.csv";
    let csv = "region,total\nemea,42\n".repeat(2000);
    let compressed = gzip(csv.as_bytes());
    assert!(compressed.len() * 20 < csv.len());
    let server = MockServer::start([
        Reply::body(
            200,
            "application/json",
            gzip(head_response(url, "data.csv").to_string().as_bytes()),
        )
        .header("content-encoding", "gzip"),
        Reply::body(200, "text/csv", compressed).header("content-encoding", "gzip"),
    ])
    .await;
    let blob = server.client();

    let head = blob.head(url).send().await.unwrap();
    assert_eq!(head.pathname, "data.csv");

    let got = blob
        .get(server.blob_url("public", "data.csv"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.size(), None, "decoded size is unknown up front");
    assert_eq!(got.content_type(), Some("text/csv"));
    assert_eq!(got.bytes().await.unwrap(), csv);

    for req in server.requests() {
        let accept = req.header("accept-encoding").unwrap_or_default();
        for encoding in ["gzip", "deflate", "br"] {
            assert!(accept.contains(encoding), "{accept:?} lacks {encoding}");
        }
    }
}

#[cfg(not(feature = "compression"))]
#[tokio::test]
async fn no_compression_without_the_feature() {
    let server = MockServer::start([Reply::body(200, "text/plain", "hi")]).await;
    let got = server
        .client()
        .get(server.blob_url("public", "a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap(), "hi");
    assert_eq!(server.request(0).header("accept-encoding"), None);
}

// @lat: [[tests#vercel-blob#Get infers access from the URL]]
#[tokio::test]
async fn get_infers_access_from_the_url() {
    let server = MockServer::start([
        Reply::body(200, "text/plain", "private"),
        Reply::body(200, "text/plain", "public"),
        Reply::body(403, "text/plain", "no"),
    ])
    .await;
    let client = server.client();
    client
        .get(server.blob_url("private", "a.txt"))
        .send()
        .await
        .unwrap();
    client
        .get(server.blob_url("public", "a.txt"))
        .send()
        .await
        .unwrap();
    // An explicit access level wins over the URL.
    let _ = client
        .get(server.blob_url("private", "a.txt"))
        .access(Access::Public)
        .send()
        .await;
    let auth = |i| server.request(i).header("authorization").map(str::to_owned);
    assert_eq!(auth(0), Some(format!("Bearer {TOKEN}")));
    assert_eq!(auth(1), None);
    assert_eq!(auth(2), None);
}

// @lat: [[tests#vercel-blob#BlobRef targets results, URLs and pathnames]]
#[tokio::test]
async fn blob_ref_targets_results_urls_and_pathnames() {
    let url = "https://store123.public.blob.vercel-storage.com/a.txt";
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::json(200, head_response(url, "a.txt")),
        Reply::json(200, head_response(url, "a.txt")),
        Reply::body(200, "application/json", "{}"),
    ])
    .await;
    let client = server.client();
    let put = client.put("a.txt", "x").send().await.unwrap();
    client.head(&put).send().await.unwrap();
    client
        .head(BlobRef::pathname("https://not-a-url"))
        .send()
        .await
        .unwrap();
    client
        .delete([BlobRef::from(&put), "b.txt".into()])
        .send()
        .await
        .unwrap();

    assert_eq!(
        server.request(1).param("url").as_deref(),
        Some(put.url.as_str())
    );
    assert_eq!(
        server.request(2).param("url").as_deref(),
        Some("https://not-a-url")
    );
    let body: serde_json::Value = serde_json::from_slice(&server.request(3).body).unwrap();
    assert_eq!(body, json!({ "urls": [put.url, "b.txt"] }));

    // Malformed URLs are rejected before anything is sent.
    let err = client.head("https://bad host/x").send().await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert_eq!(server.requests().len(), 4);
}

// @lat: [[tests#vercel-blob#Builders can be awaited directly]]
#[tokio::test]
async fn builders_can_be_awaited_directly() {
    let url = "https://store123.public.blob.vercel-storage.com/a.txt";
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::json(200, head_response(url, "a.txt")),
    ])
    .await;
    let client = server.client();
    let put = client
        .put("a.txt", "x")
        .allow_overwrite(true)
        .await
        .unwrap();
    let head = client.head(&put).await.unwrap();
    assert_eq!(head.pathname, "a.txt");
    // The awaited future is still Send + 'static.
    let future = std::future::IntoFuture::into_future(client.list());
    fn assert_send_static<T: Send + 'static>(_: &T) {}
    assert_send_static(&future);
}

// @lat: [[tests#vercel-blob#Result types are constructible for test doubles]]
#[test]
fn result_types_are_constructible_for_test_doubles() {
    let url = "https://store.public.blob.vercel-storage.com/a.txt";
    let download_url = "https://store.public.blob.vercel-storage.com/a.txt?download=1";
    let put = PutBlob::new(url, download_url, "a.txt", "text/plain", "inline");
    assert_eq!(put.url, url);
    assert_eq!(put.download_url, download_url);
    assert_eq!(put.pathname, "a.txt");
    assert_eq!(put.content_type, "text/plain");
    assert_eq!(put.content_disposition, "inline");
    assert_eq!(put.etag, None);
    let uploaded_at = UNIX_EPOCH + Duration::from_secs(1_705_314_600);
    let mut head = HeadBlob::new(
        url,
        download_url,
        "a.txt",
        5,
        uploaded_at,
        HeadBlobHeaders::new("text/plain", "inline", "max-age=60"),
    );
    assert_eq!(head.url, url);
    assert_eq!(head.download_url, download_url);
    assert_eq!(head.pathname, "a.txt");
    assert_eq!(head.size, 5);
    assert_eq!(head.uploaded_at, uploaded_at);
    assert_eq!(head.content_type, "text/plain");
    assert_eq!(head.content_disposition, "inline");
    assert_eq!(head.cache_control, "max-age=60");
    assert_eq!(head.etag, None);
    head.etag = Some("head-etag".into());

    let mut listed = ListBlob::new(url, download_url, "a.txt", 7, uploaded_at);
    assert_eq!(listed.url, url);
    assert_eq!(listed.download_url, download_url);
    assert_eq!(listed.pathname, "a.txt");
    assert_eq!(listed.size, 7);
    assert_eq!(listed.uploaded_at, uploaded_at);
    assert_eq!(listed.etag, None);
    listed.etag = Some("list-etag".into());
    assert_eq!(head.etag.as_deref(), Some("head-etag"));
    assert_eq!(listed.etag.as_deref(), Some("list-etag"));
    let folder = Folder::new(
        "docs/",
        "https://store.public.blob.vercel-storage.com/docs/",
    );
    assert_eq!(folder.pathname, "docs/");
    assert_eq!(
        folder.url,
        "https://store.public.blob.vercel-storage.com/docs/"
    );
    assert_eq!(Part::new(1, "e").etag, "e");
    // An empty page is a meaningful collection value, not a made-up blob.
    let empty_page = ListPage::default();
    assert!(empty_page.blobs.is_empty());
    assert!(empty_page.folders.is_empty());
    assert!(!empty_page.has_more);
    assert_eq!(empty_page.next_cursor(), None);
    assert_eq!(BlobRef::from(&put).to_string(), put.url);
    assert_eq!(BlobRef::from(&head).to_string(), url);
    assert_eq!(BlobRef::from(&listed).to_string(), url);
}

const MIB: usize = 1024 * 1024;

fn mpu_create() -> Reply {
    Reply::json(200, json!({ "uploadId": "upload-1", "key": "my key/ü" }))
}

/// Answers each part with `etag-<part number>`.
fn mpu_part() -> Reply {
    Reply::with(|req| {
        let n = req.header("x-mpu-part-number").unwrap_or("?");
        Reply::json(200, json!({ "etag": format!("etag-{n}") }))
    })
}

// @lat: [[tests#vercel-blob#Multipart uploads split, retry and order parts]]
#[tokio::test]
async fn multipart_put_splits_retries_and_orders_parts() {
    let body: Vec<u8> = (0..2 * 8 * MIB + 100).map(|i| (i % 251) as u8).collect();
    let failed_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flaky = {
        let failed_once = failed_once.clone();
        Reply::with(move |req| {
            let n = req.header("x-mpu-part-number").unwrap_or("?").to_owned();
            if n == "2" && !failed_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Reply::error(503, "service_unavailable", "busy");
            }
            Reply::json(200, json!({ "etag": format!("etag-{n}") }))
        })
    };
    let mut replies = vec![mpu_create()];
    replies.extend(std::iter::repeat_n(flaky, 4));
    replies.push(Reply::json(200, put_response("big.bin")));
    let server = MockServer::start(replies).await;

    let put = server
        .client()
        .put("big.bin", body.clone())
        .access(Access::Private)
        .content_type("application/octet-stream")
        .multipart(true)
        .send()
        .await
        .unwrap();
    assert_eq!(put.pathname, "big.bin");

    let requests = server.requests();
    assert_eq!(requests.len(), 6, "create, 3 parts + 1 retry, complete");
    let create = &requests[0];
    assert_eq!(create.path(), "/api/blob/mpu");
    assert_eq!(create.header("x-mpu-action"), Some("create"));
    assert_eq!(create.param("pathname").as_deref(), Some("big.bin"));
    assert_eq!(create.header("x-vercel-blob-access"), Some("private"));

    let mut numbers = Vec::new();
    for req in &requests[1..5] {
        assert_eq!(req.header("x-mpu-action"), Some("upload"));
        assert_eq!(req.header("x-mpu-upload-id"), Some("upload-1"));
        assert_eq!(req.header("x-mpu-key"), Some("my%20key%2F%C3%BC"));
        assert_eq!(
            req.header("x-content-type"),
            Some("application/octet-stream")
        );
        let n: usize = req.header("x-mpu-part-number").unwrap().parse().unwrap();
        let start = (n - 1) * 8 * MIB;
        let end = (start + 8 * MIB).min(body.len());
        assert_eq!(req.body, body[start..end], "part {n} content");
        numbers.push((
            n,
            req.header("x-api-blob-request-attempt").unwrap().to_owned(),
        ));
    }
    numbers.sort();
    assert_eq!(
        numbers,
        [
            (1, "0".into()),
            (2, "0".into()),
            (2, "1".into()),
            (3, "0".into())
        ],
        "only the failed part is retried"
    );

    let complete = &requests[5];
    assert_eq!(complete.header("x-mpu-action"), Some("complete"));
    assert_eq!(complete.header("content-type"), Some("application/json"));
    let parts: serde_json::Value = serde_json::from_slice(&complete.body).unwrap();
    assert_eq!(
        parts,
        json!([
            { "partNumber": 1, "etag": "etag-1" },
            { "partNumber": 2, "etag": "etag-2" },
            { "partNumber": 3, "etag": "etag-3" },
        ])
    );
}

#[tokio::test]
async fn manual_multipart_upload() {
    let server = MockServer::start([
        mpu_create(),
        mpu_part(),
        mpu_part(),
        Reply::json(200, put_response("video.mp4")),
    ])
    .await;
    let client = server.client();
    let upload = client.create_multipart_upload("video.mp4").await.unwrap();
    assert_eq!(upload.upload_id(), "upload-1");
    // Parts may finish in any order; complete sorts them.
    let second = upload.upload_part(2, "tail").await.unwrap();
    let first = upload.upload_part(1, vec![0u8; 16]).await.unwrap();
    assert_eq!(first, Part::new(1, "etag-1"));
    let blob = upload.complete([second, first]).await.unwrap();
    assert_eq!(blob.pathname, "video.mp4");
    let order: serde_json::Value = serde_json::from_slice(&server.request(3).body).unwrap();
    assert_eq!(order[0]["partNumber"], 1);

    let err = upload.upload_part(0, "x").await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    let err = upload.complete([]).await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert_eq!(server.requests().len(), 4);
}

// @lat: [[tests#vercel-blob#Downloads report decoded pathnames]]
#[tokio::test]
async fn downloads_report_decoded_pathnames() {
    let server = MockServer::start([Reply::body(200, "text/plain", "hi")]).await;
    let got = server
        .client()
        .get(server.blob_url("public", "dir/hello%20world%E2%82%AC.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.pathname(), "dir/hello world€.txt");
    // The request still targets the encoded path.
    assert_eq!(server.request(0).path(), "/dir/hello%20world%E2%82%AC.txt");

    let fake = vercel_blob::GetBlob::from_response(
        "https://s.public.blob.vercel-storage.com/a%20b.txt",
        http::Response::new(bytes::Bytes::new()),
    )
    .unwrap();
    assert_eq!(fake.pathname(), "a b.txt");
}

// @lat: [[tests#vercel-blob#Get timeouts cover the metadata lookup]]
#[tokio::test]
async fn get_timeouts_cover_the_metadata_lookup() {
    let server = MockServer::start([Reply::Stall]).await;
    // No store id in the token: `get` by pathname must `head` first.
    let client = BlobClient::builder(&server.context())
        .token("token-without-store-id")
        .api_url(server.api_url())
        .retry(vercel_blob::RetryPolicy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .get("a.txt")
            .timeout(Duration::from_millis(300))
            .send(),
    )
    .await
    .expect("the lookup ignored the operation timeout");
    let err = result.unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(server.request(0).param("url").as_deref(), Some("a.txt"));
}

/// A client whose token provider returns `rotating-token-<n>` (no store id)
/// on the n-th call, counting calls in `calls`.
fn rotating_client(
    server: &MockServer,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> BlobClient {
    let provider = credentials::from_fn(move |_ctx| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        async move { Ok(BlobCredentials::read_write(format!("rotating-token-{n}"))) }
    });
    BlobClient::builder(&server.context())
        .credentials(provider)
        .api_url(server.api_url())
        .retry(vercel_blob::RetryPolicy::none())
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-blob#Downloads resolve tokens when they are used]]
#[tokio::test]
async fn downloads_resolve_tokens_when_they_are_used() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // `head` answers with the server's own (HTTPS) private blob URL.
    let server = MockServer::start([]).await;
    server.push(Reply::json(
        200,
        head_response(&server.blob_url("private", "a.txt"), "a.txt"),
    ));
    server.push(Reply::body(200, "text/plain", "secret"));
    let client = rotating_client(&server, calls.clone());

    // No store id in the token: get by pathname looks the URL up first.
    let got = client.get("a.txt").send().await.unwrap();
    assert_eq!(got.bytes().await.unwrap(), "secret");
    let auth = |i| server.request(i).header("authorization").map(str::to_owned);
    assert_eq!(auth(0).as_deref(), Some("Bearer rotating-token-2"), "head");
    // Resolved after the lookup, not the token from before it.
    assert_eq!(
        auth(1).as_deref(),
        Some("Bearer rotating-token-3"),
        "download"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[tokio::test]
async fn public_url_downloads_need_no_credentials() {
    let server = MockServer::start([Reply::body(200, "text/plain", "hi")]).await;
    // A `TokenProvider` still plugs in, for read-write tokens.
    let failing = vercel_blob::vercel_core::token::from_fn(|| async {
        Err(vercel_blob::vercel_core::Error::missing_credentials(
            "no token today",
        ))
    });
    let client = BlobClient::builder(&server.context())
        .token_provider(failing)
        .api_url(server.api_url())
        .build()
        .unwrap();
    let got = client
        .get(server.blob_url("public", "a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap(), "hi");
    assert_eq!(server.request(0).header("authorization"), None);

    let err = client
        .get(server.blob_url("private", "a.txt"))
        .send()
        .await
        .unwrap_err();
    assert!(err.is_missing_credentials(), "{err:?}");
    assert_eq!(server.requests().len(), 1, "nothing sent without the token");
}

// @lat: [[tests#vercel-blob#Unreadable pathnames are rejected before any write]]
#[tokio::test]
async fn unreadable_pathnames_are_rejected_before_any_write() {
    let server = MockServer::start([]).await;
    let client = server.client();
    for bad in [
        "p/dot/../parent.txt",
        "p/./x.txt",
        "p/line\nbreak.txt",
        "p/del\x7f.txt",
    ] {
        let errors = [
            client.put(bad, "x").send().await.unwrap_err(),
            client
                .put(bad, "x")
                .multipart(true)
                .send()
                .await
                .unwrap_err(),
            client.copy("p/src.txt", bad).send().await.unwrap_err(),
            client.create_folder(bad).send().await.unwrap_err(),
            client
                .create_multipart_upload(bad)
                .send()
                .await
                .unwrap_err(),
        ];
        for err in errors {
            assert!(matches!(err, Error::InvalidInput(_)), "{bad:?}: {err:?}");
        }
    }
    // Dot-segment targets would act on a different blob: refused too.
    let err = client
        .delete(["https://store123.public.blob.vercel-storage.com/p/dot/../parent.txt"])
        .send()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("different blob"), "{err}");
    let err = client.head("p/dot/../parent.txt").send().await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert!(server.requests().is_empty(), "nothing was sent");
}

// @lat: [[tests#vercel-blob#Empty bodies upload the same in both modes]]
#[tokio::test]
async fn empty_bodies_upload_the_same_in_both_modes() {
    let server = MockServer::start([Reply::json(200, put_response("empty.bin"))]).await;
    let client = server.client();
    let put = client
        .put("empty.bin", "")
        .multipart(true)
        .send()
        .await
        .unwrap();
    assert_eq!(put.pathname, "empty.bin");
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "no multipart session was started");
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(requests[0].path(), "/api/blob");

    // A manual empty part can only fail on the service; refused locally.
    let upload = client
        .resume_multipart_upload("big.bin", "upload-1", "key")
        .build()
        .unwrap();
    let err = upload.upload_part(1, "").send().await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-blob#Resumed uploads send the persisted ids and options]]
#[tokio::test]
async fn resumed_uploads_send_the_persisted_ids_and_options() {
    let server = MockServer::start([mpu_part(), Reply::json(200, put_response("video.mp4"))]).await;
    let upload = server
        .client()
        .resume_multipart_upload("video.mp4", "upload-7", "my key")
        .access(Access::Private)
        .content_type("video/mp4")
        .build()
        .unwrap();
    let earlier = Part::new(1, "etag-from-yesterday");
    let second = upload.upload_part(2, "tail").send().await.unwrap();
    upload.complete([earlier, second]).send().await.unwrap();
    for req in server.requests() {
        assert_eq!(req.header("x-mpu-upload-id"), Some("upload-7"));
        assert_eq!(req.header("x-mpu-key"), Some("my%20key"));
        assert_eq!(req.header("x-vercel-blob-access"), Some("private"));
        assert_eq!(req.header("x-content-type"), Some("video/mp4"));
    }
    let parts: serde_json::Value = serde_json::from_slice(&server.request(1).body).unwrap();
    assert_eq!(
        parts[0],
        json!({ "partNumber": 1, "etag": "etag-from-yesterday" })
    );

    let err = server
        .client()
        .resume_multipart_upload("video.mp4", "", "")
        .build()
        .unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
}

#[tokio::test]
async fn downloads_convert_into_blob_refs() {
    let server = MockServer::start([
        Reply::body(200, "text/plain", "hi"),
        Reply::body(200, "application/json", "{}"),
    ])
    .await;
    let client = server.client();
    let download = client
        .get(server.blob_url("public", "a.txt"))
        .send()
        .await
        .unwrap();
    client.delete([&download]).send().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&server.request(1).body).unwrap();
    assert_eq!(body["urls"][0], download.url());
    assert_eq!(download.bytes().await.unwrap(), "hi", "body still readable");
}

/// A stream over fixed chunks, for `put_stream`.
struct Chunks(std::collections::VecDeque<Result<bytes::Bytes, std::io::Error>>);

impl futures_core::Stream for Chunks {
    type Item = Result<bytes::Bytes, std::io::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.pop_front())
    }
}

fn chunks_of(data: &[u8], size: usize) -> Chunks {
    Chunks(
        data.chunks(size)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect(),
    )
}

/// A file in a fresh directory, removed with it even when the test fails.
fn temp_file(name: &str, data: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, data).unwrap();
    (dir, path)
}

// @lat: [[tests#vercel-blob#Files upload in one replayable request by default]]
#[tokio::test]
async fn files_upload_in_one_replayable_request_by_default() {
    let data: Vec<u8> = (0..3 * MIB + 5).map(|i| (i % 249) as u8).collect();
    let (_dir, path) = temp_file("single.bin", &data);
    let server = MockServer::start([
        Reply::error(503, "service_unavailable", "busy"),
        Reply::json(200, put_response("big.bin")),
    ])
    .await;
    let put = server
        .client()
        .put_file("big.bin", &path)
        .send()
        .await
        .unwrap();
    assert_eq!(put.pathname, "big.bin");
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "retried once");
    for (attempt, req) in requests.iter().enumerate() {
        assert_eq!(req.method, "PUT");
        assert_eq!(
            req.header("content-length"),
            Some(data.len().to_string().as_str())
        );
        assert_eq!(
            req.header("x-api-blob-request-attempt"),
            Some(attempt.to_string().as_str())
        );
        assert!(req.body == data, "attempt {attempt} resent the whole file");
    }

    // Opt-in multipart reads the file part by part.
    let server = MockServer::start([
        mpu_create(),
        mpu_part(),
        Reply::json(200, put_response("big.bin")),
    ])
    .await;
    server
        .client()
        .put_file("big.bin", &path)
        .multipart(true)
        .send()
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests[1].header("x-mpu-action"), Some("upload"));
    assert!(requests[1].body == data, "one part holds the 3 MiB file");
    assert_eq!(requests[2].header("x-mpu-action"), Some("complete"));

    let err = server
        .client()
        .put_file("x", "/definitely/not/here")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Body(_)), "{err:?}");
}

// @lat: [[tests#vercel-blob#Streams upload in one request unless multipart]]
#[tokio::test]
async fn streams_upload_in_one_request_unless_multipart() {
    let data: Vec<u8> = (0..2 * 8 * MIB + 9).map(|i| (i % 241) as u8).collect();

    // Default: one chunked request, and not retried.
    let server = MockServer::start([
        Reply::json(200, put_response("s.bin")),
        Reply::error(503, "service_unavailable", "busy"),
    ])
    .await;
    let client = server.client();
    client
        .put_stream("s.bin", chunks_of(&data, 100_000))
        .send()
        .await
        .unwrap();
    let req = server.request(0);
    assert_eq!(req.header("transfer-encoding"), Some("chunked"));
    assert_eq!(req.header("content-length"), None);
    assert!(req.body == data);
    let err = client
        .put_stream("s.bin", chunks_of(b"x", 1))
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ServiceUnavailable(_)), "{err:?}");
    assert_eq!(
        server.requests().len(),
        2,
        "the stream request was not retried"
    );

    // Multipart: regrouped into 8 MiB parts; a failed part is retried.
    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flaky = {
        let failed = failed.clone();
        Reply::with(move |req| {
            let n = req.header("x-mpu-part-number").unwrap_or("?").to_owned();
            if n == "3" && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Reply::error(503, "service_unavailable", "busy");
            }
            Reply::json(200, json!({ "etag": format!("etag-{n}") }))
        })
    };
    let mut replies = vec![mpu_create()];
    replies.extend(std::iter::repeat_n(flaky, 4));
    replies.push(Reply::json(200, put_response("s.bin")));
    let server = MockServer::start(replies).await;
    server
        .client()
        .put_stream("s.bin", chunks_of(&data, 300_000))
        .multipart(true)
        .send()
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 6, "create, 3 parts + 1 retry, complete");
    for req in &requests[1..5] {
        let n: usize = req.header("x-mpu-part-number").unwrap().parse().unwrap();
        let start = (n - 1) * 8 * MIB;
        assert!(
            req.body == data[start..(start + 8 * MIB).min(data.len())],
            "part {n}"
        );
    }

    // An empty multipart stream is an ordinary put; no session.
    let server = MockServer::start([Reply::json(200, put_response("e.bin"))]).await;
    server
        .client()
        .put_stream("e.bin", Chunks(Default::default()))
        .multipart(true)
        .send()
        .await
        .unwrap();
    assert_eq!(server.request(0).path(), "/api/blob");
}

#[tokio::test]
async fn stream_errors_abandon_the_upload() {
    let server = MockServer::start([mpu_create(), mpu_part(), mpu_part()]).await;
    let mut chunks = chunks_of(&vec![1u8; 9 * MIB], MIB);
    chunks
        .0
        .push_back(Err(std::io::Error::other("disk on fire")));
    let err = server
        .client()
        .put_stream("s.bin", chunks)
        .multipart(true)
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Body(_)), "{err:?}");
    assert!(err.to_string().contains("disk on fire"), "{err}");
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.header("x-mpu-action") != Some("complete")),
        "never completed"
    );
}

// @lat: [[tests#vercel-blob#Downloads save to disk atomically]]
#[tokio::test]
async fn downloads_save_to_disk_atomically() {
    let server = MockServer::start([
        Reply::body(200, "application/octet-stream", vec![9u8; 300_000]),
        Reply::Partial {
            status: 200,
            total: 1000,
            body: vec![1; 10],
        },
    ])
    .await;
    let client = BlobClient::builder(&server.context())
        .token(TOKEN)
        .api_url(server.api_url())
        .timeout(Duration::from_secs(3)) // the stalled download then fails after 3 s
        .build()
        .unwrap();
    let dir = std::env::temp_dir().join(format!("vercel-blob-save-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("a.bin");

    let got = client
        .get(server.blob_url("public", "a.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.save_to(&target).await.unwrap(), 300_000);
    assert_eq!(std::fs::read(&target).unwrap(), vec![9u8; 300_000]);

    // A download that fails midway leaves the old file and no `.part`.
    let got = client
        .get(server.blob_url("public", "a.bin"))
        .send()
        .await
        .unwrap();
    assert!(got.save_to(&target).await.is_err());
    assert_eq!(
        std::fs::read(&target).unwrap(),
        vec![9u8; 300_000],
        "old file intact"
    );
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "only the complete target remains"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// @lat: [[tests#vercel-blob#Saved downloads preserve destination permissions]]
#[cfg(unix)]
#[tokio::test]
async fn saved_downloads_preserve_destination_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let download = || {
        vercel_blob::GetBlob::from_response(
            "https://store123.public.blob.vercel-storage.com/a.bin",
            http::Response::new(bytes::Bytes::from_static(b"new")),
        )
        .unwrap()
    };
    let target = dir.path().join("saved.bin");
    assert_eq!(download().save_to(&target).await.unwrap(), 3);
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600,
        "new destinations are owner-only"
    );
    for mode in [0o600, 0o640, 0o644, 0o400] {
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(download().save_to(&target).await.unwrap(), 3);
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            mode,
            "existing permissions are retained"
        );
    }

    // Replacing a symlink does not touch its referent or copy its permissions.
    let referent = dir.path().join("referent.bin");
    std::fs::write(&referent, b"keep").unwrap();
    std::fs::set_permissions(&referent, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = dir.path().join("link.bin");
    symlink(&referent, &link).unwrap();
    download().save_to(&link).await.unwrap();
    assert_eq!(std::fs::read(&referent).unwrap(), b"keep");
    assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
    assert_eq!(
        std::fs::metadata(&link).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// @lat: [[tests#vercel-blob#Partial downloads stay owner-only]]
#[cfg(unix)]
#[tokio::test]
async fn partial_downloads_stay_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let prefix = b"private partial contents";
    let server = MockServer::start([Reply::Partial {
        status: 200,
        total: 1000,
        body: prefix.to_vec(),
    }])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("saved.bin");
    std::fs::write(&target, b"old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let got = server
        .client()
        .get(server.blob_url("public", "saved.bin"))
        .send()
        .await
        .unwrap();
    let mut saving = Box::pin(got.save_to(&target));
    let partial = tokio::select! {
        result = &mut saving => panic!("stalled download completed: {result:?}"),
        partial = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                for entry in std::fs::read_dir(dir.path()).unwrap() {
                    let entry = entry.unwrap();
                    if entry.path() != target && entry.metadata().unwrap().len() == prefix.len() as u64 {
                        return entry.path();
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => partial.expect("partial download was written"),
    };
    assert_eq!(std::fs::read(&partial).unwrap(), prefix);
    assert_eq!(
        std::fs::metadata(&partial).unwrap().permissions().mode() & 0o777,
        0o600,
        "partial bytes are private even when the destination is shared"
    );
    drop(saving);
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644,
        "cancellation leaves destination permissions untouched"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

// @lat: [[tests#vercel-blob#Concurrent saves never corrupt the target]]
#[tokio::test]
async fn concurrent_saves_never_corrupt_the_target() {
    let slow = vec![b'a'; 200_000];
    let fast = vec![b'b'; 100_000];
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = MockServer::start([
        Reply::Gated {
            first: slow[..10].to_vec(),
            gate: gate.clone(),
            rest: slow[10..].to_vec(),
        },
        Reply::body(200, "application/octet-stream", fast.clone()),
    ])
    .await;
    let client = server.client();
    let dir = std::env::temp_dir().join(format!("vercel-blob-concurrent-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("same.bin");

    // A starts writing, B completes and renames while A is held mid-download,
    // then A finishes: each must rename its own complete file.
    let a = client
        .get(server.blob_url("public", "same.bin"))
        .send()
        .await
        .unwrap();
    let a = tokio::spawn({
        let target = target.clone();
        async move { a.save_to(&target).await }
    });
    // B starts once A's temporary file exists.
    while !std::fs::read_dir(&dir).unwrap().any(|e| {
        e.unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "part")
    }) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let b = client
        .get(server.blob_url("public", "same.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(b.save_to(&target).await.unwrap(), fast.len() as u64);
    assert!(
        std::fs::read(&target).unwrap() == fast,
        "B renamed a complete file"
    );
    gate.notify_one();
    assert_eq!(a.await.unwrap().unwrap(), slow.len() as u64);

    let saved = std::fs::read(&target).unwrap();
    assert!(
        saved == slow,
        "the last complete download wins, uncorrupted"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        leftovers,
        [std::ffi::OsString::from("same.bin")],
        "no temporary files left"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// @lat: [[tests#vercel-blob#Upload source failures are not retried]]
#[tokio::test]
async fn upload_source_failures_are_not_retried() {
    let server = MockServer::start([
        Reply::json(200, put_response("never.bin")),
        Reply::json(200, put_response("never.bin")),
    ])
    .await;
    let mut chunks = chunks_of(&vec![5u8; 100_000], 10_000);
    chunks
        .0
        .push_back(Err(std::io::Error::other("source exploded")));
    let err = server
        .client_with_retries(5)
        .put_stream("never.bin", chunks)
        .send()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Body(_)), "{err:?}");
    assert!(err.to_string().contains("source exploded"), "{err}");
    assert!(
        server.requests().is_empty(),
        "the broken request was not completed or retried"
    );
}

// @lat: [[tests#vercel-blob#Cancelled saves leave no temporary file]]
#[tokio::test]
async fn cancelled_saves_leave_no_temporary_file() {
    let server = MockServer::start([Reply::Partial {
        status: 200,
        total: 1_000_000,
        body: vec![1; 50_000],
    }])
    .await;
    let dir = std::env::temp_dir().join(format!("vercel-blob-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let got = server
        .client()
        .get(server.blob_url("public", "slow.bin"))
        .send()
        .await
        .unwrap();
    // The body stalls; an outer timeout drops the `save_to` future midway.
    let saving = got.save_to(dir.join("slow.bin"));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), saving)
            .await
            .is_err()
    );
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn urls_the_parser_would_rewrite_are_refused() {
    let server = MockServer::start([]).await;
    let client = server.client();
    for raw in [
        "https://store123.public.blob.vercel-storage.com\\..\\parent.txt",
        "https://store123.public.blob.vercel-storage.com/p/.\n./parent.txt",
    ] {
        let err = client.delete([raw]).send().await.unwrap_err();
        assert!(err.to_string().contains("different blob"), "{raw:?}: {err}");
        let err = client.head(raw).send().await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{raw:?}: {err:?}");
    }
    assert!(server.requests().is_empty(), "nothing was sent");
}

// @lat: [[tests#vercel-blob#Credentials never travel over plain HTTP]]
#[tokio::test]
async fn credentials_never_travel_over_plain_http() {
    let server = MockServer::start([]).await;
    let http_private = "http://store123.private.blob.vercel-storage.com/a.txt";
    // A caller-supplied URL with private access, inferred or explicit.
    let client = server.client();
    for request in [
        client.get(http_private),
        client
            .get("http://store123.public.blob.vercel-storage.com/a.txt")
            .access(Access::Private),
    ] {
        let err = request.send().await.unwrap_err();
        assert!(err.to_string().contains("plain HTTP"), "{err}");
    }
    assert!(server.requests().is_empty(), "nothing was sent");

    // A URL resolved by `head` (token without a store id) is checked too.
    server.push(Reply::json(200, head_response(http_private, "a.txt")));
    let client = BlobClient::builder(&server.context())
        .token("token-without-store-id")
        .api_url(server.api_url())
        .build()
        .unwrap();
    let err = client.get("a.txt").send().await.unwrap_err();
    assert!(err.to_string().contains("plain HTTP"), "{err}");
    assert_eq!(server.requests().len(), 1, "only the head lookup was sent");
}

// @lat: [[tests#vercel-blob#Mock requests use standard HTTP framing]]
#[tokio::test]
async fn mock_requests_use_standard_http_framing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let server = MockServer::start([Reply::body(200, "text/plain", "ok")]).await;
    let mut socket = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    socket.write_all(b"POST /api/blob/delete?mode=x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n3;part=first\r\nabc\r\n2\r\nde\r\n0\r\nChecksum: done\r\n\r\n").await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200"));
    let request = server.request(0);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/api/blob/delete?mode=x");
    assert_eq!(request.body, b"abcde");
    assert_eq!(request.header("transfer-encoding"), Some("chunked"));
}

/// A client for `server` with a short timeout and fast retries.
fn client_with_timeout(server: &MockServer, timeout: Duration) -> BlobClient {
    BlobClient::builder(&server.context())
        .token(TOKEN)
        .api_url(server.api_url())
        .retry(
            vercel_blob::RetryPolicy::new(3)
                .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
        )
        .timeout(timeout)
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-blob#Saves accept long destination names]]
#[tokio::test]
async fn saves_accept_long_destination_names() {
    let server = MockServer::start([Reply::body(200, "text/plain", "long")]).await;
    let dir = tempfile::tempdir().unwrap();
    // Valid on file systems with a 255-byte name limit; a temporary name
    // derived from it must still fit. Windows also limits whole paths to 260
    // characters (tempfile's rename does not lift it), so stay within that
    // there, still longer than the part of a name a temporary name repeats.
    let len = if cfg!(windows) {
        250 - dir.path().as_os_str().len()
    } else {
        240
    };
    assert!(len > 100, "{len}");
    let target = dir.path().join("a".repeat(len));
    let written = server
        .client()
        .get(server.blob_url("public", "a.txt"))
        .send()
        .await
        .unwrap()
        .save_to(&target)
        .await
        .unwrap();
    assert_eq!(written, 4);
    assert_eq!(std::fs::read(&target).unwrap(), b"long");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

// @lat: [[tests#vercel-blob#API URLs keep their query]]
#[tokio::test]
async fn api_urls_keep_their_query() {
    let server = MockServer::start([
        Reply::json(200, put_response("a.txt")),
        Reply::body(200, "application/json", "{}"),
        Reply::json(200, json!({"uploadId": "u1", "key": "k1"})),
    ])
    .await;
    let client = BlobClient::builder(&server.context())
        .token(TOKEN)
        .api_url(format!("{}/?tenant=t", server.api_url()))
        .build()
        .unwrap();
    client.put("a.txt", "x").send().await.unwrap();
    client.delete(["a.txt"]).send().await.unwrap();
    client
        .create_multipart_upload("a.txt")
        .send()
        .await
        .unwrap();
    let paths: Vec<_> = server
        .requests()
        .iter()
        .map(|r| (r.path().to_owned(), r.param("tenant")))
        .collect();
    let tenant = Some("t".to_owned());
    assert_eq!(
        paths,
        [
            ("/api/blob".to_owned(), tenant.clone()),
            ("/api/blob/delete".to_owned(), tenant.clone()),
            ("/api/blob/mpu".to_owned(), tenant),
        ]
    );
}

// @lat: [[tests#vercel-blob#Not modified saves keep the target]]
#[tokio::test]
async fn not_modified_saves_keep_the_target() {
    let server = MockServer::start([Reply::Respond {
        status: 304,
        headers: vec![("etag".into(), "\"v1\"".into())],
        body: Vec::new(),
    }])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("cached.txt");
    std::fs::write(&target, "cached copy").unwrap();
    let download = server
        .client()
        .get(server.blob_url("public", "a.txt"))
        .if_none_match("\"v1\"")
        .send()
        .await
        .unwrap();
    assert!(download.is_not_modified());
    assert_eq!(download.save_to(&target).await.unwrap(), 0);
    assert_eq!(std::fs::read(&target).unwrap(), b"cached copy");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

// @lat: [[tests#vercel-blob#Files that change size fail without retries]]
#[tokio::test]
async fn files_that_change_size_fail_without_retries() {
    // Grown, shrunk, and grown from exactly one read chunk (whose first read
    // then ends right at the declared length).
    for (before, after) in [(1000, 2000), (1000, 10), (1 << 20, 2 << 20)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, vec![7u8; before]).unwrap();
        let file = path.clone();
        // The first attempt fails retryably; the file changes before the
        // retry, which must fail instead of uploading other bytes.
        let server = MockServer::start([
            Reply::with(move |_| {
                std::fs::write(&file, vec![7u8; after]).unwrap();
                Reply::error(500, "internal_server_error", "try again")
            }),
            Reply::json(200, put_response("a.bin")),
        ])
        .await;
        let err = server
            .client()
            .put_file("a.bin", &path)
            .send()
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Body(_)),
            "{before} -> {after}: {err:?}"
        );
        assert!(err.to_string().contains("changed size"), "{err}");
    }
}

// @lat: [[tests#vercel-blob#Timeouts bound inactivity in streamed transfers]]
#[tokio::test]
async fn timeouts_bound_inactivity_in_streamed_transfers() {
    use futures_util::StreamExt as _;
    // Each pause is well under the timeout (which also covers a TLS
    // handshake); the whole transfer takes longer than it.
    let every = Duration::from_millis(350);
    let timeout = Duration::from_secs(1);
    let chunks = vec![b"abcd".to_vec(); 4];
    let server = MockServer::start([
        Reply::json(200, put_response("a.bin")),
        Reply::Trickle {
            chunks: chunks.clone(),
            every,
        },
        Reply::Trickle { chunks, every },
    ])
    .await;
    let client = client_with_timeout(&server, timeout);

    // An upload source that keeps producing, slower than the timeout overall.
    let slow = futures_util::stream::iter(0..4).then(move |_| async move {
        tokio::time::sleep(every).await;
        Ok::<_, std::io::Error>(vec![b'x'; 1024])
    });
    client.put_stream("a.bin", slow).send().await.unwrap();
    assert_eq!(server.request(0).body.len(), 4 * 1024);

    // Downloads that keep producing, read whole and saved to disk.
    let url = server.blob_url("public", "a.bin");
    let bytes = client
        .get(&url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(bytes.len(), 16);
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a.bin");
    let get = client.get(&url).send().await.unwrap();
    assert_eq!(get.save_to(&target).await.unwrap(), 16);

    // A stalled source still fails, with a timeout.
    let stalled = futures_util::stream::iter([Ok::<_, std::io::Error>(vec![b'x'; 8])])
        .chain(futures_util::stream::pending());
    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.put_stream("b.bin", stalled).send(),
    )
    .await
    .expect("stalled upload hung")
    .unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

// @lat: [[tests#vercel-blob#URL schemes are case-insensitive]]
#[tokio::test]
async fn url_schemes_are_case_insensitive() {
    let server = MockServer::start([Reply::body(200, "text/plain", "hi")]).await;
    let url = server
        .blob_url("public", "a.txt")
        .replacen("https", "HTTPS", 1);
    assert!(BlobRef::from(url.as_str()).as_url().is_some(), "{url}");
    let bytes = server
        .client()
        .get(url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), b"hi");
    assert_eq!(server.request(0).path(), "/a.txt");
}

// @lat: [[tests#vercel-blob#Uploads allow time for storing large bodies]]
#[tokio::test]
async fn uploads_allow_time_for_storing_large_bodies() {
    // 16 MiB earns 2 s on top of the 500 ms timeout once sent; the server
    // answers after 1.5 s. A stream (length unknown) and a file (length
    // known, whose end hyper never polls for) both get it, without a retry.
    let stored_late = || {
        Reply::After(
            Duration::from_millis(1500),
            Box::new(Reply::json(200, put_response("big.bin"))),
        )
    };
    let server = MockServer::start([stored_late(), stored_late(), Reply::Stall]).await;
    let client = client_with_timeout(&server, Duration::from_millis(500));
    let big = futures_util::stream::iter([Ok::<_, std::io::Error>(vec![0u8; 16 << 20])]);
    client.put_stream("big.bin", big).send().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    std::fs::write(&path, vec![0u8; 16 << 20]).unwrap();
    client.put_file("big.bin", &path).send().await.unwrap();
    assert_eq!(server.requests().len(), 2, "no retry");

    // A small body earns almost nothing: a server that never answers still
    // times out after about the timeout.
    let small = futures_util::stream::iter([Ok::<_, std::io::Error>(b"hi".to_vec())]);
    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.put_stream("a.txt", small).send(),
    )
    .await
    .expect("stalled server hung the upload")
    .unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// A client whose token has no store id: pathnames are resolved with `head`.
fn client_without_store_id(server: &MockServer) -> BlobClient {
    BlobClient::builder(&server.context())
        .token("token-without-store-id")
        .api_url(server.api_url())
        .retry(vercel_blob::RetryPolicy::none())
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-blob#Resolved URLs must be blob hosts]]
#[tokio::test]
async fn resolved_urls_must_be_blob_hosts() {
    // `.invalid` never resolves: nothing can leave the machine either way.
    let foreign = "https://blob.invalid/a.txt";
    let server = MockServer::start([
        Reply::json(200, head_response(foreign, "a.txt")),
        Reply::json(200, head_response(foreign, "a.txt")),
    ])
    .await;
    let client = client_without_store_id(&server);
    for request in [
        client.get("a.txt").access(Access::Private),
        client.get("a.txt"),
    ] {
        let err = request.send().await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }
    assert_eq!(
        server.requests().len(),
        2,
        "only the head lookups were sent"
    );
}

// @lat: [[tests#vercel-blob#Responses end the storage allowance]]
#[tokio::test]
async fn responses_end_the_storage_allowance() {
    // A 16 MiB body earns 2 s, but once the response starts, only the
    // timeout applies to it: a body that then stalls fails promptly. The
    // delayed case proves the active timer is shortened after the allowance.
    for (delay, min, max) in [
        (Duration::ZERO, Duration::ZERO, Duration::from_millis(1500)),
        (
            Duration::from_millis(800),
            Duration::from_millis(1200),
            Duration::from_millis(1900),
        ),
    ] {
        let stalled = Reply::Partial {
            status: 200,
            total: 100,
            body: b"{".to_vec(),
        };
        let reply = if delay.is_zero() {
            stalled
        } else {
            Reply::After(delay, Box::new(stalled))
        };
        let server = MockServer::start([reply]).await;
        let client = client_with_timeout(&server, Duration::from_millis(500));
        let big = futures_util::stream::iter([Ok::<_, std::io::Error>(vec![0u8; 16 << 20])]);
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            client.put_stream("a.bin", big).send(),
        )
        .await
        .expect("stalled response hung")
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.is_timeout(), "{delay:?}: {err:?}");
        assert!(
            (min..max).contains(&elapsed),
            "{delay:?}: {elapsed:?}, expected {min:?}..{max:?}"
        );
    }
}

// @lat: [[tests#vercel-blob#Multipart parts are bounded by inactivity]]
#[tokio::test]
async fn multipart_parts_are_bounded_by_inactivity() {
    // One 8 MiB part earns 1 s once sent; the server answers after 1.2 s,
    // longer than the 500 ms timeout alone.
    let server = MockServer::start([
        Reply::json(200, json!({ "uploadId": "u1", "key": "k1" })),
        Reply::After(
            Duration::from_millis(1200),
            Box::new(Reply::json(200, json!({ "etag": "etag-1" }))),
        ),
        Reply::json(200, put_response("big.bin")),
    ])
    .await;
    let client = client_with_timeout(&server, Duration::from_millis(500));
    client
        .put("big.bin", vec![0u8; 8 << 20])
        .multipart(true)
        .send()
        .await
        .unwrap();
    assert_eq!(server.requests().len(), 3, "no part was retried");
}

// @lat: [[tests#vercel-blob#Stalled multipart sources time out]]
#[tokio::test]
async fn stalled_multipart_sources_time_out() {
    use futures_util::StreamExt as _;
    let server = MockServer::start([
        Reply::json(200, json!({ "uploadId": "u1", "key": "k1" })),
        Reply::json(200, json!({ "etag": "etag-1" })),
    ])
    .await;
    let client = client_with_timeout(&server, Duration::from_millis(300));
    let before_first_part = futures_util::stream::pending::<std::io::Result<Vec<u8>>>().boxed();
    let after_first_part = futures_util::stream::iter([Ok(vec![0u8; 8 << 20])])
        .chain(futures_util::stream::pending())
        .boxed();
    for source in [before_first_part, after_first_part] {
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            client.put_stream("a.bin", source).multipart(true).send(),
        )
        .await
        .expect("stalled source hung the upload")
        .unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }
}

// @lat: [[tests#vercel-blob#Multipart files check the part limit first]]
#[cfg(unix)] // a sparse file; elsewhere it could allocate 78 GiB
#[tokio::test]
async fn multipart_files_check_the_part_limit_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.bin");
    let file = std::fs::File::create(&path).unwrap();
    let part = u64::try_from(BlobClient::MULTIPART_PART_SIZE).unwrap();
    file.set_len(10_000 * part + 1).unwrap();
    let server = MockServer::start([]).await;
    let err = server
        .client()
        .put_file("huge.bin", &path)
        .multipart(true)
        .send()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("10,000 parts"), "{err}");
    assert!(server.requests().is_empty(), "nothing was sent");
}

/// Collects progress events.
fn recorder() -> (
    std::sync::Arc<std::sync::Mutex<Vec<UploadProgress>>>,
    impl Fn(UploadProgress) + Send + Sync + 'static,
) {
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    (events, move |event| sink.lock().unwrap().push(event))
}

fn progress(events: &std::sync::Mutex<Vec<UploadProgress>>) -> Vec<(u64, Option<u64>)> {
    events
        .lock()
        .unwrap()
        .iter()
        .map(|e| (e.loaded, e.total))
        .collect()
}

const FRAME: u64 = 64 * 1024;

// @lat: [[tests#vercel-blob#Upload progress follows the body]]
#[tokio::test]
async fn upload_progress_follows_the_body() {
    let len = 3 * FRAME + 8;
    let total = Some(len);
    // In-memory, retried once: the retry counts from the start again, and
    // 100% waits for the stored blob.
    let server = MockServer::start([
        Reply::error(503, "service_unavailable", "busy"),
        Reply::json(200, put_response("a.bin")),
    ])
    .await;
    let (events, on_progress) = recorder();
    let body = vec![0u8; len as usize];
    server
        .client()
        .put("a.bin", body)
        .on_progress(on_progress)
        .send()
        .await
        .unwrap();
    let attempt = [(FRAME, total), (2 * FRAME, total), (3 * FRAME, total)];
    let mut expected = vec![(0, total)];
    expected.extend(attempt);
    expected.extend(attempt);
    expected.push((len, total));
    assert_eq!(progress(&events), expected);

    // A file: its size is the total.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.bin");
    std::fs::write(&path, vec![1u8; len as usize]).unwrap();
    let server = MockServer::start([Reply::json(200, put_response("a.bin"))]).await;
    let (events, on_progress) = recorder();
    server
        .client()
        .put_file("a.bin", &path)
        .on_progress(on_progress)
        .send()
        .await
        .unwrap();
    let mut expected = vec![(0, total)];
    expected.extend(attempt);
    expected.push((len, total));
    assert_eq!(progress(&events), expected);

    // A stream: the total is unknown until it has ended.
    let server = MockServer::start([Reply::json(200, put_response("a.bin"))]).await;
    let (events, on_progress) = recorder();
    let chunks = futures_util::stream::iter([
        Ok::<_, std::io::Error>(vec![0u8; 100 * 1024]),
        Ok(vec![0u8; 8]),
    ]);
    server
        .client()
        .put_stream("a.bin", chunks)
        .on_progress(on_progress)
        .send()
        .await
        .unwrap();
    let sent = 100 * 1024 + 8;
    assert_eq!(
        progress(&events),
        [
            (0, None),
            (FRAME, None),
            (100 * 1024, None),
            (sent, None),
            (sent, Some(sent))
        ]
    );
}

// @lat: [[tests#vercel-blob#Multipart progress sums its parts]]
#[tokio::test]
async fn multipart_progress_sums_its_parts() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let len = 9u64 << 20; // two parts, uploaded in parallel
    let failed_once = std::sync::Arc::new(AtomicBool::new(false));
    let part = move |failed_once: std::sync::Arc<AtomicBool>| {
        Reply::with(move |req| {
            let n = req.header("x-mpu-part-number").unwrap().to_owned();
            // Part 2's first attempt fails after its whole body was sent.
            if n == "2" && !failed_once.swap(true, Ordering::SeqCst) {
                return Reply::error(500, "internal_server_error", "try again");
            }
            Reply::json(200, json!({ "etag": format!("etag-{n}") }))
        })
    };
    let server = MockServer::start([
        Reply::json(200, json!({ "uploadId": "u1", "key": "k1" })),
        part(failed_once.clone()),
        part(failed_once.clone()),
        part(failed_once),
        Reply::json(200, put_response("big.bin")),
    ])
    .await;
    let (events, on_progress) = recorder();
    server
        .client()
        .put("big.bin", vec![0u8; len as usize])
        .multipart(true)
        .on_progress(on_progress)
        .send()
        .await
        .unwrap();
    let events = progress(&events);
    assert_eq!(events.first(), Some(&(0, Some(len))));
    assert_eq!(events.last(), Some(&(len, Some(len))));
    // The retried part is not counted twice, and 100% comes only at the end.
    assert!(
        events.iter().all(|&(loaded, _)| loaded <= len),
        "{events:?}"
    );
    assert_eq!(
        events.iter().filter(|&&(loaded, _)| loaded == len).count(),
        1
    );
}

// @lat: [[tests#vercel-blob#Download URLs come from blob URLs]]
#[tokio::test]
async fn download_urls_come_from_blob_urls() {
    let url = "https://store123.public.blob.vercel-storage.com/a%20b.txt?v=2";
    let download = vercel_blob::download_url(url).unwrap();
    assert_eq!(download, format!("{url}&download=1"));
    assert_eq!(
        vercel_blob::download_url(download.as_str()).unwrap(),
        download
    );
    let put: PutBlob = serde_json::from_value(put_response("a.txt")).unwrap();
    assert_eq!(vercel_blob::download_url(&put).unwrap(), put.download_url);
    for wrong in [
        "a.txt",
        "https://example.com/a.txt",
        "https://exa mple.com/a",
    ] {
        let err = vercel_blob::download_url(wrong).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{wrong}: {err:?}");
    }

    // A download URL targets its blob: `get` asks the CDN for the download
    // variant, API calls pass the URL through.
    let server = MockServer::start([
        Reply::body(200, "text/plain", "hi").header("content-disposition", "attachment"),
        Reply::json(
            200,
            head_response(
                "https://store123.public.blob.vercel-storage.com/a.txt",
                "a.txt",
            ),
        ),
    ])
    .await;
    let download = vercel_blob::download_url(server.blob_url("public", "a.txt")).unwrap();
    let got = server.client().get(download.as_str()).send().await.unwrap();
    assert_eq!(got.content_disposition(), Some("attachment"));
    assert_eq!(got.pathname(), "a.txt");
    assert_eq!(server.request(0).param("download").as_deref(), Some("1"));
    server
        .client()
        .head(download.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(server.request(1).param("url"), Some(download));
}
