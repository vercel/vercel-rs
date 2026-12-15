//! The Runtime Cache client against a scripted local cache service.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::convert::Infallible;
use std::future::IntoFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use vercel_core::{Context, RetryPolicy};
use vercel_runtime_cache::{Error, RuntimeCacheClient};

const KEY_HASH: &str = "2c70e12b7a0646f92279f427c7b38e7334d8e5389cff167a1dc30e73f826b683";

#[derive(Clone)]
struct Recorded {
    method: String,
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    body: Bytes,
}

struct Reply {
    status: u16,
    state: Option<&'static str>,
    body: &'static str,
    delay: Duration,
}

fn ok() -> Reply {
    Reply {
        status: 200,
        state: None,
        body: "",
        delay: Duration::ZERO,
    }
}

fn fresh(body: &'static str) -> Reply {
    Reply {
        state: Some("fresh"),
        body,
        ..ok()
    }
}

type Handler = dyn Fn(&Recorded) -> Reply + Send + Sync;

/// A cache service answering every request with `handler`'s reply.
struct Service {
    endpoint: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Service {
    async fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/suspense-cache/",
            listener.local_addr().unwrap()
        );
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
                        let request = Recorded {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_owned(),
                            query: parts.uri.query().map(str::to_owned),
                            headers: parts.headers,
                            body: body.collect().await.unwrap().to_bytes(),
                        };
                        let reply = handler(&request);
                        recorded.lock().unwrap().push(request);
                        tokio::time::sleep(reply.delay).await;
                        let mut response = Response::builder().status(reply.status);
                        if let Some(state) = reply.state {
                            response = response.header("x-vercel-cache-state", state);
                        }
                        Ok::<_, Infallible>(
                            response.body(Full::new(Bytes::from(reply.body))).unwrap(),
                        )
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        Self { endpoint, requests }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    fn context(&self, vars: &[(&str, &str)]) -> Context {
        let mut all = vec![
            ("RUNTIME_CACHE_ENDPOINT", self.endpoint.as_str()),
            ("RUNTIME_CACHE_HEADERS", "{}"),
        ];
        all.extend_from_slice(vars);
        Context::builder()
            .env(all.into_iter().collect())
            .build()
            .unwrap()
    }

    fn client(&self) -> RuntimeCacheClient {
        RuntimeCacheClient::builder(&self.context(&[]))
            .namespace("ns")
            .build()
            .unwrap()
    }
}

// @lat: [[tests#vercel-runtime-cache#Operations send the cache wire format]]
#[tokio::test]
async fn operations_send_the_cache_wire_format() {
    let service = Service::start(|request| match request.method.as_str() {
        "GET" => fresh(r#"{"value":42}"#),
        _ => ok(),
    })
    .await;
    let ctx = service.context(&[(
        "RUNTIME_CACHE_HEADERS",
        r#"{"x-runtime-routing":"route","Authorization":"Bearer platform"}"#,
    )]);
    let cache = RuntimeCacheClient::builder(&ctx)
        .namespace("ns")
        .build()
        .unwrap();

    cache
        .set("key", json!({ "value": 42, "html": "<b>&</b>" }))
        .ttl(Duration::from_millis(59_500))
        .tags(["a&b", "c?d é"])
        .name("display")
        .await
        .unwrap();
    let got: Option<Value> = cache.get("key").await.unwrap();
    assert_eq!(got, Some(json!({ "value": 42 })));
    cache.delete("key").await.unwrap();
    cache.expire_tags(["a&b", "c?d é"]).await.unwrap();
    cache.expire_tags(Vec::<String>::new()).await.unwrap();

    let requests = service.requests();
    let item = format!("/v1/suspense-cache/ns${KEY_HASH}");
    let shape: Vec<_> = requests
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str(), r.query.as_deref()))
        .collect();
    assert_eq!(
        shape,
        [
            ("POST", item.as_str(), None),
            ("GET", item.as_str(), None),
            ("DELETE", item.as_str(), None),
            (
                "POST",
                "/v1/suspense-cache/revalidate",
                Some("tags=a%26b%2Cc%3Fd+%C3%A9")
            ),
        ]
    );
    for request in &requests {
        assert_eq!(request.headers["x-runtime-routing"], "route");
        assert_eq!(request.headers["authorization"], "Bearer platform");
        let user_agent = request.headers["user-agent"].to_str().unwrap();
        assert!(
            user_agent.starts_with("vercel-rs-runtime-cache/"),
            "{user_agent}"
        );
    }
    let set = &requests[0];
    assert_eq!(set.headers["content-type"], "application/json");
    assert_eq!(set.headers["x-vercel-revalidate"], "60");
    assert_eq!(
        set.headers["x-vercel-cache-tags"].as_bytes(),
        "a&b,c?d é".as_bytes()
    );
    assert_eq!(set.headers["x-vercel-cache-item-name"], "display");
    let body: Value = serde_json::from_slice(&set.body).unwrap();
    assert_eq!(body, json!({ "value": 42, "html": "<b>&</b>" }));
    assert!(std::str::from_utf8(&set.body).unwrap().contains("<b>&</b>"));
}

// @lat: [[tests#vercel-runtime-cache#Only fresh entries are hits]]
#[tokio::test]
async fn only_fresh_entries_are_hits() {
    let cases = [
        ("fresh", 200, Some("fresh"), "null", Some(Value::Null)),
        ("any case", 200, Some("Fresh"), "2", Some(json!(2))),
        ("stale", 200, Some("stale"), "not json", None),
        ("expired", 200, Some("expired"), "1", None),
        ("no state", 200, None, "1", None),
        ("missing", 404, None, "", None),
    ];
    for (name, status, state, body, want) in cases {
        let service = Service::start(move |_| Reply {
            status,
            state,
            body,
            ..ok()
        })
        .await;
        let got: Option<Value> = service.client().get("key").await.unwrap();
        assert_eq!(got, want, "{name}");
    }
}

// @lat: [[tests#vercel-runtime-cache#Failures are errors, not misses]]
#[tokio::test]
async fn failures_are_errors_not_misses() {
    let service = Service::start(|request| match request.path.rsplit('/').next().unwrap() {
        "bad" => fresh("bad"),
        "trailing" => fresh("{} {}"),
        _ => Reply {
            status: 503,
            body: "secret detail",
            ..fresh("")
        },
    })
    .await;
    let cache = service.client();

    let err = cache.get::<Value>("key").await.unwrap_err();
    assert!(matches!(err, Error::Status { .. }), "{err}");
    assert_eq!(err.status(), Some(http::StatusCode::SERVICE_UNAVAILABLE));
    assert!(!err.to_string().contains("secret"), "{err}");
    for err in [
        cache.set("key", 1).await.unwrap_err(),
        cache.delete("key").await.unwrap_err(),
        cache.expire_tags(["tag"]).await.unwrap_err(),
    ] {
        assert_eq!(err.status(), Some(http::StatusCode::SERVICE_UNAVAILABLE));
    }
    // Nothing is retried.
    assert_eq!(service.requests().len(), 4);

    let identity = RuntimeCacheClient::builder(&service.context(&[]))
        .key_hash(str::to_owned)
        .build()
        .unwrap();
    let err = identity.get::<Value>("bad").await.unwrap_err();
    assert!(matches!(err, Error::Json(_)), "{err}");
    let err = identity.get::<Value>("trailing").await.unwrap_err();
    assert!(matches!(err, Error::Json(_)), "{err}");
    let err = identity.get::<u32>("bad").await.unwrap_err();
    assert!(matches!(err, Error::Json(_)), "{err}");
}

// @lat: [[tests#vercel-runtime-cache#Retries are opt-in]]
#[tokio::test]
async fn retries_are_opt_in() {
    // Every third request succeeds; the others fail with a `503`, or a `400`
    // for keys ending in `bad`.
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let service = Service::start(move |request| {
        let n = seen.fetch_add(1, Ordering::SeqCst);
        let status = match (n % 3, request.path.ends_with("bad")) {
            (_, true) => 400,
            (2, false) => 200,
            _ => 503,
        };
        Reply {
            status,
            ..fresh("7")
        }
    })
    .await;
    let retrying = RuntimeCacheClient::builder(&service.context(&[]))
        .key_hash(str::to_owned)
        .retry(RetryPolicy::new(2).with_backoff(Duration::from_millis(1), Duration::from_millis(1)))
        .build()
        .unwrap();

    assert_eq!(retrying.get::<u32>("key").await.unwrap(), Some(7));
    retrying.set("key", 7).await.unwrap();
    retrying.expire_tags(["tag"]).await.unwrap();
    assert_eq!(service.requests().len(), 9);

    // Client errors are not retried.
    let err = retrying.delete("bad").await.unwrap_err();
    assert_eq!(err.status(), Some(http::StatusCode::BAD_REQUEST));
    assert_eq!(service.requests().len(), 10);

    // Without a policy, the first `503` is returned.
    count.store(0, Ordering::SeqCst);
    let once = RuntimeCacheClient::new(&service.context(&[])).unwrap();
    let err = once.get::<u32>("key").await.unwrap_err();
    assert_eq!(err.status(), Some(http::StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(service.requests().len(), 11);
}

// @lat: [[tests#vercel-runtime-cache#Requests time out]]
#[tokio::test]
async fn requests_time_out() {
    let service = Service::start(|_| Reply {
        delay: Duration::from_secs(5),
        ..fresh("1")
    })
    .await;
    let ctx = service.context(&[("RUNTIME_CACHE_TIMEOUT", "50")]);
    let cache = RuntimeCacheClient::new(&ctx).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(2), cache.get::<u32>("key"))
        .await
        .expect("the client's timeout did not fire")
        .unwrap_err();
    assert!(err.is_timeout(), "{err}");
    assert!(
        !err.to_string().contains("suspense-cache"),
        "URL leaked: {err}"
    );

    // The builder's timeout wins over the variable.
    let cache = RuntimeCacheClient::builder(&ctx)
        .timeout(Duration::from_millis(20))
        .build()
        .unwrap();
    assert!(cache.get::<u32>("key").await.unwrap_err().is_timeout());
}

// @lat: [[tests#vercel-runtime-cache#Invalid input fails before sending]]
#[tokio::test]
async fn invalid_input_fails_before_sending() {
    let service = Service::start(|_| ok()).await;
    let cache = service.client();
    for tags in [&["a,b"][..], &["ok", "x,y"]] {
        let err = cache
            .set("key", 1)
            .tags(tags.iter().copied())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{tags:?}: {err}");
        let err = cache.expire_tags(tags.iter().copied()).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{tags:?}: {err}");
    }
    let err = cache.set("key", 1).tag("x\ny").await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    let err = cache.set("key", 1).name("a\r\nb").await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err}");

    struct Unserializable;
    impl serde::Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("no"))
        }
    }
    let err = cache.set("key", Unserializable).await.unwrap_err();
    assert!(matches!(err, Error::Json(_)), "{err}");

    assert!(service.requests().is_empty());
}

#[tokio::test]
async fn entries_over_the_limit_are_errors() {
    let service = Service::start(|_| fresh(r#""longer than eight bytes""#)).await;
    let cache = RuntimeCacheClient::builder(&service.context(&[]))
        .max_entry_size(8)
        .build()
        .unwrap();
    let err = cache.get::<String>("key").await.unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge { limit: 8 }), "{err}");
}

#[tokio::test]
async fn missing_configuration_fails_the_build() {
    let ctx = Context::builder()
        .env(std::iter::empty::<(String, String)>().collect())
        .build()
        .unwrap();
    let err = RuntimeCacheClient::new(&ctx).unwrap_err();
    assert!(matches!(err, Error::Core(_)), "{err}");
    assert!(err.to_string().contains("RUNTIME_CACHE_ENDPOINT"), "{err}");
}

#[tokio::test]
async fn debug_shows_keys_but_not_values() {
    let service = Service::start(|_| ok()).await;
    let set = service.client().set("the-key", "the-value");
    let debug = format!("{set:?}");
    assert!(debug.contains("the-key"), "{debug}");
    assert!(debug.contains("body_len: Ok(11)"), "{debug}");
    assert!(!debug.contains("the-value"), "{debug}");
}

// @lat: [[tests#vercel-runtime-cache#Futures are Send and 'static]]
#[tokio::test]
async fn futures_are_send_and_static() {
    let service = Service::start(|_| fresh("7")).await;
    let cache = service.client();
    let get = cache.get::<u32>("key").into_future();
    let set = cache.set("key", 7).into_future();
    drop(cache);
    assert_eq!(tokio::spawn(get).await.unwrap().unwrap(), Some(7));
    tokio::spawn(set).await.unwrap().unwrap();
}
