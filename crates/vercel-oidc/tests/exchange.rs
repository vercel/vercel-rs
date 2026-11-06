//! Exchanging the deployment's token for other audiences, against a scripted
//! OIDC service.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use support::{MockServer, Reply};
use vercel_core::RetryPolicy;
use vercel_oidc::OidcClient;

const DEPLOYMENT_TOKEN: &str = "deployment-token";

fn in_an_hour() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

fn client(server: &MockServer) -> OidcClient {
    OidcClient::builder()
        .env(vercel_core::env::Env::from_iter([(
            OidcClient::ENV_VAR,
            DEPLOYMENT_TOKEN,
        )]))
        .oidc_url(server.url())
        .retry(RetryPolicy::new(2).with_backoff(Duration::from_millis(1), Duration::from_millis(2)))
        .without_local_refresh()
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-oidc#Exchanges for an audience and caches until expiry]]
#[tokio::test]
async fn exchanges_for_an_audience_and_caches_until_expiry() {
    let server = MockServer::start(|request| {
        let body = request.json();
        Reply::Json(
            200,
            json!({ "token": format!("for-{}", body["aud"].as_str().unwrap()), "expiry": in_an_hour() }),
        )
    })
    .await;
    let oidc = client(&server);
    let token = oidc.token().audience("api://one").jti("j1").await.unwrap();
    assert_eq!(token.expose(), "for-api://one");
    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].uri, "/~token");
    assert_eq!(
        requests[0].json(),
        json!({ "token": DEPLOYMENT_TOKEN, "aud": "api://one", "jti": "j1" })
    );
    // Cached by token, audience and jti, until `expiry`.
    oidc.token().audience("api://one").jti("j1").await.unwrap();
    assert_eq!(server.requests().len(), 1);
    oidc.token().audience("api://one").await.unwrap();
    oidc.token().audience("api://two").jti("j1").await.unwrap();
    assert_eq!(server.requests().len(), 3);
    // `skip_cache` exchanges again.
    oidc.token()
        .audience("api://one")
        .jti("j1")
        .skip_cache()
        .await
        .unwrap();
    assert_eq!(server.requests().len(), 4);
}

// @lat: [[tests#vercel-oidc#Exchanged tokens honour the expiration buffer]]
#[tokio::test]
async fn exchanged_tokens_honour_the_expiration_buffer() {
    let soon = in_an_hour() - 3600 + 30;
    let server =
        MockServer::start(move |_| Reply::Json(200, json!({ "token": "short", "expiry": soon })))
            .await;
    let oidc = client(&server);
    oidc.token().audience("api://x").await.unwrap();
    // A cached token that would expire within the buffer is not served: the
    // exchange runs again, and its 30-second token is refused too.
    let err = oidc
        .token()
        .audience("api://x")
        .expiration_buffer(Duration::from_secs(300))
        .await
        .unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
    assert!(err.to_string().contains("expiration buffer"), "{err}");
    assert_eq!(server.requests().len(), 2);
    // Callers needing less still get the cached one.
    oidc.token().audience("api://x").await.unwrap();
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn tokens_without_expiry_are_not_cached() {
    let server = MockServer::start(|_| Reply::Json(200, json!({ "token": "exchanged" }))).await;
    let oidc = client(&server);
    for _ in 0..2 {
        oidc.token().audience("api://x").await.unwrap();
    }
    assert_eq!(server.requests().len(), 2);
}

// @lat: [[tests#vercel-oidc#Exchange failures keep their status]]
#[tokio::test]
async fn exchange_failures_keep_their_status() {
    // Transient failures are retried.
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let server = MockServer::start(move |_| {
        match attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Reply::Status(503, vec![]),
            _ => Reply::Json(200, json!({ "token": "exchanged" })),
        }
    })
    .await;
    client(&server).token().audience("api://x").await.unwrap();
    assert_eq!(server.requests().len(), 2);
    // Others are not, and keep their status.
    let server =
        MockServer::start(|_| Reply::Json(400, json!({ "error": "invalid audience" }))).await;
    let err = client(&server).token().audience("bad").await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(400));
    assert_eq!(server.requests().len(), 1);
    // `jti` and `skip_cache` only make sense with an audience.
    let err = client(&server).token().jti("j").await.unwrap_err();
    assert!(err.to_string().contains("audience"), "{err}");
    assert_eq!(server.requests().len(), 1);
}
