//! Exchanging OIDC tokens for other audiences, against a scripted issuer.
#![cfg(feature = "oidc-exchange")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use vercel_core::context::{OIDC_HEADER, OIDC_TOKEN_VAR};
use vercel_core::oidc::OidcClient;
use vercel_core::{Context, Error};

struct Recorded {
    method: String,
    path: String,
    body: Value,
}

type Handler = dyn Fn(&Recorded) -> Response<Full<Bytes>> + Send + Sync;

fn reply(status: u16, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(body.into()))
        .unwrap()
}

/// An issuer answering every request with `handler`'s response.
struct Issuer {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Issuer {
    /// An issuer answering with `handler`'s status and JSON body.
    async fn start(handler: impl Fn(&Recorded) -> (u16, Value) + Send + Sync + 'static) -> Self {
        Self::start_raw(move |request| {
            let (status, body) = handler(request);
            reply(status, body.to_string())
        })
        .await
    }

    async fn start_raw(
        handler: impl Fn(&Recorded) -> Response<Full<Bytes>> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let recorded = requests.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (handler, recorded) = (handler.clone(), recorded.clone());
                let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                    let (handler, recorded) = (handler.clone(), recorded.clone());
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.unwrap().to_bytes();
                        let request = Recorded {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_owned(),
                            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                        };
                        let response = handler(&request);
                        recorded.lock().unwrap().push(request);
                        Ok::<_, Infallible>(response)
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        Self { url, requests }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn last(&self) -> (String, String, Value) {
        let requests = self.requests.lock().unwrap();
        let last = requests.last().unwrap();
        (last.method.clone(), last.path.clone(), last.body.clone())
    }
}

fn context(vars: &[(&str, &str)]) -> Context {
    Context::builder()
        .env(vars.iter().copied().collect())
        .build()
        .unwrap()
}

fn client(issuer: &Issuer, ctx: &Context) -> OidcClient {
    OidcClient::builder(ctx)
        .oidc_url(&issuer.url)
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-core#OIDC Exchange#Exchanges the context's token for an audience]]
#[tokio::test]
async fn exchanges_the_contexts_token_for_an_audience() {
    let issuer = Issuer::start(|request| {
        let token = format!(
            "{}-for-{}",
            request.body["token"].as_str().unwrap(),
            request.body["aud"].as_str().unwrap()
        );
        (200, json!({ "token": token, "expiry": 4102444800u64 }))
    })
    .await;
    let ctx = context(&[(OIDC_TOKEN_VAR, "env")]);
    let oidc = client(&issuer, &ctx);

    let token = oidc.exchange("api://one").jti("j1").await.unwrap();
    assert_eq!(token.expose(), "env-for-api://one");
    let (method, path, body) = issuer.last();
    assert_eq!((method.as_str(), path.as_str()), ("POST", "/~token"));
    assert_eq!(
        body,
        json!({ "token": "env", "aud": "api://one", "jti": "j1" })
    );

    // Without the `jti`, it is another exchange.
    oidc.exchange("api://one").await.unwrap();
    assert_eq!(issuer.count(), 2);
    assert_eq!(
        issuer.last().2,
        json!({ "token": "env", "aud": "api://one" })
    );

    // A request's token is the one exchanged in its context.
    let mut headers = HeaderMap::new();
    headers.insert(OIDC_HEADER, HeaderValue::from_static("request"));
    let request = oidc.with_context(&ctx.with_headers(&headers));
    let token = request.exchange("api://two").await.unwrap();
    assert_eq!(token.expose(), "request-for-api://two");

    // The issuer's URL may have a path.
    let prefixed = OidcClient::builder(&ctx)
        .oidc_url(format!("{}/base/", issuer.url))
        .build()
        .unwrap();
    prefixed.exchange("api://x").await.unwrap();
    assert_eq!(issuer.last().1, "/base/~token");
}

// @lat: [[tests#vercel-core#OIDC Exchange#Exchanged tokens are reused until they expire]]
#[tokio::test]
async fn exchanged_tokens_are_reused_until_they_expire() {
    let exchanges = AtomicUsize::new(0);
    let issuer = Issuer::start(move |request| {
        let n = exchanges.fetch_add(1, Ordering::SeqCst);
        let token = request.body["token"].as_str().unwrap();
        let expiry = match token {
            "no-expiry" => Value::Null,
            "expired" => json!(1),
            _ => json!(4102444800u64),
        };
        (
            200,
            json!({ "token": format!("{token}-{n}"), "expiry": expiry }),
        )
    })
    .await;
    let ctx = context(&[(OIDC_TOKEN_VAR, "env")]);
    let oidc = client(&issuer, &ctx);

    let first = oidc.exchange("api://x").jti("j").await.unwrap();
    assert_eq!(first.expose(), "env-0");
    let again = oidc.exchange("api://x").jti("j").await.unwrap();
    assert_eq!(again.expose(), "env-0");
    assert_eq!(issuer.count(), 1);

    // Derived contexts and other clients built from the context share the
    // cache, keyed by the token exchanged: another request's token is
    // exchanged on its own.
    let same = oidc.with_context(&ctx.with_headers(&HeaderMap::new()));
    assert_eq!(
        same.exchange("api://x").jti("j").await.unwrap().expose(),
        "env-0"
    );
    let other = client(&issuer, &ctx).exchange("api://x").jti("j");
    assert_eq!(other.await.unwrap().expose(), "env-0");
    let mut headers = HeaderMap::new();
    headers.insert(OIDC_HEADER, HeaderValue::from_static("request"));
    let request = oidc.with_context(&ctx.with_headers(&headers));
    assert_eq!(
        request.exchange("api://x").jti("j").await.unwrap().expose(),
        "request-1"
    );
    assert_eq!(issuer.count(), 2);

    // Any other audience, `jti` or issuer is another exchange.
    oidc.exchange("api://y").jti("j").await.unwrap();
    oidc.exchange("api://x").jti("k").await.unwrap();
    oidc.exchange("api://x").await.unwrap();
    let prefixed = OidcClient::builder(&ctx)
        .oidc_url(format!("{}/base", issuer.url))
        .build()
        .unwrap();
    prefixed.exchange("api://x").jti("j").await.unwrap();
    assert_eq!(issuer.count(), 6);

    // `skip_cache` exchanges again, and its token replaces the cached one.
    let fresh = oidc
        .exchange("api://x")
        .jti("j")
        .skip_cache()
        .await
        .unwrap();
    assert_eq!(fresh.expose(), "env-6");
    let again = oidc.exchange("api://x").jti("j").await.unwrap();
    assert_eq!(again.expose(), "env-6");
    assert_eq!(issuer.count(), 7);

    // Another context has its own cache.
    let ctx2 = context(&[(OIDC_TOKEN_VAR, "env")]);
    client(&issuer, &ctx2)
        .exchange("api://x")
        .jti("j")
        .await
        .unwrap();
    assert_eq!(issuer.count(), 8);

    // Tokens without an expiry, or already expired, are not kept.
    for token in ["no-expiry", "expired"] {
        oidc.exchange("api://x").token(token).await.unwrap();
        oidc.exchange("api://x").token(token).await.unwrap();
    }
    assert_eq!(issuer.count(), 12);
}

// @lat: [[tests#vercel-core#OIDC Exchange#Contexts exchange without a client]]
#[tokio::test]
async fn contexts_exchange_without_a_client() {
    let issuer = Issuer::start(|request| {
        let token = format!("{}-exchanged", request.body["token"].as_str().unwrap());
        (200, json!({ "token": token }))
    })
    .await;
    let ctx = Context::builder()
        .env([(OIDC_TOKEN_VAR, "env")].into_iter().collect())
        .oidc_url(format!("{}/base", issuer.url))
        .build()
        .unwrap();

    let token = ctx.exchange_oidc_token("api://svc").await.unwrap();
    assert_eq!(token.expose(), "env-exchanged");
    assert_eq!(issuer.last().1, "/base/~token");

    let mut headers = HeaderMap::new();
    headers.insert(OIDC_HEADER, HeaderValue::from_static("request"));
    let token = ctx
        .with_headers(&headers)
        .exchange_oidc_token("api://svc")
        .await
        .unwrap();
    assert_eq!(token.expose(), "request-exchanged");

    // A client without its own issuer uses the context's.
    OidcClient::new(&ctx)
        .unwrap()
        .exchange("api://svc")
        .await
        .unwrap();
    assert_eq!(issuer.count(), 3);
    assert_eq!(issuer.last().1, "/base/~token");
}

// @lat: [[tests#vercel-core#OIDC Exchange#Exchange failures keep their status]]
#[tokio::test]
async fn exchange_failures_keep_their_status() {
    let ctx = context(&[(OIDC_TOKEN_VAR, "env")]);

    // A transient failure is retried.
    let attempts = AtomicUsize::new(0);
    let issuer = Issuer::start(move |_| match attempts.fetch_add(1, Ordering::SeqCst) {
        0 => (503, json!({ "error": "busy" })),
        _ => (200, json!({ "token": "exchanged" })),
    })
    .await;
    let token = client(&issuer, &ctx).exchange("api://x").await.unwrap();
    assert_eq!(token.expose(), "exchanged");
    assert_eq!(issuer.count(), 2);

    // Others are not, and keep the issuer's status and message.
    let issuer = Issuer::start(|_| (400, json!({ "error": "Invalid audience" }))).await;
    let err = client(&issuer, &ctx)
        .exchange("https://vercel.com")
        .await
        .unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(400));
    assert!(err.to_string().contains("Invalid audience"), "{err}");
    assert_eq!(issuer.count(), 1);

    // One that outlasts the retries is `CredentialsUnavailable`.
    let issuer = Issuer::start(|_| (503, json!({ "error": "busy" }))).await;
    let err = client(&issuer, &ctx).exchange("api://x").await.unwrap_err();
    assert!(matches!(err, Error::CredentialsUnavailable(_)), "{err}");
    assert_eq!(issuer.count(), 3);
}

// @lat: [[tests#vercel-core#OIDC Exchange#A given token is exchanged without a lookup]]
#[tokio::test]
async fn a_given_token_is_exchanged_without_a_lookup() {
    let issuer = Issuer::start(|request| {
        let token = request.body["token"].as_str().unwrap();
        (200, json!({ "token": format!("{token}-exchanged") }))
    })
    .await;
    // A context with no token: the lookup would fail, and is not needed.
    let oidc = client(&issuer, &context(&[]));
    let token = oidc.exchange("api://x").token("given").await.unwrap();
    assert_eq!(token.expose(), "given-exchanged");
    assert_eq!(
        issuer.last().2,
        json!({ "token": "given", "aud": "api://x" })
    );

    // Without one, the context's lookup decides, and nothing is sent.
    let err = oidc.exchange("api://x").await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
    assert_eq!(issuer.count(), 1);
}

// @lat: [[tests#vercel-core#OIDC Exchange#Malformed responses are decode errors]]
#[tokio::test]
async fn malformed_responses_are_decode_errors() {
    let ctx = context(&[(OIDC_TOKEN_VAR, "env")]);
    let too_large = format!(r#"{{"token": "{}"}}"#, "x".repeat(64 * 1024));
    for body in [
        r#"{"jwt": "t"}"#,
        r#"{"token": ""}"#,
        "not json",
        &too_large,
    ] {
        let body = body.to_owned();
        let issuer = Issuer::start_raw(move |_| reply(200, body.clone())).await;
        let err = client(&issuer, &ctx).exchange("api://x").await.unwrap_err();
        assert!(matches!(err, Error::Decode(_)), "{err}");
        assert_eq!(issuer.count(), 1);
    }

    // An oversized error body is cut short, and its status kept.
    let issuer = Issuer::start_raw(|_| reply(400, "x".repeat(128 * 1024))).await;
    let err = client(&issuer, &ctx).exchange("api://x").await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(400));
}

// @lat: [[tests#vercel-core#OIDC Exchange#Rate limits wait for Retry-After]]
#[tokio::test]
async fn rate_limits_wait_for_retry_after() {
    let ctx = context(&[(OIDC_TOKEN_VAR, "env")]);
    let attempts = AtomicUsize::new(0);
    let issuer = Issuer::start_raw(move |_| match attempts.fetch_add(1, Ordering::SeqCst) {
        0 => {
            let mut response = reply(429, r#"{"error": "slow down"}"#);
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
            response
        }
        _ => reply(200, r#"{"token": "exchanged"}"#),
    })
    .await;
    let start = Instant::now();
    let token = client(&issuer, &ctx).exchange("api://x").await.unwrap();
    assert_eq!(token.expose(), "exchanged");
    assert_eq!(issuer.count(), 2);
    assert!(
        start.elapsed() >= Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
}

// @lat: [[tests#vercel-core#OIDC Exchange#Exchange requests redact their token]]
#[test]
fn exchange_requests_redact_their_token() {
    let ctx = context(&[]);
    let request = OidcClient::new(&ctx)
        .unwrap()
        .exchange("api://x")
        .token("secret");
    let debug = format!("{request:?}");
    assert!(!debug.contains("secret"), "{debug}");
    assert!(debug.contains("api://x"), "{debug}");
}
