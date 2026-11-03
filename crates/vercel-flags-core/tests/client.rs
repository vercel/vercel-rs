//! Wire-level tests of the core client against a scripted local server.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http::HeaderMap;
use serde_json::json;
use support::{MockServer, Reply, SDK_KEY, datafile, datafile_json, fetched_datafile, line, sale};
use tokio::sync::mpsc;
use vercel_flags_core::vercel_core::env::Env;
use vercel_flags_core::vercel_core::token::BoxFuture;
use vercel_flags_core::{
    EvaluationError, FlagsClient, Reason, RequestContext, Token, TokenProvider, vercel_core,
};

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(*name, value.parse().unwrap());
    }
    map
}

// @lat: [[tests#vercel-flags-core#Fetches the datafile with the SDK key]]
#[tokio::test]
async fn fetches_the_datafile_with_the_sdk_key() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(1, 1, sale(true)))).await;
    let client = server.builder().project("prj_other").build().unwrap();

    let result = client.evaluate("summer-sale", false).await;
    assert!(*result.value());
    assert_eq!(result.reason(), Reason::Paused);

    let request = &server.requests_to("/v1/datafile")[0];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {SDK_KEY}").as_str())
    );
    assert!(
        request
            .header("user-agent")
            .unwrap()
            .starts_with("vercel-rs-flags/")
    );
    assert_eq!(
        request.header("x-vercel-flags-project-id"),
        Some("prj_other")
    );

    // Within the fresh window, later reads reuse the cache.
    client.evaluate("summer-sale", false).await;
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
}

// @lat: [[tests#vercel-flags-core#Retries transient failures like vercel-blob]]
#[tokio::test]
async fn retries_transient_failures_like_vercel_blob() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = MockServer::start(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => Reply::Status(503, vec![]),
        1 => Reply::Status(429, vec![("retry-after", "0".to_owned())]),
        _ => Reply::Json(200, datafile_json(1, 1, sale(true))),
    })
    .await;
    let client = server.builder().build().unwrap();
    assert!(*client.evaluate("summer-sale", false).await.value());
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // 401 is not retried, and the default is served.
    let server = MockServer::start(|_| {
        Reply::Json(
            401,
            json!({ "error": { "code": "unauthorized", "message": "no" } }),
        )
    })
    .await;
    let client = server.builder().build().unwrap();
    let result = client.evaluate("summer-sale", true).await;
    assert!(*result.value());
    assert_eq!(result.reason(), Reason::Error);
    assert!(matches!(
        result.error(),
        Some(EvaluationError::Unavailable(_))
    ));
    assert_eq!(server.requests().len(), 1);
    assert!(client.initialize().await.unwrap_err().is_unauthorized());
}

// @lat: [[tests#vercel-flags-core#Offline clients use only the embedded datafile]]
#[tokio::test]
async fn offline_clients_use_only_the_embedded_datafile() {
    let client = FlagsClient::builder()
        .sdk_key(SDK_KEY)
        .api_url("http://127.0.0.1:9") // nothing listens here
        .datafile(datafile(1, 1, sale(true)))
        .offline()
        .build()
        .unwrap();
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&headers(&[("x-vercel-id", "r1")]))
            .await
            .value()
    );
    client.shutdown().await;

    let empty = FlagsClient::builder()
        .sdk_key(SDK_KEY)
        .offline()
        .build()
        .unwrap();
    assert!(empty.initialize().await.is_err());
    assert_eq!(
        empty.evaluate("summer-sale", true).await.reason(),
        Reason::Error
    );
}

// Real time: a paused clock auto-advances past request timeouts while the
// mock server is answering.
// @lat: [[tests#vercel-flags-core#Version headers decide freshness on Vercel]]
#[tokio::test]
async fn version_headers_decide_freshness_on_vercel() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(2000, 2, sale(false)))).await;
    let client = server
        .builder()
        .version_headers(true)
        .stale_while_revalidate(Duration::from_millis(200))
        .datafile(datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    let current = headers(&[("x-vercel-flags-config-versions", "flags_prj_test=1000")]);
    let newer = headers(&[("x-vercel-flags-config-versions", "flags_prj_test=2000")]);

    // The header matches the embedded datafile: no network.
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&current)
            .await
            .value()
    );
    assert!(server.requests().is_empty());

    // Newer config within stale-while-revalidate: served stale, refreshed by flush().
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&newer)
            .await
            .value()
    );
    assert!(server.requests().is_empty());
    client.flush().await;
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
    assert!(
        !*client
            .evaluate("summer-sale", true)
            .headers(&newer)
            .await
            .value()
    );

    // Past the window, a newer header blocks on the fetch.
    let client = server
        .builder()
        .version_headers(true)
        .stale_while_revalidate(Duration::from_millis(200))
        .datafile(datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !*client
            .evaluate("summer-sale", true)
            .headers(&newer)
            .await
            .value()
    );
}

// @lat: [[tests#vercel-flags-core#Concurrent reads share one fetch]]
#[tokio::test]
async fn concurrent_reads_share_one_fetch() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(1, 1, sale(true)))).await;
    let client = server.builder().build().unwrap();
    let reads = (0..20).map(|_| {
        let client = client.clone();
        tokio::spawn(async move { *client.evaluate("summer-sale", false).await.value() })
    });
    for read in reads {
        assert!(read.await.unwrap());
    }
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
}

// @lat: [[tests#vercel-flags-core#Stale-if-error bounds cached fallback]]
#[tokio::test(start_paused = true)]
async fn stale_if_error_bounds_cached_fallback() {
    let server = MockServer::start(|_| Reply::Status(500, vec![])).await;
    let client = server
        .builder()
        .datafile(datafile(1, 1, sale(true)))
        .stale_if_error(Duration::from_secs(60))
        .build()
        .unwrap();
    // Expired cache, failing refresh: the cached datafile is still served.
    tokio::time::advance(Duration::from_secs(60)).await;
    let result = client.evaluate("summer-sale", false).await;
    assert!(*result.value());
    // Later reads do not each wait for another failing fetch; the refresh
    // is retried in the background.
    let fetches = server.requests_to("/v1/datafile").len();
    assert!(*client.evaluate("summer-sale", false).await.value());
    assert_eq!(server.requests_to("/v1/datafile").len(), fetches);
    // After the stale-if-error window, defaults.
    tokio::time::advance(Duration::from_secs(61)).await;
    let result = client.evaluate("summer-sale", false).await;
    assert!(!*result.value());
    assert_eq!(result.reason(), Reason::Error);
}

// @lat: [[tests#vercel-flags-core#The stream keeps definitions current]]
#[tokio::test]
async fn the_stream_keeps_definitions_current() {
    let (tx, rx) = mpsc::unbounded_channel();
    let rx = std::sync::Mutex::new(Some(rx));
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/v1/stream" => match rx.lock().unwrap().take() {
            Some(rx) => Reply::Stream(rx),
            None => Reply::Status(503, vec![]),
        },
        _ => Reply::Status(404, vec![]),
    })
    .await;
    let client = server
        .builder()
        .datafile(datafile(1000, 7, sale(false)))
        .build()
        .unwrap();
    let sync = tokio::spawn(client.sync());

    // The embedded revision is current: the server answers `primed`.
    tx.send(line(json!({ "type": "primed", "revision": 7, "projectId": "prj_test", "environment": "production" }))).unwrap();
    wait_for(|| !server.requests_to("/v1/stream").is_empty()).await;
    let stream = &server.requests_to("/v1/stream")[0];
    assert_eq!(stream.header("x-revision"), Some("7"));
    assert_eq!(stream.header("x-retry-attempt"), Some("0"));

    // A pushed datafile replaces the cache; reads never fetch while live.
    tx.send(line(
        json!({ "type": "datafile", "data": datafile_json(2000, 8, sale(true)) }),
    ))
    .unwrap();
    let client2 = client.clone();
    wait_for_async(move || {
        let client = client2.clone();
        async move { *client.evaluate("summer-sale", false).await.value() }
    })
    .await;
    tx.send(line(json!({ "type": "ping" }))).unwrap();
    assert!(server.requests_to("/v1/datafile").is_empty());

    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), sync)
        .await
        .unwrap()
        .unwrap();
}

// Real time (the idle flush waits about 5 s); see above.
// @lat: [[tests#vercel-flags-core#Usage reports batch config reads and evaluations]]
#[tokio::test]
async fn usage_reports_batch_config_reads_and_evaluations() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/v1/datafile" => Reply::Json(200, datafile_json(1, 3, sale(true))),
        _ => Reply::Status(200, vec![]),
    })
    .await;
    let client = server.builder().client_name("checkout").build().unwrap();
    let request = headers(&[("x-vercel-id", "iad1::req1"), ("host", "shop.example")]);
    for _ in 0..3 {
        client
            .evaluate("summer-sale", false)
            .headers(&request)
            .await;
    }
    client.evaluate("missing", false).headers(&request).await;
    // Concurrent flushes share one report.
    let (a, b) = tokio::join!(client.flush(), client.flush());
    let _ = (a, b);

    let ingest = server.requests_to("/v1/ingest");
    assert_eq!(ingest.len(), 1);
    assert_eq!(
        ingest[0].header("x-vercel-flags-flush-reason"),
        Some("idle_timeout")
    );
    let events = ingest[0].json();
    let events = events.as_array().unwrap();
    let reads: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "FLAGS_CONFIG_READ")
        .collect();
    assert_eq!(
        reads.len(),
        1,
        "one config read per request id: {events:#?}"
    );
    assert_eq!(reads[0]["payload"]["vercelRequestId"], "iad1::req1");
    assert_eq!(reads[0]["payload"]["invocationHost"], "shop.example");
    let sale_events: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "FLAG_EVALUATION" && e["payload"]["flagKey"] == "summer-sale")
        .collect();
    assert_eq!(sale_events.len(), 1);
    assert_eq!(sale_events[0]["payload"]["evaluationCount"], 3);
    assert_eq!(sale_events[0]["payload"]["reason"], "paused");
    assert_eq!(sale_events[0]["payload"]["clientName"], "checkout");
    assert_eq!(sale_events[0]["payload"]["revision"], "3");
    let missing = events
        .iter()
        .find(|e| e["payload"]["flagKey"] == "missing")
        .unwrap();
    assert_eq!(missing["payload"]["reason"], "error");

    // Evaluation counts can be turned off; config reads (billing) cannot.
    let client = server.builder().evaluation_metrics(false).build().unwrap();
    client
        .evaluate("summer-sale", false)
        .headers(&headers(&[("x-vercel-id", "r2")]))
        .await;
    client.shutdown().await;
    let last = server.requests_to("/v1/ingest").pop().unwrap();
    assert_eq!(last.header("x-vercel-flags-flush-reason"), Some("shutdown"));
    let events = last.json();
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["type"] == "FLAGS_CONFIG_READ")
    );
}

// @lat: [[tests#vercel-flags-core#Embedded datafiles of unknown age refresh first]]
#[tokio::test]
async fn embedded_datafiles_of_unknown_age_refresh_first() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(2000, 2, sale(false)))).await;
    // Without `fetchedAt` the embedded datafile's age is unknown: the first
    // read fetches, as in `@vercel/flags-core`.
    let client = server
        .builder()
        .datafile(datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    assert!(!*client.evaluate("summer-sale", true).await.value());
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
    // A recent `fetchedAt` is fresh: served without fetching.
    let client = server
        .builder()
        .datafile(fetched_datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    assert!(*client.evaluate("summer-sale", false).await.value());
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
    // When the first fetch fails, the embedded datafile is served.
    let failing = MockServer::start(|_| Reply::Status(500, vec![])).await;
    let client = failing
        .builder()
        .datafile(datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    assert!(*client.evaluate("summer-sale", false).await.value());
}

/// An unsigned JWT for `prj_test` expiring in 2100.
const REQUEST_OIDC_TOKEN: &str = "e30.eyJwcm9qZWN0X2lkIjoicHJqX3Rlc3QiLCJleHAiOjQxMDI0NDQ4MDB9.sig";

// @lat: [[tests#vercel-flags-core#Request OIDC tokens authenticate later reports]]
#[tokio::test]
async fn request_oidc_tokens_authenticate_later_reports() {
    let server = MockServer::start(|_| Reply::Status(200, vec![])).await;
    // No SDK key: the client authenticates with OIDC. The datafile was
    // just fetched, so the read itself never resolves a token.
    let client_with = |env: Env, version_headers: bool| {
        FlagsClient::builder()
            .env(env)
            .api_url(server.url())
            .version_headers(version_headers)
            .datafile(fetched_datafile(1, 1, sale(true)))
            .build()
            .unwrap()
    };
    let client = client_with(Env::from_iter([("VERCEL", "1")]), true);
    let request = headers(&[
        ("x-vercel-oidc-token", REQUEST_OIDC_TOKEN),
        ("x-vercel-id", "iad1::req1"),
    ]);
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&request)
            .await
            .value()
    );
    // Outside requests (no `x-vercel-id`) no config read is recorded.
    client.evaluate("summer-sale", false).await;
    // The report has no request; it uses the token the request carried.
    client.shutdown().await;
    assert!(server.requests_to("/v1/datafile").is_empty());
    let ingest = server.requests_to("/v1/ingest");
    assert_eq!(ingest.len(), 1);
    assert_eq!(
        ingest[0].header("authorization"),
        Some(format!("Bearer {REQUEST_OIDC_TOKEN}").as_str())
    );
    let events = ingest[0].json();
    let reads = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "FLAGS_CONFIG_READ")
        .count();
    assert_eq!(reads, 1);

    // Off Vercel any client could send the header, so it is ignored, even
    // with version headers turned on.
    for version_headers in [false, true] {
        let client = client_with(Env::default(), version_headers);
        client
            .evaluate("summer-sale", false)
            .headers(&request)
            .await;
        client.shutdown().await;
        assert_eq!(server.requests_to("/v1/ingest").len(), 1);
    }
}

// @lat: [[tests#vercel-flags-core#Request scopes supply headers]]
#[tokio::test]
async fn request_scopes_supply_headers() {
    let server = MockServer::start(|_| Reply::Status(200, vec![])).await;
    let client = FlagsClient::builder()
        .env(Env::from_iter([("VERCEL", "1")]))
        .api_url(server.url())
        .datafile(fetched_datafile(1, 1, sale(true)))
        .build()
        .unwrap();
    let request = headers(&[
        ("x-vercel-oidc-token", REQUEST_OIDC_TOKEN),
        ("x-vercel-id", "iad1::scoped"),
    ]);
    // No `.headers()`: the evaluation reads the enclosing scope's.
    let value = RequestContext::new(request)
        .scope(async { *client.evaluate("summer-sale", false).await.value() })
        .await;
    assert!(value);
    client.shutdown().await;
    let ingest = server.requests_to("/v1/ingest");
    assert_eq!(ingest.len(), 1);
    assert_eq!(
        ingest[0].header("authorization"),
        Some(format!("Bearer {REQUEST_OIDC_TOKEN}").as_str())
    );
    let events = ingest[0].json();
    let read = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "FLAGS_CONFIG_READ")
        .unwrap()
        .clone();
    assert_eq!(read["payload"]["vercelRequestId"], "iad1::scoped", "{read}");
}

/// Fails with a transient credential error once, then returns the SDK key.
struct FlakyProvider(AtomicUsize);

impl TokenProvider for FlakyProvider {
    fn token(&self) -> BoxFuture<'static, vercel_core::Result<Token>> {
        let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                Err(vercel_core::Error::credentials_unavailable(
                    "token refresh timed out",
                ))
            } else {
                Ok(Token::from(SDK_KEY))
            }
        })
    }
}

// @lat: [[tests#vercel-flags-core#Transient credential failures are retried]]
#[tokio::test]
async fn transient_credential_failures_are_retried() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(1, 1, sale(true)))).await;
    let client = server
        .builder()
        .token_provider(FlakyProvider(AtomicUsize::new(0)))
        .build()
        .unwrap();
    assert!(*client.evaluate("summer-sale", false).await.value());
    assert_eq!(server.requests_to("/v1/datafile").len(), 1);
}

// Real time; see above.
// @lat: [[tests#vercel-flags-core#Older requests never renew a failing cache]]
#[tokio::test]
async fn older_requests_never_renew_a_failing_cache() {
    let server = MockServer::start(|_| Reply::Status(500, vec![])).await;
    let client = server
        .builder()
        .version_headers(true)
        .stale_while_revalidate(Duration::ZERO)
        .stale_if_error(Duration::from_millis(200))
        .datafile(datafile(1000, 1, sale(true)))
        .build()
        .unwrap();
    let current = headers(&[("x-vercel-flags-config-versions", "flags_prj_test=1000")]);
    let newer = headers(&[("x-vercel-flags-config-versions", "flags_prj_test=2000")]);
    // A newer request finds the cache behind; the refresh fails, so the
    // cached datafile is served within stale-if-error.
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&newer)
            .await
            .value()
    );
    // Requests that still expect the old version are served from the cache,
    // but do not count as proof that it is current…
    assert!(
        *client
            .evaluate("summer-sale", false)
            .headers(&current)
            .await
            .value()
    );
    // …so once stale-if-error runs out they serve defaults too.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let late = client
        .evaluate("summer-sale", false)
        .headers(&current)
        .await;
    assert!(!*late.value());
    assert_eq!(late.reason(), Reason::Error);
}

#[tokio::test]
async fn rejects_invalid_sdk_keys() {
    let err = FlagsClient::builder()
        .sdk_key("sk_live_nope")
        .build()
        .unwrap_err();
    assert!(matches!(err, vercel_flags_core::Error::InvalidSdkKey));
}

// @lat: [[tests#vercel-flags-core#Futures are Send and static]]
#[tokio::test]
async fn futures_are_send_and_static() {
    let server = MockServer::start(|_| Reply::Json(200, datafile_json(1, 1, sale(true)))).await;
    let client = server.builder().build().unwrap();
    let evaluate = client.evaluate("summer-sale", false).into_future();
    let snapshot = client.snapshot().into_future();
    let flush = client.flush();
    drop(client);
    assert!(*tokio::spawn(evaluate).await.unwrap().value());
    let snapshot = tokio::spawn(snapshot).await.unwrap();
    assert!(*snapshot.evaluate("summer-sale", false, &json!({})).value());
    tokio::spawn(flush).await.unwrap();
}

async fn wait_for(condition: impl Fn() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met");
}

async fn wait_for_async<F: Future<Output = bool>>(condition: impl Fn() -> F) {
    for _ in 0..200 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met");
}

use std::future::IntoFuture;
