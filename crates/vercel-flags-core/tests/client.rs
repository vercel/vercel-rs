//! The Flags client and its driver against a scripted local Flags API.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use vercel_core::{Context, RetryPolicy, Token};
use vercel_flags_core::{
    Datafile, Error, EvaluationError, FlagsClient, FlagsClientBuilder, Reason,
};

#[derive(Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

struct Reply {
    status: u16,
    body: String,
}

/// A datafile whose `flag` is paused on `value`.
fn datafile(version: u64, value: bool) -> String {
    json!({
        "projectId": "prj_test",
        "environment": "production",
        "configUpdatedAt": version,
        "revision": version,
        "definitions": {
            "flag": { "variants": [false, true], "environments": { "production": u8::from(value) } }
        }
    })
    .to_string()
}

fn ok(body: String) -> Reply {
    Reply { status: 200, body }
}

fn status(status: u16) -> Reply {
    Reply {
        status,
        body: r#"{"error":{"code":"nope","message":"no"}}"#.to_owned(),
    }
}

type Handler = dyn Fn(&Recorded, usize) -> Reply + Send + Sync;

/// A Flags API answering every request with `handler`'s reply, given the
/// request and how many came before it.
struct Api {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Api {
    async fn start(handler: impl Fn(&Recorded, usize) -> Reply + Send + Sync + 'static) -> Self {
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
                        let request = Recorded {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_owned(),
                            headers: parts.headers,
                            body: body.collect().await.unwrap().to_bytes(),
                        };
                        let reply = {
                            let mut recorded = recorded.lock().unwrap();
                            let reply = handler(&request, recorded.len());
                            recorded.push(request);
                            reply
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(reply.status)
                                .body(Full::new(Bytes::from(reply.body)))
                                .unwrap(),
                        )
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    /// The usage reports received so far, each with its events.
    fn reports(&self) -> Vec<(Recorded, Vec<Value>)> {
        let ingest = |request: &Recorded| request.path == "/v1/ingest";
        self.requests()
            .into_iter()
            .filter(ingest)
            .map(|request| {
                let events = serde_json::from_slice(&request.body).unwrap();
                (request, events)
            })
            .collect()
    }

    fn builder(&self, context: &Context) -> FlagsClientBuilder {
        FlagsClient::builder(context)
            .api_url(&self.url)
            .retry(RetryPolicy::none())
    }
}

/// Moves the client's clock forward without waiting. Time is paused only
/// for the jump, so requests to the local API run in real time.
async fn skip(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

/// Waits for the driver to do something, checking every few milliseconds.
async fn eventually<F, Fut>(mut reached: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..1000 {
        if reached().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the condition was never reached");
}

/// Past the second for which a fetch's answer stands.
const RECHECK: Duration = Duration::from_millis(1100);

fn context(vars: &[(&str, &str)]) -> Context {
    Context::builder()
        .env(vars.iter().copied().collect())
        .build()
        .unwrap()
}

fn sdk_key() -> Context {
    context(&[("FLAGS", "vf_server_key")])
}

fn request(context: &Context, headers: &[(&'static str, &str)]) -> Context {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(*name, value.parse().unwrap());
    }
    context.with_headers(&map)
}

// @lat: [[tests#vercel-flags-core#The driver loads the datafile with the SDK key]]
#[tokio::test]
async fn the_driver_loads_the_datafile_with_the_sdk_key() {
    let api = Api::start(|_, _| ok(datafile(1, true))).await;
    let ctx = context(&[
        ("FLAGS", "flags:edgeConfigId=ecfg_1&sdkKey=vf_server_key"),
        ("VERCEL_ENV", "preview"),
    ]);
    let (flags, driver) = api.builder(&ctx).project("prj_other").build().unwrap();
    let driver = tokio::spawn(driver);

    flags.ready().await.unwrap();
    let on = flags
        .evaluate("flag", false)
        .entities(&json!({ "user": { "id": "u1" } }))
        .await;
    assert_eq!((*on.value(), on.reason()), (true, Reason::Paused));
    // Later reads do no I/O.
    let snapshot = flags.snapshot().await;
    assert!(*snapshot.evaluate("flag", false, &json!({})).value());
    assert_eq!(snapshot.datafile().unwrap().revision(), Some(1));

    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    let fetch = &requests[0];
    assert_eq!(
        (fetch.method.as_str(), fetch.path.as_str()),
        ("GET", "/v1/datafile")
    );
    assert_eq!(fetch.headers["authorization"], "Bearer vf_server_key");
    assert_eq!(fetch.headers["x-vercel-env"], "preview");
    assert_eq!(fetch.headers["x-vercel-flags-project-id"], "prj_other");
    let agent = fetch.headers["user-agent"].to_str().unwrap();
    assert!(agent.starts_with("vercel-flags/"), "{agent}");

    // Shutting down ends the driver; flags keep their last definitions.
    flags.shutdown().await;
    driver.await.unwrap();
    assert!(*flags.evaluate("flag", false).await.value());
}

// @lat: [[tests#vercel-flags-core#A request's OIDC token authenticates the driver]]
#[tokio::test]
async fn a_requests_oidc_token_authenticates_the_driver() {
    let api = Api::start(|_, _| ok(datafile(1, true))).await;
    // As on Vercel: no token until a request brings one.
    let ctx = context(&[("VERCEL", "1")]);
    let (flags, driver) = api.builder(&ctx).build().unwrap();
    tokio::spawn(driver);

    let err = flags.ready().await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
    assert!(api.requests().is_empty());
    // Without a token, a read serves the default once the driver has tried.
    let off = flags.evaluate("flag", false).await;
    assert!(matches!(off.error(), Some(EvaluationError::Unavailable(_))));

    skip(RECHECK).await;
    let flags = flags.with_context(&request(&ctx, &[("x-vercel-oidc-token", "oidc-token")]));
    assert!(*flags.evaluate("flag", false).await.value());
    assert_eq!(
        api.requests()[0].headers["authorization"],
        "Bearer oidc-token"
    );
}

fn versions(flags: &FlagsClient, ctx: &Context, version: &str) -> FlagsClient {
    let header = format!("flags_prj_other=9; flags_prj_test={version}");
    flags.with_context(&request(
        ctx,
        &[("x-vercel-flags-config-versions", &header)],
    ))
}

// @lat: [[tests#vercel-flags-core#A token provider supplies the credential]]
#[tokio::test]
async fn a_token_provider_supplies_the_credential() {
    let api = Api::start(|_, _| ok(datafile(1, true))).await;
    // Set on the builder, it is used instead of `FLAGS`.
    let provider = vercel_core::token::from_fn(|| async { Ok(Token::new("minted")) });
    let (flags, driver) = api
        .builder(&sdk_key())
        .token_provider(provider)
        .build()
        .unwrap();
    tokio::spawn(driver);
    assert!(*flags.evaluate("flag", false).await.value());
    assert_eq!(api.requests()[0].headers["authorization"], "Bearer minted");
}

// @lat: [[tests#vercel-flags-core#Version headers refresh the definitions]]
#[tokio::test]
async fn version_headers_refresh_the_definitions() {
    // The server moves to version 2 after the first fetch.
    let script = |_: &Recorded, before| ok(datafile(if before == 0 { 1 } else { 2 }, before > 0));
    let api = Api::start(script).await;
    let ctx = sdk_key();
    let (flags, driver) = api
        .builder(&ctx)
        .poll_interval(Duration::from_secs(5))
        .build()
        .unwrap();
    tokio::spawn(driver);
    let revision = |version: &'static str| {
        let flags = versions(&flags, &ctx, version);
        async move { flags.snapshot().await.datafile().unwrap().revision() }
    };

    // A request at the cached version is served without a fetch, and with
    // version headers in use the driver stops polling.
    assert_eq!(revision("1").await, Some(1));
    skip(Duration::from_secs(6)).await;

    // Definitions current a moment ago are served while the driver fetches
    // the newer version a request expects.
    assert_eq!(revision("1").await, Some(1));
    assert_eq!(revision("2").await, Some(1));
    eventually(|| async { revision("2").await == Some(2) }).await;
    // One fetch at startup and one for the newer version: no polls.
    assert_eq!(api.requests().len(), 2);

    // An older request does not move definitions back.
    assert_eq!(revision("1").await, Some(2));
    assert_eq!(api.requests().len(), 2);

    // Outside the window, the read waits for the fetch.
    let api = Api::start(script).await;
    let (flags, driver) = api
        .builder(&ctx)
        .stale_while_revalidate(Duration::ZERO)
        .build()
        .unwrap();
    tokio::spawn(driver);
    flags.ready().await.unwrap();
    skip(RECHECK).await;
    let newer = versions(&flags, &ctx, "2").snapshot().await;
    assert_eq!(newer.datafile().unwrap().revision(), Some(2));
    assert!(*newer.evaluate("flag", false, &json!({})).value());
}

// @lat: [[tests#vercel-flags-core#The driver polls without version headers]]
#[tokio::test]
async fn the_driver_polls_without_version_headers() {
    let api = Api::start(|_, before| ok(datafile(before as u64 + 1, before > 0))).await;
    let (flags, driver) = api
        .builder(&sdk_key())
        .poll_interval(Duration::from_secs(30))
        .build()
        .unwrap();
    tokio::spawn(driver);

    assert!(!*flags.evaluate("flag", true).await.value());
    skip(Duration::from_secs(31)).await;
    eventually(|| async { *flags.evaluate("flag", false).await.value() }).await;
    assert_eq!(api.requests().len(), 2);
}

// @lat: [[tests#vercel-flags-core#Failed fetches serve defaults or the last definitions]]
#[tokio::test]
async fn failed_fetches_serve_defaults_or_the_last_definitions() {
    // 503 is retried; 401 is not.
    let api = Api::start(|_, before| match before {
        0 => status(503),
        1 => ok(datafile(1, true)),
        _ => status(401),
    })
    .await;
    let retry =
        RetryPolicy::new(2).with_backoff(Duration::from_millis(1), Duration::from_millis(5));
    let (flags, driver) = api
        .builder(&sdk_key())
        .retry(retry)
        .poll_interval(Duration::from_secs(30))
        .build()
        .unwrap();
    tokio::spawn(driver);
    flags.ready().await.unwrap();
    assert_eq!(api.requests().len(), 2);

    // The next poll is refused: the definitions already loaded keep serving.
    skip(Duration::from_secs(31)).await;
    eventually(|| async { api.requests().len() == 3 }).await;
    assert!(*flags.evaluate("flag", false).await.value());
    flags.ready().await.unwrap();

    // With nothing loaded, the failure is reported and defaults are served.
    let api = Api::start(|_, _| status(401)).await;
    let (flags, driver) = api.builder(&sdk_key()).build().unwrap();
    tokio::spawn(driver);
    let err = flags.ready().await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    assert!(err.is_unauthorized());
    assert_eq!(api.requests().len(), 1, "401 is not retried");
    let off = flags.evaluate("flag", 7).await;
    assert_eq!((*off.value(), off.reason()), (7, Reason::Error));
    assert!(matches!(off.error(), Some(EvaluationError::Unavailable(_))));
}

// @lat: [[tests#vercel-flags-core#Without a driver flags serve defaults]]
#[tokio::test]
async fn without_a_driver_flags_serve_defaults() {
    let api = Api::start(|_, _| ok(datafile(1, true))).await;

    // A dropped driver is noticed at once.
    let (flags, driver) = api.builder(&sdk_key()).build().unwrap();
    drop(driver);
    let off = flags.evaluate("flag", false).await;
    assert!(matches!(off.error(), Some(EvaluationError::Unavailable(_))));
    assert!(matches!(flags.ready().await, Err(Error::DriverNotRunning)));
    flags.shutdown().await;

    // One that is kept but never polled, after the client's timeout. Nothing
    // here touches the network, so the paused clock runs the timeouts out.
    let (flags, _unpolled) = api.builder(&sdk_key()).build().unwrap();
    tokio::time::pause();
    let off = flags.evaluate("flag", false).await;
    assert!(matches!(off.error(), Some(EvaluationError::Unavailable(_))));
    assert!(matches!(flags.ready().await, Err(Error::DriverNotRunning)));
    flags.shutdown().await;
    tokio::time::resume();
    assert!(api.requests().is_empty());

    // A provided datafile is served with or without one.
    let provided = Datafile::from_json(datafile(1, true).as_bytes()).unwrap();
    let (flags, driver) = api.builder(&sdk_key()).datafile(provided).build().unwrap();
    drop(driver);
    assert!(*flags.evaluate("flag", false).await.value());
}

// @lat: [[tests#vercel-flags-core#Client futures are Send and 'static]]
#[tokio::test]
async fn client_futures_are_send_and_static() {
    let api = Api::start(|_, _| ok(datafile(1, true))).await;
    let (flags, driver) = api.builder(&sdk_key()).build().unwrap();
    tokio::spawn(driver);
    let evaluate = flags.evaluate("flag", false).send();
    let snapshot = flags.snapshot();
    let ready = flags.ready();
    drop(flags);
    assert!(*tokio::spawn(evaluate).await.unwrap().value());
    assert!(tokio::spawn(snapshot).await.unwrap().datafile().is_some());
    tokio::spawn(ready).await.unwrap().unwrap();
}

/// Serves the datafile and accepts usage reports.
fn serving(request: &Recorded, _before: usize) -> Reply {
    match request.path.as_str() {
        "/v1/datafile" => ok(datafile(1, true)),
        _ => ok(String::new()),
    }
}

fn events<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    let of_kind = |event: &&Value| event["type"] == kind;
    events.iter().filter(of_kind).collect()
}

// @lat: [[tests#vercel-flags-core#The driver reports config reads and evaluations]]
#[tokio::test]
async fn the_driver_reports_config_reads_and_evaluations() {
    let api = Api::start(serving).await;
    let ctx = context(&[
        ("FLAGS", "vf_server_key"),
        ("VERCEL_OIDC_TOKEN", "deployment-token"),
        ("VERCEL_ENV", "production"),
        ("VERCEL_DEPLOYMENT_ID", "dpl_1"),
        ("VERCEL_REGION", "iad1"),
    ]);
    let (flags, driver) = api.builder(&ctx).client_name("shop").build().unwrap();
    let driver = tokio::spawn(driver);
    let incoming = |id: &str| {
        let headers = [("x-vercel-id", id), ("host", "shop.test")];
        flags.with_context(&request(&ctx, &headers))
    };

    // Two requests; the first reads its flags three times.
    let first = incoming("req-1");
    for _ in 0..3 {
        assert!(*first.evaluate("flag", false).await.value());
    }
    assert!(!*incoming("req-2").evaluate("missing", false).await.value());
    // Outside a request, evaluations are counted but nothing is billed.
    assert!(*flags.evaluate("flag", false).await.value());
    assert!(api.reports().is_empty());

    flags.flush().await;
    let reports = api.reports();
    assert_eq!(reports.len(), 1);
    let (report, sent) = &reports[0];
    assert_eq!(report.method, "POST");
    assert_eq!(report.headers["authorization"], "Bearer vf_server_key");
    assert_eq!(report.headers["content-type"], "application/json");
    assert_eq!(
        report.headers["x-vercel-flags-flush-reason"],
        "idle_timeout"
    );
    assert_eq!(report.headers["x-vercel-env"], "production");
    // With an SDK key, the deployment's own token says who evaluated.
    assert_eq!(
        report.headers["x-vercel-flags-oidc-token"],
        "deployment-token"
    );

    // One config read per request, however many flags it read.
    let reads = events(sent, "FLAGS_CONFIG_READ");
    assert_eq!(reads.len(), 2);
    let read = &reads[0]["payload"];
    assert_eq!(read["vercelRequestId"], "req-1");
    assert_eq!(read["invocationHost"], "shop.test");
    assert_eq!(read["deploymentId"], "dpl_1");
    assert_eq!(read["region"], "iad1");
    assert_eq!(read["environment"], "production");
    assert_eq!(read["configOrigin"], "in-memory");
    assert_eq!(read["cacheStatus"], "MISS");
    assert_eq!(read["cacheIsBlocking"], true);
    assert_eq!(read["cacheIsFirstRead"], true);
    assert_eq!(read["mode"], "poll");
    assert_eq!(read["revision"], "1");
    let later = &reads[1]["payload"];
    assert_eq!(later["cacheStatus"], "HIT");
    assert!(later.get("cacheIsFirstRead").is_none());

    // Evaluations are counted per flag, variant and reason.
    let counts = events(sent, "FLAG_EVALUATION");
    assert_eq!(counts.len(), 2);
    let count = |key: &str| {
        let named = |event: &&&Value| event["payload"]["flagKey"] == key;
        counts.iter().find(named).unwrap()["payload"].clone()
    };
    assert_eq!(count("flag")["evaluationCount"], 4);
    assert_eq!(count("flag")["reason"], "paused");
    assert_eq!(count("flag")["clientName"], "shop");
    assert_eq!(count("missing")["evaluationCount"], 1);
    assert_eq!(count("missing")["reason"], "error");

    // Nothing new: nothing sent. Shutting down sends what is pending.
    flags.flush().await;
    assert_eq!(api.reports().len(), 1);
    assert!(*flags.evaluate("flag", false).await.value());
    flags.shutdown().await;
    driver.await.unwrap();
    let reports = api.reports();
    assert_eq!(reports.len(), 2);
    assert_eq!(
        reports[1].0.headers["x-vercel-flags-flush-reason"],
        "shutdown"
    );
}

// @lat: [[tests#vercel-flags-core#Usage is flushed on a schedule]]
#[tokio::test]
async fn usage_is_flushed_on_a_schedule() {
    let api = Api::start(serving).await;
    let (flags, driver) = api.builder(&sdk_key()).build().unwrap();
    tokio::spawn(driver);
    let reason = |report: usize| {
        let reports = api.reports();
        reports[report].0.headers["x-vercel-flags-flush-reason"].clone()
    };

    // Five seconds after the batch's last event.
    assert!(*flags.evaluate("flag", false).await.value());
    skip(Duration::from_secs(4)).await;
    assert!(*flags.evaluate("flag", false).await.value());
    skip(Duration::from_secs(4)).await;
    assert!(
        api.reports().is_empty(),
        "the second event moved the deadline"
    );
    skip(Duration::from_secs(2)).await;
    eventually(|| async { api.reports().len() == 1 }).await;
    assert_eq!(reason(0), "idle_timeout");
    assert_eq!(api.reports()[0].1[0]["payload"]["evaluationCount"], 2);

    // A minute after its first, however busy.
    for _ in 0..16 {
        assert!(*flags.evaluate("flag", false).await.value());
        skip(Duration::from_secs(4)).await;
    }
    eventually(|| async { api.reports().len() == 2 }).await;
    assert_eq!(reason(1), "max_timeout");
}

// @lat: [[tests#vercel-flags-core#Reporting never affects evaluations]]
#[tokio::test]
async fn reporting_never_affects_evaluations() {
    // Usage reports are refused.
    let api = Api::start(|request, _| match request.path.as_str() {
        "/v1/datafile" => ok(datafile(1, true)),
        _ => status(500),
    })
    .await;
    let ctx = sdk_key();
    let (flags, driver) = api.builder(&ctx).evaluation_metrics(false).build().unwrap();
    tokio::spawn(driver);
    let incoming = flags.with_context(&request(&ctx, &[("x-vercel-id", "req-1")]));
    assert!(*incoming.evaluate("flag", false).await.value());
    flags.flush().await;

    // With evaluation metrics off, only the config read was sent.
    let reports = api.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(events(&reports[0].1, "FLAGS_CONFIG_READ").len(), 1);
    assert!(events(&reports[0].1, "FLAG_EVALUATION").is_empty());

    // The refused batch is dropped, not sent again, and flags still evaluate.
    assert!(*flags.evaluate("flag", false).await.value());
    flags.flush().await;
    assert_eq!(api.reports().len(), 1);

    // Without a driver, flushing returns.
    let (flags, driver) = api.builder(&ctx).build().unwrap();
    drop(driver);
    flags.flush().await;
}
