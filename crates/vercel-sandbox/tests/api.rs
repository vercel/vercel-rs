//! The Sandbox client against a scripted local Sandbox API.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::IntoFuture;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::TryStreamExt;
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vercel_core::credentials::ProjectCredentials;
use vercel_core::{Context, RetryPolicy};
use vercel_drives::{Drive, DriveMount, MountMode};
use vercel_sandbox::network_policy::{
    CustomNetworkPolicy, CustomNetworkPolicyInfo, Matcher, NetworkRule, ProxyResponse, RequestMatch,
};
use vercel_sandbox::snapshots::{SnapshotCreationMethod, SnapshotRetention, SnapshotStatus};
use vercel_sandbox::{
    Error, ExitStatus, GitSource, NetworkPolicy, NetworkPolicyInfo, Region, SandboxClient, Signal,
    SortBy, SortOrder, Source, Status, Stdio, StopReason,
};

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    /// The path as sent, still percent-encoded.
    path: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Value,
    raw: Bytes,
}

struct Reply {
    status: u16,
    /// `content-type` defaults to JSON.
    headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
    /// Breaks the connection this long after sending `body`, without
    /// ending it.
    cut: Option<Duration>,
    /// Awaited before the reply is sent.
    wait: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Reply {
    /// Holds the reply back until `wait` completes, without blocking the
    /// runtime as a sleeping handler would.
    fn after(mut self, wait: impl Future<Output = ()> + Send + 'static) -> Self {
        self.wait = Some(Box::pin(wait));
        self
    }
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string().into_bytes(),
        cut: None,
        wait: None,
    }
}

const COMMAND_STREAM: &str = "application/vnd.vercel.sandbox.command-stream+cbor-seq";

/// A `200` command stream of CBOR items.
fn stream(items: &[Vec<u8>]) -> Reply {
    Reply {
        status: 200,
        headers: vec![("content-type", COMMAND_STREAM)],
        body: items.concat(),
        cut: None,
        wait: None,
    }
}

impl Reply {
    fn cut(self) -> Self {
        self.cut_after(Duration::from_millis(50))
    }

    fn cut_after(mut self, after: Duration) -> Self {
        self.cut = Some(after);
        self
    }
}

type ReplyBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

fn reply_body(reply: Reply) -> ReplyBody {
    let data = Bytes::from(reply.body);
    let Some(after) = reply.cut else {
        return Full::new(data).map_err(|never| match never {}).boxed();
    };
    use futures_util::StreamExt;
    // The error waits, so the head and data are sent before the cut.
    let frames = futures_util::stream::once(async { Ok(hyper::body::Frame::data(data)) }).chain(
        futures_util::stream::once(async move {
            tokio::time::sleep(after).await;
            Err(std::io::Error::other("cut short"))
        }),
    );
    BodyExt::boxed(http_body_util::StreamBody::new(frames))
}

type Handler = dyn Fn(&Recorded, usize) -> Reply + Send + Sync;

/// A Sandbox API answering request `n` (0-based) with `handler`'s reply.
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
                        // A client may cut its body off on purpose.
                        let body = match body.collect().await {
                            Ok(body) => body.to_bytes(),
                            Err(_) => Bytes::new(),
                        };
                        let query = parts
                            .uri
                            .query()
                            .map(|q| {
                                reqwest::Url::parse(&format!("http://x/?{q}"))
                                    .unwrap()
                                    .query_pairs()
                                    .into_owned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        let request = Recorded {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_owned(),
                            query,
                            headers: parts.headers,
                            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                            raw: body,
                        };
                        let n = {
                            let mut recorded = recorded.lock().unwrap();
                            recorded.push(request.clone());
                            recorded.len() - 1
                        };
                        let mut reply = handler(&request, n);
                        if let Some(wait) = reply.wait.take() {
                            wait.await;
                        }
                        let mut response = Response::builder().status(reply.status);
                        if !reply
                            .headers
                            .iter()
                            .any(|(name, _)| *name == "content-type")
                        {
                            response = response.header("content-type", "application/json");
                        }
                        for (name, value) in std::mem::take(&mut reply.headers) {
                            response = response.header(name, value);
                        }
                        let response = response.body(reply_body(reply)).unwrap();
                        Ok::<_, Infallible>(response)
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

    fn last(&self) -> Recorded {
        self.requests().pop().unwrap()
    }
}

const TEAM: [(&str, &str); 1] = [("teamId", "team_123")];
const SCOPE: [(&str, &str); 2] = [("teamId", "team_123"), ("projectId", "prj_123")];

fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn session_json(id: &str, status: &str) -> Value {
    json!({
        "id": id,
        "sourceSandboxName": "preview",
        "projectId": "prj_123",
        "status": status,
        "cwd": "/vercel/sandbox",
        "region": "iad1",
        "memory": 4096,
        "vcpus": 2,
        "timeout": 300_000,
        "requestedAt": 1,
        "startedAt": 2,
        "futureField": true,
    })
}

/// A full sandbox response: the sandbox, its session and its routes.
fn sandbox_json(session: &str, status: &str) -> Value {
    json!({
        "sandbox": {
            "name": "preview",
            "currentSessionId": session,
            "image": "node:24",
            "persistent": true,
            "projectId": "prj_123",
            "failoverRegions": ["sfo1"],
            "expiryNotificationLeadTime": 60_000,
            "createdAt": 1,
            "updatedAt": 2,
            "tags": { "env": "preview" },
            "mounts": { "/data": { "drive": "cache" }, "/src": { "drive": "source", "mode": "snapshot" } },
            "futureField": true,
        },
        "session": session_json(session, status),
        "routes": [{ "url": "https://sb-1.vercel.run", "port": 3000, "subdomain": "sb-1" }],
    })
}

fn error_json(code: &str) -> Value {
    json!({ "error": { "code": code, "message": "nope" } })
}

fn context(vars: &[(&str, &str)]) -> Context {
    Context::builder()
        .env(vars.iter().copied().collect())
        .build()
        .unwrap()
}

/// Retries without waiting, so retry tests stay fast.
fn fast_retry() -> RetryPolicy {
    RetryPolicy::new(2).with_backoff(Duration::from_millis(1), Duration::from_millis(1))
}

fn builder(api: &Api, ctx: &Context) -> vercel_sandbox::SandboxClientBuilder {
    SandboxClient::builder(ctx)
        .api_url(&api.url)
        .credentials(ProjectCredentials::new("token", "team_123", "prj_123"))
        .retry(fast_retry())
}

fn client(api: &Api) -> SandboxClient {
    builder(api, &context(&[])).build().unwrap()
}

/// How long a reply is held back when a test needs requests to overlap.
const DELAY: Duration = Duration::from_millis(100);

fn is_invalid(err: &Error) -> bool {
    matches!(err, Error::InvalidInput(_))
}

// @lat: [[tests#vercel-sandbox#Get decodes the sandbox, its session and routes]]
#[tokio::test]
async fn get_decodes_the_sandbox_its_session_and_routes() {
    let api = Api::start(|request, _| match request.path.as_str() {
        "/v2/sandboxes/preview" => reply(200, sandbox_json("sbx_1", "running")),
        "/v2/sandboxes/moved" => {
            let mut moved = sandbox_json("sbx_1", "stopped");
            moved["sandbox"]["currentSessionId"] = json!("sbx_2");
            moved["sandbox"]["status"] = json!("pending");
            reply(200, moved)
        }
        _ => reply(404, error_json("not_found")),
    })
    .await;
    let sandboxes = client(&api);

    let sandbox = sandboxes.get("preview").await.unwrap();
    let get = api.last();
    assert_eq!((get.method.as_str(), &get.body), ("GET", &Value::Null));
    assert_eq!(
        get.query,
        query(&[
            ("teamId", "team_123"),
            ("projectId", "prj_123"),
            ("resume", "false")
        ])
    );
    assert_eq!(get.headers["authorization"], "Bearer token");
    let agent = get.headers["user-agent"].to_str().unwrap();
    assert!(agent.starts_with("vercel-sandbox/"), "{agent}");

    let info = sandbox.info();
    assert_eq!(
        (sandbox.name(), sandbox.project_id()),
        ("preview", "prj_123")
    );
    assert_eq!(info.current_session_id, "sbx_1");
    assert_eq!(info.image.as_deref(), Some("node:24"));
    assert_eq!(info.persistent, Some(true));
    assert_eq!(info.failover_regions, ["sfo1"]);
    assert_eq!(
        info.expiry_notification_lead_time,
        Some(Duration::from_secs(60))
    );
    assert_eq!(info.created_at, Some(UNIX_EPOCH + Duration::from_millis(1)));
    assert_eq!(info.tags["env"], "preview");
    assert_eq!(info.mounts["/data"].mode, MountMode::ReadWrite);
    assert_eq!(info.mounts["/src"].mode, MountMode::Snapshot);
    assert_eq!(info.url(3000), Some("https://sb-1.vercel.run"));
    assert_eq!(info.url(8080), None);
    // What the sandbox does not say comes from its session.
    assert_eq!(info.status, Some(Status::Running));
    assert_eq!(info.cwd.as_deref(), Some("/vercel/sandbox"));
    assert_eq!(info.region.as_deref(), Some("iad1"));
    assert_eq!((info.vcpus, info.memory), (Some(2), Some(4096)));
    assert_eq!(info.execution_time_limit, Some(Duration::from_secs(300)));
    let session = sandbox.current_session().unwrap();
    assert_eq!(session.id(), "sbx_1");
    assert_eq!(session.info().sandbox_name.as_deref(), Some("preview"));
    assert_eq!(
        session.info().started_at,
        Some(UNIX_EPOCH + Duration::from_millis(2))
    );

    // A session other than the current one says nothing about the sandbox.
    let moved = sandboxes.get("moved").await.unwrap().info();
    assert_eq!(moved.status, Some(Status::Pending));
    assert!(moved.session.is_none());

    // Names are one percent-encoded segment; a missing sandbox is a 404.
    let err = sandboxes.get("a/b?c").await.unwrap_err();
    assert_eq!(api.last().path, "/v2/sandboxes/a%2Fb%3Fc");
    assert!(matches!(err, Error::Api(_)), "{err}");
    assert!(err.is_not_found());
    assert_eq!(err.code(), Some("not_found"));
    assert_eq!(err.api_error().unwrap().message, "nope");
}

// @lat: [[tests#vercel-sandbox#Create sends the sandbox wire format]]
#[tokio::test]
async fn create_sends_the_sandbox_wire_format() {
    let api = Api::start(|_, n| match n {
        0 => reply(200, sandbox_json("sbx_1", "pending")),
        _ => reply(200, sandbox_json("sbx_1", "running")),
    })
    .await;
    let sandboxes = client(&api);

    let sandbox = sandboxes
        .create()
        .name("preview")
        .image("node:24")
        .source(
            GitSource::new("https://github.com/vercel/next.js")
                .revision("canary")
                .depth(1)
                .credentials("user", "secret"),
        )
        .port(3000)
        .port(8080)
        .execution_time_limit(Duration::from_secs(600))
        .vcpus(4)
        .memory(8192)
        .persistent(true)
        .npm_credentials()
        .ai_gateway_credentials()
        .network_id("net_1")
        .env("NODE_ENV", "production")
        .tag("env", "preview")
        .mount("/data", "cache")
        .mount(
            "/src/",
            DriveMount::new("source").with_mode(MountMode::Snapshot),
        )
        .region("iad1")
        .failover_regions(["sfo1"])
        .expiry_notification_lead_time(Duration::from_secs(60))
        .await
        .unwrap();

    let requests = api.requests();
    let create = &requests[0];
    assert_eq!(
        (create.method.as_str(), create.path.as_str()),
        ("POST", "/v3/sandboxes")
    );
    assert_eq!(create.query, query(&TEAM));
    assert_eq!(create.headers["authorization"], "Bearer token");
    assert_eq!(create.headers["content-type"], "application/json");
    let agent = create.headers["user-agent"].to_str().unwrap();
    assert!(agent.starts_with("vercel-sandbox/"), "{agent}");
    assert_eq!(
        create.body,
        json!({
            "projectId": "prj_123",
            "name": "preview",
            "image": "node:24",
            "source": {
                "type": "git",
                "url": "https://github.com/vercel/next.js",
                "revision": "canary",
                "depth": 1,
                "username": "user",
                "password": "secret",
            },
            "ports": [3000, 8080],
            "timeout": 600_000,
            "resources": { "vcpus": 4, "memory": 8192 },
            "persistent": true,
            "credentials": { "npm": true, "aiGateway": true },
            "networkId": "net_1",
            "env": { "NODE_ENV": "production" },
            "tags": { "env": "preview" },
            "mounts": {
                "/data": { "drive": "cache", "mode": "read-write" },
                "/src": { "drive": "source", "mode": "snapshot" },
            },
            "region": "iad1",
            "failoverRegions": ["sfo1"],
            "expiryNotificationLeadTime": 60_000,
        })
    );

    // The sandbox was pending, so it was fetched again until running.
    let poll = &requests[1];
    assert_eq!(
        (poll.method.as_str(), poll.path.as_str()),
        ("GET", "/v2/sandboxes/preview")
    );
    assert_eq!(
        poll.query,
        query(&[
            ("teamId", "team_123"),
            ("projectId", "prj_123"),
            ("resume", "false")
        ])
    );
    assert_eq!(requests.len(), 2);

    // The sandbox that came back running is the one returned.
    assert_eq!(sandbox.name(), "preview");
    assert_eq!(sandbox.info().status, Some(Status::Running));
    assert_eq!(sandbox.current_session().unwrap().id(), "sbx_1");

    // Secrets stay out of `Debug`.
    let request = sandboxes
        .create()
        .env("TOKEN", "hunter2")
        .source(GitSource::new("https://x").credentials("user", "secret"));
    let debug = format!("{request:?}");
    assert!(debug.contains("TOKEN") && !debug.contains("hunter2") && !debug.contains("secret"));
}

// @lat: [[tests#vercel-sandbox#Creation fails unless the sandbox runs]]
#[tokio::test]
async fn creation_fails_unless_the_sandbox_runs() {
    let api = Api::start(|_, n| match n {
        0 => reply(200, sandbox_json("sbx_1", "pending")),
        1 => reply(200, sandbox_json("sbx_1", "failed")),
        2 => reply(200, sandbox_json("sbx_1", "booting")),
        _ => reply(200, json!({ "session": session_json("sbx_1", "running") })),
    })
    .await;
    let sandboxes = client(&api);

    let err = sandboxes.create().await.unwrap_err();
    assert!(
        matches!(&err, Error::NotRunning { name, status: Status::Failed } if name == "preview"),
        "{err}"
    );
    // A status the SDK does not know, and a response without a sandbox.
    let err = sandboxes.fork("base").await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
    let err = sandboxes.create().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
    assert_eq!(api.requests().len(), 4);
}

// @lat: [[tests#vercel-sandbox#Get or create recreates a sandbox with a lost snapshot]]
#[tokio::test]
async fn get_or_create_recreates_a_sandbox_with_a_lost_snapshot() {
    // Found: returned as is, resumed by default.
    let api = Api::start(|_, _| reply(200, sandbox_json("sbx_1", "running"))).await;
    let found = client(&api)
        .get_or_create("preview")
        .image("node:24")
        .await
        .unwrap();
    assert!(!found.created);
    assert_eq!(
        api.last().query,
        query(&[
            ("teamId", "team_123"),
            ("projectId", "prj_123"),
            ("resume", "true")
        ])
    );
    client(&api)
        .get_or_create("preview")
        .resume(false)
        .await
        .unwrap();
    assert_eq!(
        api.last().query[2],
        ("resume".to_owned(), "false".to_owned())
    );

    // Missing: created with the options.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(404, error_json("not_found")),
        _ => reply(200, sandbox_json("sbx_1", "running")),
    })
    .await;
    let made = client(&api)
        .get_or_create("preview")
        .image("node:24")
        .await
        .unwrap();
    assert!(made.created);
    let create = api.last();
    assert_eq!(
        (create.method.as_str(), create.path.as_str()),
        ("POST", "/v3/sandboxes")
    );
    assert_eq!(
        create.body,
        json!({ "projectId": "prj_123", "name": "preview", "image": "node:24" })
    );

    // Its snapshot is gone: deleted (a 404 there is fine), then created.
    for delete_status in [200, 404] {
        let api = Api::start(move |request, _| match request.method.as_str() {
            "GET" => reply(410, error_json("snapshot_not_found")),
            "DELETE" => reply(delete_status, sandbox_json("sbx_0", "stopped")),
            _ => reply(200, sandbox_json("sbx_1", "running")),
        })
        .await;
        let made = client(&api).get_or_create("preview").await.unwrap();
        assert!(made.created);
        let requests = api.requests();
        let methods: Vec<_> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(methods, ["GET", "DELETE", "POST"]);
        assert_eq!(requests[1].path, "/v2/sandboxes/preview");
        assert_eq!(requests[1].query, query(&SCOPE));
    }

    // Invalid options fail before the stale sandbox is deleted; any other
    // error is returned as is.
    let api = Api::start(|_, _| reply(410, error_json("snapshot_not_found"))).await;
    let err = client(&api)
        .get_or_create("preview")
        .mount("data", "cache")
        .await
        .unwrap_err();
    assert!(is_invalid(&err), "{err}");
    assert_eq!(api.requests().len(), 1);
    let api = Api::start(|_, _| reply(410, error_json("sandbox_stopped"))).await;
    let err = client(&api).get_or_create("preview").await.unwrap_err();
    assert_eq!(err.code(), Some("sandbox_stopped"));
    assert_eq!(api.requests().len(), 1);
}

// @lat: [[tests#vercel-sandbox#Forks never inherit mounts]]
#[tokio::test]
async fn forks_never_inherit_mounts() {
    let api = Api::start(|_, _| reply(200, sandbox_json("sbx_2", "running"))).await;
    let sandboxes = client(&api);

    sandboxes.fork("base/1").await.unwrap();
    let fork = api.last();
    assert_eq!(
        (fork.method.as_str(), fork.path.as_str()),
        ("POST", "/v2/sandboxes/base%2F1/fork")
    );
    assert_eq!(fork.query, query(&SCOPE));
    assert_eq!(fork.body, json!({ "mounts": {} }));

    sandboxes
        .fork("base")
        .name("copy")
        .image("node:22")
        .mount("/data", "cache")
        .vcpus(2)
        .await
        .unwrap();
    assert_eq!(
        api.last().body,
        json!({
            "name": "copy",
            "image": "node:22",
            "resources": { "vcpus": 2 },
            "mounts": { "/data": { "drive": "cache", "mode": "read-write" } },
        })
    );
}

fn drive(name: &str, project: &str, region: &str) -> Drive {
    Drive::new(
        "drive_1",
        name,
        project,
        region,
        1 << 30,
        UNIX_EPOCH,
        UNIX_EPOCH,
    )
}

// @lat: [[tests#vercel-sandbox#Mounts are checked before sending]]
#[tokio::test]
async fn mounts_are_checked_before_sending() {
    let api = Api::start(|_, _| reply(200, sandbox_json("sbx_1", "running"))).await;
    let sandboxes = client(&api);
    let create = || sandboxes.create();

    let rejected = [
        create().mount("data", "a"),
        create().mount("/", "a"),
        create().mount("/a/../b", "a"),
        create().mount("/run/cell", "a"),
        create().mount("/a", "a").mount("/a/b", "b"),
        create().mount("/a", "a").mount("/a/", "b"),
        create().mount("/a", "a").mount("/b", "a"),
        create()
            .mount("/a", "a")
            .mount("/b", "b")
            .mount("/c", "c")
            .mount("/d", "d")
            .mount("/e", "e"),
        create().mount("/a", drive("a", "prj_other", "iad1")),
        create()
            .mount("/a", drive("a", "prj_123", "iad1"))
            .mount("/b", drive("b", "prj_123", "sfo1")),
        create()
            .mount("/a", drive("a", "prj_123", "iad1"))
            .region("sfo1"),
        create().failover_regions(["sfo1", "sfo1"]),
    ];
    for request in rejected {
        let debug = format!("{request:?}");
        let err = request.await.unwrap_err();
        assert!(is_invalid(&err), "{debug}: {err}");
    }
    assert!(api.requests().is_empty());

    // Sibling paths that share a prefix do not overlap; an empty set of
    // mounts is left out of a new sandbox.
    create()
        .mount("/data", drive("a", "prj_123", "iad1").snapshot())
        .mount("/database", "b")
        .region("iad1")
        .await
        .unwrap();
    assert_eq!(
        api.last().body["mounts"],
        json!({
            "/data": { "drive": "a", "mode": "snapshot" },
            "/database": { "drive": "b", "mode": "read-write" },
        })
    );
    create().await.unwrap();
    assert_eq!(api.last().body, json!({ "projectId": "prj_123" }));
}

// @lat: [[tests#vercel-sandbox#Regions are sent only when requested]]
#[tokio::test]
async fn regions_are_sent_only_when_requested() {
    let api = Api::start(|_, _| reply(200, sandbox_json("sbx_1", "running"))).await;
    let on_vercel = context(&[("VERCEL_REGION", "fra1")]);
    let region = |body: &Value| body.get("region").cloned();

    let plain = builder(&api, &on_vercel).build().unwrap();
    plain.create().await.unwrap();
    assert_eq!(region(&api.last().body), None);
    plain.create().region(Region::Current).await.unwrap();
    assert_eq!(region(&api.last().body), Some(json!("fra1")));

    let pinned = builder(&api, &on_vercel).region("sfo1").build().unwrap();
    pinned.create().await.unwrap();
    assert_eq!(region(&api.last().body), Some(json!("sfo1")));
    pinned.fork("base").region("iad1").await.unwrap();
    assert_eq!(region(&api.last().body), Some(json!("iad1")));

    // `Current` off Vercel sends nothing, even over a client default.
    let local = builder(&api, &context(&[])).region("sfo1").build().unwrap();
    local.create().region(Region::Current).await.unwrap();
    assert_eq!(region(&api.last().body), None);

    // The client's default is for new sandboxes, not updates.
    let sandbox = pinned.get("preview").await.unwrap();
    sandbox.update().vcpus(4).await.unwrap();
    assert_eq!(api.last().body, json!({ "resources": { "vcpus": 4 } }));
    sandbox.update().region("iad1").await.unwrap();
    assert_eq!(api.last().body, json!({ "region": "iad1" }));
}

fn sandboxes_page(names: &[&str], next: Option<&str>) -> Value {
    let sandboxes: Vec<Value> = names
        .iter()
        .map(|name| json!({ "name": name, "currentSessionId": "sbx_1", "status": "stopped" }))
        .collect();
    json!({ "sandboxes": sandboxes, "pagination": { "count": names.len(), "next": next } })
}

// @lat: [[tests#vercel-sandbox#Listings follow the cursor]]
#[tokio::test]
async fn listings_follow_the_cursor() {
    let api = Api::start(|request, _| {
        let cursor = request.query.iter().find(|(k, _)| k == "cursor");
        match cursor.map(|(_, v)| v.as_str()) {
            None => reply(200, sandboxes_page(&["a", "b"], Some("c1"))),
            Some("c1") => reply(200, sandboxes_page(&["c"], Some("c2"))),
            _ => reply(200, sandboxes_page(&[], Some("c3"))),
        }
    })
    .await;
    let sandboxes = client(&api);

    let all = sandboxes.list().limit(2).name_prefix("pre").sandboxes();
    assert!(api.requests().is_empty());
    let all: Vec<_> = all.try_collect().await.unwrap();
    let names: Vec<_> = all
        .iter()
        .map(|sandbox| sandbox.name().to_owned())
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
    // Listed sandboxes take the credentials' project.
    assert_eq!(all[0].project_id(), "prj_123");
    assert_eq!(all[0].info().status, Some(Status::Stopped));
    assert!(all[0].current_session().is_none());

    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].path, "/v2/sandboxes");
    assert_eq!(
        requests[1].query,
        query(&[
            ("teamId", "team_123"),
            ("project", "prj_123"),
            ("limit", "2"),
            ("cursor", "c1"),
            ("sortBy", "name"),
            ("sortOrder", "desc"),
            ("namePrefix", "pre"),
        ])
    );

    // A tag defaults to creation order; explicit orders are kept.
    sandboxes.list().tag("env", "preview").await.unwrap();
    assert_eq!(
        api.last().query[2..],
        query(&[
            ("sortBy", "createdAt"),
            ("sortOrder", "desc"),
            ("tags", "env:preview")
        ])
    );
    sandboxes
        .list()
        .sort(SortBy::StatusUpdatedAt, SortOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        api.last().query[2..],
        query(&[("sortBy", "statusUpdatedAt"), ("sortOrder", "asc")])
    );
    let before = api.requests().len();
    let rejected = [
        sandboxes.list().limit(0),
        sandboxes.list().limit(51),
        sandboxes
            .list()
            .name_prefix("p")
            .sort(SortBy::CreatedAt, SortOrder::Asc),
        sandboxes
            .list()
            .tag("k", "v")
            .sort(SortBy::CurrentSnapshotId, SortOrder::Asc),
    ];
    for request in rejected {
        assert!(is_invalid(&request.await.unwrap_err()));
    }
    assert_eq!(api.requests().len(), before);
}

// @lat: [[tests#vercel-sandbox#Sessions are listed and fetched by id]]
#[tokio::test]
async fn sessions_are_listed_and_fetched_by_id() {
    let api = Api::start(|request, _| {
        if request.path.ends_with("/sessions") {
            let next = request
                .query
                .iter()
                .all(|(k, _)| k != "cursor")
                .then_some("c1");
            let mut stopped = session_json("sbx_0", "stopped");
            stopped["stopReason"] = json!("timeout");
            stopped["stoppedAt"] = json!(9);
            return reply(
                200,
                json!({ "sessions": [stopped], "pagination": { "count": 1, "next": next } }),
            );
        }
        if request.path.ends_with("/preview") {
            return session_reply("sbx_1", "running");
        }
        let mut session = session_json("sbx/1", "stopped");
        session["stopReason"] = json!("evicted");
        reply(200, json!({ "session": session, "routes": [] }))
    })
    .await;
    let sandboxes = client(&api);

    let session = sandboxes.session("sbx/1").await.unwrap();
    let get = api.last();
    assert_eq!(
        (get.method.as_str(), get.path.as_str()),
        ("GET", "/v2/sandboxes/sessions/sbx%2F1")
    );
    assert_eq!(get.query, query(&TEAM));
    assert_eq!(
        session.info().stop_reason,
        Some(StopReason::Other("evicted".into()))
    );

    // A reply without the sandbox, or about another session, is refused.
    let sandbox = sandboxes.get("preview").await;
    assert!(matches!(sandbox, Err(Error::UnexpectedResponse(_))));
    let other = sandboxes.session("sbx_2").await;
    assert!(matches!(other, Err(Error::UnexpectedResponse(_))));

    let all: Vec<_> = sandboxes
        .sessions()
        .sandbox("preview")
        .order(SortOrder::Asc)
        .limit(1)
        .sessions()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].info().stop_reason, Some(StopReason::Timeout));
    assert_eq!(
        all[0].info().stopped_at,
        Some(UNIX_EPOCH + Duration::from_millis(9))
    );
    assert_eq!(
        api.last().query,
        query(&[
            ("teamId", "team_123"),
            ("project", "prj_123"),
            ("name", "preview"),
            ("limit", "1"),
            ("cursor", "c1"),
            ("sortOrder", "asc"),
        ])
    );
    assert!(is_invalid(
        &sandboxes.sessions().limit(51).await.unwrap_err()
    ));
    assert!(is_invalid(&sandboxes.session("..").await.unwrap_err()));
    assert!(is_invalid(&sandboxes.get(" ").await.unwrap_err()));
}

fn session_reply(id: &str, status: &str) -> Reply {
    reply(200, json!({ "session": session_json(id, status) }))
}

// @lat: [[tests#vercel-sandbox#A stopped sandbox is resumed once]]
#[tokio::test]
async fn a_stopped_sandbox_is_resumed_once() {
    let api = Api::start(|request, n| match (request.method.as_str(), n) {
        ("GET", 0) => reply(200, sandbox_json("sbx_1", "running")),
        ("GET", _) => reply(200, sandbox_json("sbx_2", "running")),
        _ if request.path.contains("/sbx_1/") => reply(410, error_json("sandbox_stopped")),
        _ if request.path.ends_with("/stop") => session_reply("sbx_2", "stopped"),
        _ => session_reply("sbx_2", "running"),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();
    let pinned = sandbox.current_session().unwrap();

    let session = sandbox
        .extend_execution_time_limit(Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(session.id, "sbx_2");
    let requests = api.requests();
    let sent: Vec<_> = requests[1..]
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("POST", "/v2/sandboxes/sessions/sbx_1/extend-timeout"),
            ("GET", "/v2/sandboxes/preview"),
            ("POST", "/v2/sandboxes/sessions/sbx_2/extend-timeout"),
        ]
    );
    assert_eq!(requests[1].query, query(&TEAM));
    assert_eq!(requests[1].body, json!({ "duration": 60_000 }));
    assert_eq!(
        requests[2].query[2],
        ("resume".to_owned(), "true".to_owned())
    );
    // Clones of the handle see the new session.
    assert_eq!(sandbox.clone().info().current_session_id, "sbx_2");
    assert_eq!(sandbox.current_session().unwrap().id(), "sbx_2");

    // A session handle stays with its session.
    let err = pinned
        .extend_execution_time_limit(Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(err.is_session_gone());
    assert_eq!(api.requests().len(), 5);

    // `session()` asks the API even when the handle has a session, and
    // returns the one in the reply.
    let before = api.requests().len();
    assert_eq!(sandbox.session().await.unwrap().id(), "sbx_2");
    assert_eq!(api.requests().len(), before + 1);
    assert_eq!(
        api.last().query[2],
        ("resume".to_owned(), "true".to_owned())
    );

    // A session known to have ended is not tried: after a stop, the next
    // operation resumes first.
    sandbox.stop().await.unwrap();
    let before = api.requests().len();
    let session = sandbox
        .extend_execution_time_limit(Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(session.id, "sbx_2");
    let requests = api.requests();
    let sent: Vec<_> = requests[before..]
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("GET", "/v2/sandboxes/preview"),
            ("POST", "/v2/sandboxes/sessions/sbx_2/extend-timeout"),
        ]
    );

    // The second failure is returned: one resume, one more try.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => reply(410, error_json("sandbox_stopped")),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let err = sandbox
        .extend_execution_time_limit(Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.is_session_gone());
    assert_eq!(api.requests().len(), 4);
}

// @lat: [[tests#vercel-sandbox#Concurrent callers share one resume]]
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_callers_share_one_resume() {
    let refused = Arc::new(AtomicUsize::new(0));
    let seen = refused.clone();
    let api = Api::start(move |request, n| match (request.method.as_str(), n) {
        ("GET", 0) => reply(200, sandbox_json("sbx_1", "running")),
        ("GET", _) => {
            // Held until every caller has been refused, and a moment more
            // for the others to be waiting behind this resume.
            let seen = seen.clone();
            reply(200, sandbox_json("sbx_2", "running")).after(async move {
                while seen.load(Ordering::SeqCst) < 3 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            })
        }
        _ if request.path.contains("/sbx_1/") => {
            seen.fetch_add(1, Ordering::SeqCst);
            reply(410, error_json("sandbox_stopped"))
        }
        _ => session_reply("sbx_2", "running"),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();

    let extend = || {
        sandbox
            .clone()
            .extend_execution_time_limit(Duration::from_secs(1))
    };
    let (a, b, c) = tokio::join!(
        tokio::spawn(extend()),
        tokio::spawn(extend()),
        tokio::spawn(extend())
    );
    for session in [a, b, c] {
        assert_eq!(session.unwrap().unwrap().id, "sbx_2");
    }
    let resumes = api
        .requests()
        .iter()
        .filter(|r| r.query.contains(&("resume".to_owned(), "true".to_owned())))
        .count();
    assert_eq!(resumes, 1);

    // A failed resume is not shared: each caller makes its own attempt, one
    // at a time.
    let api = Api::start(|request, n| match (request.method.as_str(), n) {
        ("GET", 0) => reply(200, sandbox_json("sbx_1", "stopped")),
        // Slow enough that the second caller starts while it is under way.
        _ => reply(403, error_json("forbidden")).after(tokio::time::sleep(DELAY)),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let (a, b) = tokio::join!(sandbox.session(), sandbox.session());
    for err in [a.unwrap_err(), b.unwrap_err()] {
        assert!(matches!(err, Error::Api(_)), "{err}");
        assert_eq!(err.code(), Some("forbidden"));
        assert_eq!(err.status().map(|s| s.as_u16()), Some(403));
    }
    assert_eq!(api.requests().len(), 3);
}

// @lat: [[tests#vercel-sandbox#An abandoned resume is not handed on]]
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_resume_is_not_handed_on() {
    let resumes = Arc::new(AtomicUsize::new(0));
    let count = resumes.clone();
    let api = Api::start(move |request, n| match (request.method.as_str(), n) {
        ("GET", 0) => reply(200, sandbox_json("sbx_1", "stopped")),
        ("GET", _) => match count.fetch_add(1, Ordering::SeqCst) {
            0 => reply(200, sandbox_json("sbx_2", "running")).after(tokio::time::sleep(3 * DELAY)),
            _ => reply(200, sandbox_json("sbx_3", "running")),
        },
        _ if request.path.contains("/sbx_3/") => session_reply("sbx_3", "running"),
        _ => reply(410, error_json("sandbox_stopped")),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let extend = || sandbox.extend_execution_time_limit(Duration::from_secs(1));

    // The only caller gives up while the resume is under way; by the time
    // of the next call the session it would have returned has stopped too.
    tokio::time::timeout(DELAY, extend()).await.unwrap_err();
    tokio::time::sleep(4 * DELAY).await;
    assert_eq!(sandbox.info().current_session_id, "sbx_1");

    let session = extend().await.unwrap();
    assert_eq!(session.id, "sbx_3");
    assert_eq!(resumes.load(Ordering::SeqCst), 2);
    assert_eq!(sandbox.info().current_session_id, "sbx_3");
}

// @lat: [[tests#vercel-sandbox#Stop keeps what the response leaves out]]
#[tokio::test]
async fn stop_keeps_what_the_response_leaves_out() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" if request.path.contains("sbx_9") => session_reply("sbx_9", "running"),
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ if request.path.contains("sbx_9") => session_reply("sbx_1", "stopped"),
        _ => reply(
            200,
            json!({
                "session": session_json("sbx_1", "stopped"),
                "sandbox": { "name": "preview", "currentSessionId": "sbx_1", "status": "stopped" },
            }),
        ),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();

    let info = sandbox.stop().await.unwrap();
    let stop = api.last();
    assert_eq!(
        (stop.method.as_str(), stop.path.as_str()),
        ("POST", "/v2/sandboxes/sessions/sbx_1/stop")
    );
    assert_eq!((stop.query, stop.body), (query(&TEAM), json!({})));
    assert_eq!(info.status, Some(Status::Stopped));
    assert_eq!(
        info.session.as_ref().and_then(|s| s.status),
        Some(Status::Stopped)
    );
    assert_eq!(info.url(3000), Some("https://sb-1.vercel.run"));
    assert_eq!(info.mounts.len(), 2);
    assert_eq!(info, sandbox.info());

    // A reply with only the session still makes the sandbox stopped.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => session_reply("sbx_1", "stopped"),
    })
    .await;
    let quiet = client(&api).get("preview").await.unwrap();
    assert_eq!(quiet.info().status, Some(Status::Running));
    let info = quiet.stop().await.unwrap();
    assert_eq!(info.status, Some(Status::Stopped));
    assert_eq!(quiet.info().status, Some(Status::Stopped));

    // A session handle records the stop too, and a reply about another
    // session is refused.
    let session = sandbox.current_session().unwrap();
    assert_eq!(session.stop().await.unwrap().status, Some(Status::Stopped));
    assert_eq!(session.info().status, Some(Status::Stopped));
    let other = sandboxes.session("sbx_9").await.unwrap();
    let err = other.stop().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
}

// @lat: [[tests#vercel-sandbox#Update extends a running session first]]
#[tokio::test]
async fn update_extends_a_running_session_first() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        "POST" => {
            let mut session = session_json("sbx_1", "running");
            session["timeout"] = json!(900_000);
            reply(200, json!({ "session": session }))
        }
        _ => reply(
            200,
            json!({ "sandbox": {
                "name": "preview", "currentSessionId": "sbx_1", "timeout": 900_000, "mounts": {},
            } }),
        ),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();

    let info = sandbox
        .update()
        .execution_time_limit(Duration::from_secs(900))
        .clear_network_id()
        .clear_mounts()
        .tag("env", "prod")
        .await
        .unwrap();
    let requests = api.requests();
    let extend = &requests[1];
    assert_eq!(extend.path, "/v2/sandboxes/sessions/sbx_1/extend-timeout");
    assert_eq!(extend.body, json!({ "duration": 600_000 }));
    let patch = &requests[2];
    assert_eq!(
        (patch.method.as_str(), patch.path.as_str()),
        ("PATCH", "/v2/sandboxes/preview")
    );
    assert_eq!(patch.query, query(&SCOPE));
    assert_eq!(
        patch.body,
        json!({ "timeout": 900_000, "networkId": null, "mounts": {}, "tags": { "env": "prod" } })
    );
    // The response has only the sandbox: routes and the extended session
    // stay, and its empty mounts replace the old ones.
    assert_eq!(info.execution_time_limit, Some(Duration::from_secs(900)));
    assert_eq!(info.url(3000), Some("https://sb-1.vercel.run"));
    assert!(info.mounts.is_empty());
    // What the response does not say is still known from the session.
    assert_eq!(info.status, Some(Status::Running));
    assert_eq!(info.cwd.as_deref(), Some("/vercel/sandbox"));
    assert_eq!((info.vcpus, info.memory), (Some(2), Some(4096)));
    let session = info.session.unwrap();
    assert_eq!(session.execution_time_limit, Some(Duration::from_secs(900)));

    // Not a longer limit now: only the PATCH is sent.
    sandbox
        .update()
        .execution_time_limit(Duration::from_secs(900))
        .await
        .unwrap();
    assert_eq!(api.requests().len(), 4);

    // A session that is ending does not stop the update; other failures do.
    for (status, code, saved) in [
        (410, "sandbox_stopped", true),
        (422, "sandbox_stopping", true),
        (422, "sandbox_snapshotting", false),
        (403, "forbidden", false),
    ] {
        let api = Api::start(move |request, _| match request.method.as_str() {
            "GET" => reply(200, sandbox_json("sbx_1", "running")),
            "POST" => reply(status, error_json(code)),
            _ => reply(
                200,
                json!({ "sandbox": { "name": "preview", "currentSessionId": "sbx_1" } }),
            ),
        })
        .await;
        let sandbox = client(&api).get("preview").await.unwrap();
        let result = sandbox
            .update()
            .execution_time_limit(Duration::from_secs(900))
            .await;
        assert_eq!(result.is_ok(), saved, "{code}");
        assert_eq!(api.last().method == "PATCH", saved, "{code}");
    }

    // The reply's status is newer than the session the handle remembers,
    // which still supplies what the reply leaves out. The last of
    // `network_id` and `clear_network_id` wins.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => reply(
            200,
            json!({ "sandbox": {
                "name": "preview", "currentSessionId": "sbx_1", "status": "stopped",
            } }),
        ),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let info = sandbox
        .update()
        .clear_network_id()
        .network_id("net_1")
        .await
        .unwrap();
    assert_eq!(api.last().body, json!({ "networkId": "net_1" }));
    assert_eq!(info.status, Some(Status::Stopped));
    assert_eq!(info.cwd.as_deref(), Some("/vercel/sandbox"));
    sandbox
        .update()
        .network_id("net_1")
        .clear_network_id()
        .await
        .unwrap();
    assert_eq!(api.last().body, json!({ "networkId": null }));

    // A stopped sandbox is not resumed.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "stopped")),
        _ => reply(
            200,
            json!({ "sandbox": { "name": "preview", "currentSessionId": "sbx_1" } }),
        ),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox
        .update()
        .execution_time_limit(Duration::from_secs(900))
        .await
        .unwrap();
    assert_eq!(api.requests().len(), 2);
}

// @lat: [[tests#vercel-sandbox#Delete keeps orphan snapshots unless asked]]
#[tokio::test]
async fn delete_keeps_orphan_snapshots_unless_asked() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => reply(
            200,
            json!({ "sandbox": { "name": "preview", "currentSessionId": "sbx_1", "status": "stopped" } }),
        ),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();

    let info = sandbox.delete().await.unwrap();
    // The reply replaces what the handle knew: no session, no routes.
    assert_eq!(info.status, Some(Status::Stopped));
    assert!(info.session.is_none() && info.routes.is_empty());
    assert_eq!(info, sandbox.info());
    let delete = api.last();
    assert_eq!(
        (delete.method.as_str(), delete.path.as_str()),
        ("DELETE", "/v2/sandboxes/preview")
    );
    assert_eq!((delete.query, delete.body), (query(&SCOPE), Value::Null));

    sandbox
        .delete()
        .delete_orphan_snapshots(true)
        .await
        .unwrap();
    assert_eq!(
        api.last().query[2],
        ("deleteOrphanSnapshots".to_owned(), "true".to_owned())
    );
}

fn snapshot_json(id: &str, session: &str) -> Value {
    json!({
        "id": id,
        "sourceSessionId": session,
        "status": "created",
        "sizeBytes": 1024,
        "createdAt": 5,
        "updatedAt": 6,
        "expiresAt": 7,
        "region": "iad1",
        "creationMethod": "manual",
        "parentId": "snap_0",
        "futureField": true,
    })
}

/// The reply to a snapshot of `session`: the snapshot and the session it
/// stopped.
/// As the API answers: the session is still `snapshotting`, with no stop
/// reason yet.
fn snapshot_reply(id: &str, session: &str) -> Reply {
    reply(
        201,
        json!({ "snapshot": snapshot_json(id, session), "session": session_json(session, "snapshotting") }),
    )
}

// @lat: [[tests#vercel-sandbox#Snapshots stop the session and are recorded]]
#[tokio::test]
async fn snapshots_stop_the_session_and_are_recorded() {
    let api = Api::start(|request, n| match (request.method.as_str(), n) {
        ("GET", _) if request.path.contains("sbx_9") => session_reply("sbx_9", "running"),
        ("GET", 0) => reply(200, sandbox_json("sbx_1", "running")),
        ("GET", _) => reply(200, sandbox_json("sbx_2", "running")),
        _ if request.path.contains("/sbx_1/") => snapshot_reply("snap_1", "sbx_1"),
        _ if request.path.contains("/sbx_2/") => snapshot_reply("snap_2", "sbx_2"),
        _ => snapshot_reply("snap_9", "sbx_1"),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();

    let snapshot = sandbox.snapshot().await.unwrap();
    let post = api.last();
    assert_eq!(
        (post.method.as_str(), post.path.as_str()),
        ("POST", "/v2/sandboxes/sessions/sbx_1/snapshot")
    );
    assert_eq!((post.query, post.body), (query(&TEAM), Value::Null));
    assert_eq!(snapshot.id, "snap_1");
    assert_eq!(snapshot.source_session_id, "sbx_1");
    assert_eq!(snapshot.status, SnapshotStatus::Created);
    assert_eq!(snapshot.size_bytes, 1024);
    assert_eq!(snapshot.created_at, UNIX_EPOCH + Duration::from_millis(5));
    assert_eq!(
        snapshot.expires_at,
        Some(UNIX_EPOCH + Duration::from_millis(7))
    );
    // Without `regions`, the region is the only one.
    assert_eq!(snapshot.regions, ["iad1"]);
    assert_eq!(
        snapshot.creation_method,
        Some(SnapshotCreationMethod::Manual)
    );
    assert_eq!(snapshot.parent_id.as_deref(), Some("snap_0"));
    // The handle records the stopped session and the snapshot it resumes
    // from.
    let info = sandbox.info();
    assert_eq!(info.status, Some(Status::Stopped));
    let session = info.session.unwrap();
    assert_eq!(session.stop_reason, Some(StopReason::Snapshot));
    assert_eq!(info.current_snapshot_id.as_deref(), Some("snap_1"));

    // The session has stopped, so the next snapshot resumes first; an
    // expiration is sent in milliseconds.
    let before = api.requests().len();
    let snapshot = sandbox
        .snapshot()
        .expiration(Duration::from_secs(86_400))
        .await
        .unwrap();
    assert_eq!(snapshot.id, "snap_2");
    let requests = api.requests();
    let sent: Vec<_> = requests[before..]
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("GET", "/v2/sandboxes/preview"),
            ("POST", "/v2/sandboxes/sessions/sbx_2/snapshot"),
        ]
    );
    assert_eq!(api.last().body, json!({ "expiration": 86_400_000 }));
    assert_eq!(
        sandbox.info().current_snapshot_id.as_deref(),
        Some("snap_2")
    );

    // A session handle records the stop; its sandbox handle does not.
    let pinned = sandboxes.get("preview").await.unwrap();
    let session = pinned.current_session().unwrap();
    session.snapshot().await.unwrap();
    assert_eq!(session.info().status, Some(Status::Stopped));
    assert_eq!(pinned.info().status, Some(Status::Running));

    // A reply about another session, or without the snapshot, is refused.
    let other = sandboxes.session("sbx_9").await.unwrap();
    let err = other.snapshot().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => session_reply("sbx_1", "stopped"),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let err = sandbox.snapshot().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
    assert_eq!(sandbox.info().current_snapshot_id, None);
}

// @lat: [[tests#vercel-sandbox#Snapshot expirations are checked before sending]]
#[tokio::test]
async fn snapshot_expirations_are_checked_before_sending() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ => snapshot_reply("snap_1", "sbx_1"),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();
    let day = Duration::from_secs(86_400);

    for bad in [
        Duration::from_secs(1),
        day - Duration::from_millis(1),
        day * 3651,
    ] {
        let before = api.requests().len();
        let err = sandbox.snapshot().expiration(bad).await.unwrap_err();
        assert!(is_invalid(&err), "{err}");
        let err = sandboxes
            .create()
            .snapshot_expiration(bad)
            .await
            .unwrap_err();
        assert!(is_invalid(&err), "{err}");
        let retention = SnapshotRetention::new(2).with_expiration(bad);
        let err = sandbox
            .update()
            .snapshot_retention(retention)
            .await
            .unwrap_err();
        assert!(is_invalid(&err), "{err}");
        assert_eq!(api.requests().len(), before);
    }
    for good in [Duration::ZERO, day, day * 3650] {
        let session = sandbox.current_session().unwrap();
        session.snapshot().expiration(good).await.unwrap();
        let millis = u64::try_from(good.as_millis()).unwrap();
        assert_eq!(api.last().body, json!({ "expiration": millis }));
    }
}

fn snapshots_page(ids: &[&str], next: Option<&str>) -> Value {
    let snapshots: Vec<Value> = ids.iter().map(|id| snapshot_json(id, "sbx_1")).collect();
    json!({ "snapshots": snapshots, "pagination": { "count": ids.len(), "next": next } })
}

// @lat: [[tests#vercel-sandbox#Snapshots are listed, fetched and deleted]]
#[tokio::test]
async fn snapshots_are_listed_fetched_and_deleted() {
    let api = Api::start(|request, _| {
        if request.path == "/v2/sandboxes/snapshots" {
            let cursor = request.query.iter().find(|(k, _)| k == "cursor");
            return match cursor.map(|(_, v)| v.as_str()) {
                None => reply(200, snapshots_page(&["snap_1", "snap_2"], Some("c1"))),
                _ => reply(200, snapshots_page(&["snap_3"], None)),
            };
        }
        if request.path == "/v2/sandboxes/preview" {
            return reply(200, sandbox_json("sbx_1", "running"));
        }
        match request.path.rsplit('/').next().unwrap() {
            "snap%2F1" => {
                let mut snapshot = snapshot_json("snap/1", "sbx_1");
                snapshot["status"] = match request.method.as_str() {
                    "DELETE" => json!("deleted"),
                    _ => json!("pending"),
                };
                snapshot["regions"] = json!(["iad1", "sfo1"]);
                snapshot["creationMethod"] = json!("scheduled");
                reply(200, json!({ "snapshot": snapshot }))
            }
            "snap_2" => reply(200, json!({ "snapshot": snapshot_json("snap_3", "sbx_1") })),
            _ => reply(404, error_json("not_found")),
        }
    })
    .await;
    let sandboxes = client(&api);

    let all: Vec<_> = sandboxes
        .snapshots()
        .sandbox("preview")
        .order(SortOrder::Asc)
        .limit(2)
        .snapshots()
        .try_collect()
        .await
        .unwrap();
    let ids: Vec<_> = all.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["snap_1", "snap_2", "snap_3"]);
    assert_eq!(
        api.last().query,
        query(&[
            ("teamId", "team_123"),
            ("project", "prj_123"),
            ("name", "preview"),
            ("limit", "2"),
            ("cursor", "c1"),
            ("sortOrder", "asc"),
        ])
    );
    // A sandbox lists its own snapshots, in its project.
    let sandbox = sandboxes.get("preview").await.unwrap();
    sandbox.snapshots().await.unwrap();
    assert_eq!(
        api.last().query,
        query(&[
            ("teamId", "team_123"),
            ("project", "prj_123"),
            ("name", "preview")
        ])
    );

    let snapshot = sandboxes.snapshot("snap/1").await.unwrap();
    let get = api.last();
    assert_eq!(
        (get.method.as_str(), get.path.as_str()),
        ("GET", "/v2/sandboxes/snapshots/snap%2F1")
    );
    assert_eq!((get.query, get.body), (query(&TEAM), Value::Null));
    assert_eq!(snapshot.status, SnapshotStatus::Unknown);
    assert_eq!(snapshot.regions, ["iad1", "sfo1"]);
    assert_eq!(
        snapshot.creation_method,
        Some(SnapshotCreationMethod::Other("scheduled".into()))
    );

    let deleted = sandboxes.delete_snapshot("snap/1").await.unwrap();
    let delete = api.last();
    assert_eq!(
        (delete.method.as_str(), delete.path.as_str()),
        ("DELETE", "/v2/sandboxes/snapshots/snap%2F1")
    );
    assert_eq!(delete.query, query(&TEAM));
    assert_eq!(deleted.status, SnapshotStatus::Deleted);

    // A reply about another snapshot is refused; a missing one is a 404.
    let other = sandboxes.snapshot("snap_2").await.unwrap_err();
    assert!(matches!(other, Error::UnexpectedResponse(_)), "{other}");
    let missing = sandboxes.delete_snapshot("snap_0").await.unwrap_err();
    assert!(missing.is_not_found());
    assert!(is_invalid(&sandboxes.snapshot("..").await.unwrap_err()));
    assert!(is_invalid(
        &sandboxes.snapshots().limit(0).await.unwrap_err()
    ));
}

// @lat: [[tests#vercel-sandbox#Snapshots and deletes are not resent]]
#[tokio::test]
async fn snapshots_and_deletes_are_not_resent() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ if request.path.contains("/sbx_1/") => reply(504, error_json("snapshot_timeout")),
        _ => reply(503, error_json("service_unavailable")),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();

    let err = sandbox.snapshot().await.unwrap_err();
    assert_eq!(err.code(), Some("snapshot_timeout"), "{err:?}");
    let err = sandboxes.delete_snapshot("snap_1").await.unwrap_err();
    assert_eq!(err.code(), Some("service_unavailable"), "{err:?}");
    let methods: Vec<_> = api.requests().iter().map(|r| r.method.clone()).collect();
    assert_eq!(methods, ["GET", "POST", "DELETE"]);
}

// @lat: [[tests#vercel-sandbox#Snapshot settings are sent and read back]]
#[tokio::test]
async fn snapshot_settings_are_sent_and_read_back() {
    let api = Api::start(|request, _| {
        let mut full = sandbox_json("sbx_1", "running");
        full["sandbox"]["currentSnapshotId"] = json!("snap_1");
        full["sandbox"]["snapshotExpiration"] = json!(604_800_000);
        full["sandbox"]["keepLastSnapshots"] = json!({ "count": 3, "expiration": 0 });
        match request.method.as_str() {
            "PATCH" => reply(200, json!({ "sandbox": full["sandbox"] })),
            _ => reply(200, full),
        }
    })
    .await;
    let sandboxes = client(&api);
    let week = Duration::from_secs(7 * 86_400);

    let sandbox = sandboxes
        .create()
        .source(Source::snapshot("snap_1"))
        .snapshot_expiration(week)
        .snapshot_retention(
            SnapshotRetention::new(3)
                .with_expiration(Duration::ZERO)
                .with_delete_evicted(false),
        )
        .await
        .unwrap();
    let create = api.last();
    assert_eq!(
        create.body,
        json!({
            "projectId": "prj_123",
            "source": { "type": "snapshot", "snapshotId": "snap_1" },
            "snapshotExpiration": 604_800_000,
            "keepLastSnapshots": { "count": 3, "expiration": 0, "deleteEvicted": false },
        })
    );
    let info = sandbox.info();
    assert_eq!(info.current_snapshot_id.as_deref(), Some("snap_1"));
    assert_eq!(info.snapshot_expiration, Some(week));
    let retention = info.snapshot_retention.unwrap();
    assert_eq!(
        retention,
        SnapshotRetention::new(3).with_expiration(Duration::ZERO)
    );
    assert!(retention.delete_evicted());

    // Forks take the same settings; retention without an expiration
    // leaves it out.
    sandboxes
        .fork("preview")
        .snapshot_expiration(Duration::ZERO)
        .snapshot_retention(SnapshotRetention::new(1))
        .await
        .unwrap();
    assert_eq!(
        api.last().body,
        json!({
            "mounts": {},
            "snapshotExpiration": 0,
            "keepLastSnapshots": { "count": 1, "deleteEvicted": true },
        })
    );

    sandbox
        .update()
        .current_snapshot_id("snap_2")
        .clear_snapshot_retention()
        .snapshot_expiration(week)
        .await
        .unwrap();
    assert_eq!(
        api.last().body,
        json!({
            "currentSnapshotId": "snap_2",
            "keepLastSnapshots": null,
            "snapshotExpiration": 604_800_000,
        })
    );
    // The last of `snapshot_retention` and `clear_snapshot_retention` wins.
    sandbox
        .update()
        .clear_snapshot_retention()
        .snapshot_retention(SnapshotRetention::new(2))
        .await
        .unwrap();
    assert_eq!(
        api.last().body,
        json!({ "keepLastSnapshots": { "count": 2, "deleteEvicted": true } })
    );
}

// @lat: [[tests#vercel-sandbox#Session-gone errors are told from other failures]]
#[tokio::test]
async fn session_gone_errors_are_told_from_other_failures() {
    let cases = [
        (410, "sandbox_stopped", true),
        (410, "whatever", true),
        (409, "sandbox_stopped", true),
        (422, "sandbox_stopping", true),
        (422, "sandbox_snapshotting", true),
        (410, "sandbox_stream_closed", false),
        (404, "not_found", false),
        (409, "conflict", false),
    ];
    for (status, code, gone) in cases {
        let api = Api::start(move |_, _| reply(status, error_json(code))).await;
        let err = client(&api).session("sbx_1").await.unwrap_err();
        assert!(matches!(err, Error::Api(_)), "{err}");
        assert_eq!(err.is_session_gone(), gone, "{status} {code}");
        assert_eq!(err.code(), Some(code));
        assert_eq!(err.status().map(|s| s.as_u16()), Some(status));
        assert_eq!(err.is_not_found(), status == 404);
        assert_eq!(err.api_error().unwrap().message, "nope");
        assert_eq!(api.requests().len(), 1);
    }
}

// @lat: [[tests#vercel-sandbox#Transient sandbox failures are retried twice]]
#[tokio::test]
async fn transient_sandbox_failures_are_retried_twice() {
    for status in [500, 503, 429] {
        let api = Api::start(move |_, n| match n {
            0 | 1 => reply(status, error_json("busy")),
            _ => reply(200, sandbox_json("sbx_1", "running")),
        })
        .await;
        client(&api).get("preview").await.unwrap();
        assert_eq!(api.requests().len(), 3);
    }

    let api = Api::start(|_, _| reply(502, error_json("bad_gateway"))).await;
    let err = client(&api).create().await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(502));
    assert_eq!(api.requests().len(), 3);

    let api = Api::start(|_, _| Reply {
        status: 429,
        headers: vec![("retry-after", "21")],
        body: error_json("rate_limited").to_string().into_bytes(),
        cut: None,
        wait: None,
    })
    .await;
    client(&api).get("preview").await.unwrap_err();
    assert_eq!(api.requests().len(), 1);

    // A malformed success is not retried.
    let api = Api::start(|_, _| reply(200, json!({ "sandbox": { "name": 1 } }))).await;
    let err = client(&api).get("preview").await.unwrap_err();
    assert!(matches!(err, Error::Decode(_)), "{err}");
    assert_eq!(api.requests().len(), 1);
}

// @lat: [[tests#vercel-sandbox#Sandbox futures are Send and 'static]]
#[tokio::test]
async fn sandbox_futures_are_send_and_static() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" if request.path.contains("/sessions/") => session_reply("sbx_1", "running"),
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        "POST" if request.path.ends_with("/stop") => session_reply("sbx_1", "stopped"),
        "POST" if request.path.ends_with("/snapshot") => snapshot_reply("snap_1", "sbx_1"),
        _ => session_reply("sbx_1", "running"),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();
    let session = sandbox.current_session().unwrap();

    let get = sandboxes.get("preview").send();
    let list = sandboxes.sessions().send();
    let refresh = sandbox.refresh();
    let acquire = sandbox.session();
    let extend = sandbox.extend_execution_time_limit(Duration::from_secs(1));
    let stop = sandbox.stop();
    let session_refresh = session.refresh();
    let snapshot = sandbox.snapshot().send();
    let snapshots = sandboxes.snapshots().send();
    drop((sandboxes, sandbox, session));

    tokio::spawn(get).await.unwrap().unwrap();
    tokio::spawn(list).await.unwrap().unwrap_err();
    tokio::spawn(refresh).await.unwrap().unwrap();
    tokio::spawn(acquire).await.unwrap().unwrap();
    tokio::spawn(extend).await.unwrap().unwrap();
    tokio::spawn(stop).await.unwrap().unwrap();
    tokio::spawn(session_refresh).await.unwrap().unwrap();
    tokio::spawn(snapshot).await.unwrap().unwrap();
    tokio::spawn(snapshots).await.unwrap().unwrap_err();
}

// --- commands -----------------------------------------------------------------

/// Just enough CBOR to write command streams.
mod cbor {
    pub(crate) fn head(major: u8, n: u64) -> Vec<u8> {
        let major = major << 5;
        match n {
            0..=23 => vec![major | n as u8],
            24..=0xff => vec![major | 24, n as u8],
            0x100..=0xffff => [vec![major | 25], (n as u16).to_be_bytes().to_vec()].concat(),
            _ => [vec![major | 27], n.to_be_bytes().to_vec()].concat(),
        }
    }

    pub(crate) fn uint(n: u64) -> Vec<u8> {
        head(0, n)
    }

    pub(crate) fn bytes(data: &[u8]) -> Vec<u8> {
        [head(2, data.len() as u64), data.to_vec()].concat()
    }

    pub(crate) fn text(s: &str) -> Vec<u8> {
        [head(3, s.len() as u64), s.as_bytes().to_vec()].concat()
    }

    pub(crate) fn array(items: &[Vec<u8>]) -> Vec<u8> {
        [head(4, items.len() as u64), items.concat()].concat()
    }

    pub(crate) fn map(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let body: Vec<u8> = entries
            .iter()
            .flat_map(|(key, value)| [text(key), value.clone()].concat())
            .collect();
        [head(5, entries.len() as u64), body].concat()
    }
}

/// A command record item; `exit` `None` is `null`.
fn record_in(id: &str, session: &str, exit: Option<u64>) -> Vec<u8> {
    use cbor::*;
    array(&[
        uint(0x80),
        map(&[
            ("id", text(id)),
            ("name", text("sh")),
            ("args", array(&[text("-c"), text("work")])),
            ("cwd", text("/vercel/sandbox")),
            ("sessionId", text(session)),
            ("exitCode", exit.map_or(vec![0xf6], uint)),
            ("startedAt", uint(5)),
        ]),
    ])
}

fn record(exit: Option<u64>) -> Vec<u8> {
    record_in("cmd_1", "sbx_1", exit)
}

fn stdout(data: &[u8]) -> Vec<u8> {
    cbor::array(&[cbor::uint(1), cbor::bytes(data)])
}

fn stderr(data: &[u8]) -> Vec<u8> {
    cbor::array(&[cbor::uint(2), cbor::bytes(data)])
}

fn stream_error(code: &str) -> Vec<u8> {
    use cbor::*;
    array(&[
        uint(3),
        map(&[("code", text(code)), ("message", text("lost it"))]),
    ])
}

fn command_json(id: &str, session: &str, exit: Option<i64>) -> Value {
    json!({
        "command": {
            "id": id,
            "name": "sleep",
            "args": ["60"],
            "cwd": "/vercel/sandbox",
            "sessionId": session,
            "exitCode": exit,
            "startedAt": 5,
            "futureField": true,
        }
    })
}

fn command_reply(exit: Option<i64>) -> Reply {
    reply(200, command_json("cmd_1", "sbx_1", exit))
}

const CMD: &str = "/v2/sandboxes/sessions/sbx_1/cmd";

/// A running sandbox whose other requests `handler` answers.
async fn sandbox_api(
    handler: impl Fn(&Recorded, usize) -> Reply + Send + Sync + 'static,
) -> (Api, vercel_sandbox::Sandbox) {
    let api = Api::start(move |request, n| match n {
        0 => reply(200, sandbox_json("sbx_1", "running")),
        _ => handler(request, n),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    (api, sandbox)
}

/// Method and path of each request after the first.
fn sent(api: &Api) -> Vec<(String, String)> {
    api.requests()[1..]
        .iter()
        .map(|r| (r.method.clone(), r.path.clone()))
        .collect()
}

fn post(path: &str) -> (String, String) {
    ("POST".to_owned(), path.to_owned())
}

// @lat: [[tests#vercel-sandbox#Output collects exact bytes over one streamed request]]
#[tokio::test]
async fn output_collects_exact_bytes_over_one_streamed_request() {
    let (api, sandbox) = sandbox_api(|_, _| {
        stream(&[
            record(None),
            stdout(b"out \xff\xfe\n"),
            stderr(b"warn\n"),
            stdout(b""),
            stdout(b"more"),
            record(Some(3)),
        ])
    })
    .await;

    let output = sandbox
        .command("sh")
        .args(["-c", "work"])
        .arg("x")
        .env("TOKEN", "secret")
        .envs([("A", "1")])
        .current_dir("/tmp")
        .sudo(true)
        .kill_after(Duration::from_secs(30))
        .output()
        .await
        .unwrap();
    assert_eq!(output.stdout, b"out \xff\xfe\nmore");
    assert_eq!(output.stderr, b"warn\n");
    assert_eq!(output.status, ExitStatus::from_code(3));
    assert!(!output.status.success());
    assert_eq!(output.status.code(), 3);
    assert_eq!(output.status.to_string(), "exit status: 3");

    let run = api.last();
    assert_eq!((run.method.as_str(), run.path.as_str()), ("POST", CMD));
    assert_eq!(
        run.query,
        query(&[("teamId", "team_123"), ("wait", "true"), ("logs", "true")])
    );
    assert_eq!(run.headers["accept"], COMMAND_STREAM);
    assert_eq!(run.headers["connection"], "close");
    assert_eq!(run.headers["content-type"], "application/json");
    assert_eq!(
        run.body,
        json!({
            "command": "setpriv",
            "args": ["--pdeathsig", "KILL", "--", "sh", "-c", "work", "x"],
            "cwd": "/tmp",
            "env": { "TOKEN": "secret", "A": "1" },
            "sudo": true,
            "timeout": 30_000,
            "wait": true,
            "logs": true,
        })
    );
    let debug = format!("{:?}", sandbox.command("sh").env("TOKEN", "secret"));
    assert!(
        debug.contains("TOKEN") && !debug.contains("secret"),
        "{debug}"
    );

    // `status` sends the same request and keeps only the exit status; what
    // was not set is left out.
    let status = sandbox.command("true").status().await.unwrap();
    assert_eq!(status.code(), 3);
    assert_eq!(
        api.last().body,
        json!({ "command": "true", "args": [], "sudo": false, "wait": true, "logs": true })
    );

    // A session runs commands the same way.
    let session = sandbox.current_session().unwrap();
    let output = session.command("sh").output().await.unwrap();
    assert_eq!(output.stdout, b"out \xff\xfe\nmore");
    assert_eq!(api.last().path, CMD);
    assert_eq!(api.requests().len(), 4);

    // Any other content type is refused, and an empty program is not sent.
    let (api, sandbox) = sandbox_api(|_, _| reply(200, json!({}))).await;
    let err = sandbox.command("sh").output().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
    assert!(err.to_string().contains("application/json"), "{err}");
    assert!(is_invalid(&sandbox.command("").output().await.unwrap_err()));
    assert_eq!(api.requests().len(), 2);
}

// @lat: [[tests#vercel-sandbox#Run streams must be in order]]
#[tokio::test]
async fn run_streams_must_be_in_order() {
    let unknown = cbor::array(&[cbor::uint(9), cbor::uint(0)]);
    let cases: [(&str, Vec<Vec<u8>>); 5] = [
        (
            "before the command record",
            vec![stdout(b"early"), record(None), record(Some(0))],
        ),
        ("unknown type", vec![record(None), unknown, record(Some(0))]),
        (
            "ended with a record for",
            vec![record(None), record_in("cmd_2", "sbx_1", Some(0))],
        ),
        ("no command record", vec![]),
        ("no exit code", vec![record(None), record(None)]),
    ];
    for (what, items) in cases {
        let (api, sandbox) = sandbox_api(move |_, _| stream(&items)).await;
        let err = sandbox.command("sh").output().await.unwrap_err();
        assert!(matches!(err, Error::UnexpectedResponse(_)), "{what}: {err}");
        assert!(err.to_string().contains(what), "{what}: {err}");
        assert_eq!(api.requests().len(), 2, "{what}");
    }
}

// @lat: [[tests#vercel-sandbox#A run ends at its final record]]
#[tokio::test]
async fn a_run_ends_at_its_final_record() {
    let done = [record(None), stdout(b"out"), record(Some(0))];
    let half_item = stdout(b"half");
    let trailing = [
        stream(&[&done[..], &[stdout(b"late")]].concat()).cut(),
        stream(&[&done[..], &[stdout(b"late")]].concat()),
        stream(&[&done[..], &[record(Some(0))]].concat()),
        stream(&[&done[..], &[stream_error("sandbox_stream_closed")]].concat()),
        stream(&[&done[..], &[half_item[..4].to_vec()]].concat()),
        stream(&done).cut(),
    ];
    for (i, reply) in trailing.into_iter().enumerate() {
        let reply = Mutex::new(Some(reply));
        let (api, sandbox) = sandbox_api(move |_, _| reply.lock().unwrap().take().unwrap()).await;
        let output = sandbox.command("sh").output().await.unwrap();
        assert_eq!(
            (output.status.code(), &output.stdout[..]),
            (0, &b"out"[..]),
            "{i}"
        );
        assert_eq!(sent(&api), [post(CMD)], "{i}");
    }
}

// @lat: [[tests#vercel-sandbox#A started command is never posted again]]
#[tokio::test]
async fn a_started_command_is_never_posted_again() {
    // Broken after the command started: the rest of the output comes from
    // the logs, from where the stream stopped, and the exit from a wait.
    let half_item = stdout(b"cd");
    let broken = || {
        [
            stream(&[record(None), stdout(b"ab")]).cut(),
            stream(&[record(None), stdout(b"ab")]),
            stream(&[record(None), stdout(b"ab"), half_item[..4].to_vec()]),
            stream(&[
                record(None),
                stdout(b"ab"),
                stream_error("sandbox_stream_closed"),
            ]),
        ]
    };
    let followed = |broken: Reply| {
        let broken = Mutex::new(Some(broken));
        sandbox_api(
            move |request, _| match (request.method.as_str(), request.path.as_str()) {
                ("POST", _) => broken.lock().unwrap().take().unwrap(),
                ("GET", LOGS) => stream(&[stdout(b"abcd"), stderr(b"x")]),
                _ => command_reply(Some(4)),
            },
        )
    };
    for (i, broken) in broken().into_iter().enumerate() {
        let (api, sandbox) = followed(broken).await;
        let output = sandbox.command("sh").output().await.unwrap();
        assert_eq!(
            (output.status.code(), &output.stdout[..], &output.stderr[..]),
            (4, &b"abcd"[..], &b"x"[..]),
            "{i}"
        );
        assert_eq!(sent(&api), [post(CMD), get(LOGS), get(CMD_1)], "{i}");
        assert_eq!(
            api.last().query,
            query(&[("teamId", "team_123"), ("wait", "true")])
        );
    }

    // `status` only waits; the cap on output covers what the logs add.
    for (i, broken) in broken().into_iter().enumerate() {
        let (api, sandbox) = followed(broken).await;
        assert_eq!(sandbox.command("sh").status().await.unwrap().code(), 4);
        assert_eq!(sent(&api), [post(CMD), get(CMD_1)], "{i}");
    }
    let (api, sandbox) = followed(broken().into_iter().next().unwrap()).await;
    let err = sandbox
        .command("sh")
        .output_limit(4)
        .output()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge { limit: 4 }), "{err}");
    assert_eq!(sent(&api), [post(CMD), get(LOGS)]);

    // If following it fails too, the run is interrupted, carrying its id.
    for (path, fails) in [(LOGS, true), (CMD_1, false)] {
        let (api, sandbox) = sandbox_api(move |request, _| match request.method.as_str() {
            "POST" => stream(&[record(None), stdout(b"ab")]).cut(),
            _ if request.path == path => reply(404, error_json("not_found")),
            _ => stream(&[stdout(b"ab")]),
        })
        .await;
        let err = match fails {
            true => sandbox.command("sh").output().await.unwrap_err(),
            false => sandbox.command("sh").status().await.unwrap_err(),
        };
        let Error::Interrupted {
            command_id,
            session_id,
            source,
        } = &err
        else {
            panic!("{path}: {err}");
        };
        assert_eq!(
            (command_id.as_str(), session_id.as_str()),
            ("cmd_1", "sbx_1")
        );
        assert_eq!(source.code(), Some("not_found"));
        assert_eq!(err.status().map(|s| s.as_u16()), Some(404));
        assert!(err.to_string().contains("may still be running"), "{err}");
        assert_eq!(sent(&api), [post(CMD), get(path)], "{path}");
    }

    // The session stopping while the command ran is reported, not replayed.
    let (api, sandbox) = sandbox_api(|request, _| match request.method.as_str() {
        "POST" => stream(&[record(None), stream_error("sandbox_stopped")]),
        _ => reply(200, sandbox_json("sbx_2", "running")),
    })
    .await;
    let err = sandbox.command("sh").status().await.unwrap_err();
    assert!(matches!(err, Error::Stream { .. }), "{err}");
    assert_eq!(err.code(), Some("sandbox_stopped"));
    assert!(!err.is_session_gone());
    assert_eq!(sent(&api), [post(CMD)]);

    // Broken before any record: it is unknown whether the command started,
    // so the error is returned as is, and never retried.
    let partial_record = record(None);
    let before = [
        stream(&[]).cut(),
        stream(&[partial_record[..5].to_vec()]),
        reply(502, error_json("bad_gateway")),
    ];
    for (i, before) in before.into_iter().enumerate() {
        let before = Mutex::new(Some(before));
        let (api, sandbox) =
            sandbox_api(move |_, _| before.lock().unwrap().take().unwrap_or(stream(&[]))).await;
        let err = sandbox.command("sh").output().await.unwrap_err();
        match i {
            0 => assert!(matches!(err, Error::Http(_)), "{err}"),
            1 => assert!(matches!(err, Error::Truncated(_)), "{err}"),
            _ => assert_eq!(err.status().map(|s| s.as_u16()), Some(502)),
        }
        assert_eq!(api.requests().len(), 2, "{i}");
    }
}

// @lat: [[tests#vercel-sandbox#Commands resume a stopped sandbox before they start]]
#[tokio::test]
async fn commands_resume_a_stopped_sandbox_before_they_start() {
    let (api, sandbox) =
        sandbox_api(
            |request, _| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/v2/sandboxes/preview") => reply(200, sandbox_json("sbx_2", "running")),
                (_, path) if path.contains("/sbx_1/") => reply(410, error_json("sandbox_stopped")),
                ("POST", _) if request.body["wait"] == true => stream(&[
                    record_in("cmd_1", "sbx_2", None),
                    stdout(b"hi"),
                    record_in("cmd_1", "sbx_2", Some(0)),
                ]),
                ("POST", _) => reply(200, command_json("cmd_2", "sbx_2", None)),
                _ => reply(200, json!({ "commands": [] })),
            },
        )
        .await;
    let pinned = sandbox.current_session().unwrap();

    let output = sandbox.command("sh").output().await.unwrap();
    assert_eq!(output.stdout, b"hi");
    assert!(output.status.success());
    assert_eq!(
        sent(&api),
        [
            post(CMD),
            ("GET".to_owned(), "/v2/sandboxes/preview".to_owned()),
            post("/v2/sandboxes/sessions/sbx_2/cmd"),
        ]
    );

    // Spawning and listing use the current session, now the new one.
    let child = sandbox.command("sleep").spawn().await.unwrap();
    assert_eq!(
        (child.id(), child.info().session_id.as_str()),
        ("cmd_2", "sbx_2")
    );
    assert!(sandbox.children().await.unwrap().is_empty());
    assert_eq!(api.requests().len(), 6);

    // A session never resumes.
    let err = pinned.command("sh").output().await.unwrap_err();
    assert!(err.is_session_gone(), "{err}");
    let err = pinned.command("sh").spawn().await.unwrap_err();
    assert!(err.is_session_gone(), "{err}");
    assert_eq!(api.requests().len(), 8);
}

// @lat: [[tests#vercel-sandbox#Spawn starts a command at most once]]
#[tokio::test]
async fn spawn_starts_a_command_at_most_once() {
    let (api, sandbox) = sandbox_api(|_, _| command_reply(None)).await;
    let child = sandbox
        .command("sleep")
        .arg("60")
        .env("A", "1")
        .kill_after(Duration::from_millis(1500))
        .spawn()
        .await
        .unwrap();
    let start = api.last();
    assert_eq!((start.method.as_str(), start.path.as_str()), ("POST", CMD));
    assert_eq!(start.query, query(&TEAM));
    assert_eq!(start.headers["accept"], "application/json");
    assert_eq!(
        start.body,
        json!({ "command": "sleep", "args": ["60"], "env": { "A": "1" }, "sudo": false, "timeout": 1500 })
    );
    let info = child.info();
    assert_eq!(child.id(), "cmd_1");
    assert_eq!(
        (info.name.as_str(), info.args.as_slice(), info.cwd.as_str()),
        ("sleep", ["60".to_owned()].as_slice(), "/vercel/sandbox")
    );
    assert_eq!(info.started_at, UNIX_EPOCH + Duration::from_millis(5));
    assert_eq!((info.exit_code, info.status()), (None, None));

    // `kill_after` rounds up, so a short one still kills.
    for (after, millis) in [
        (Duration::ZERO, 1),
        (Duration::from_micros(500), 1),
        (Duration::from_micros(1_500_001), 1501),
    ] {
        sandbox
            .command("sleep")
            .kill_after(after)
            .spawn()
            .await
            .unwrap();
        assert_eq!(api.last().body["timeout"], millis, "{after:?}");
    }

    // A server error or a broken response may follow a start: not retried.
    for failure in [
        reply(500, error_json("internal")),
        command_reply(None).cut(),
    ] {
        let failure = Mutex::new(Some(failure));
        let (api, sandbox) = sandbox_api(move |_, _| {
            failure
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| command_reply(None))
        })
        .await;
        sandbox.command("sleep").spawn().await.unwrap_err();
        assert_eq!(api.requests().len(), 2);
    }

    // A rate limit means it did not start: retried.
    let (api, sandbox) = sandbox_api(|_, n| match n {
        1 | 2 => reply(429, error_json("rate_limited")),
        _ => command_reply(None),
    })
    .await;
    sandbox.command("sleep").spawn().await.unwrap();
    assert_eq!(api.requests().len(), 4);
}

// @lat: [[tests#vercel-sandbox#A child waits, signals and keeps its exit code]]
#[tokio::test]
async fn a_child_waits_signals_and_keeps_its_exit_code() {
    let (api, sandbox) = sandbox_api(|request, _| {
        let waiting = request
            .query
            .iter()
            .any(|(k, v)| k == "wait" && v == "true");
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", CMD) => command_reply(None),
            ("POST", _) if request.body["signal"] == 9 => command_reply(Some(137)),
            ("POST", _) => command_reply(None),
            _ if waiting => command_reply(Some(137)),
            _ => command_reply(None),
        }
    })
    .await;
    let mut child = sandbox.command("sleep").spawn().await.unwrap();

    assert_eq!(child.try_wait().await.unwrap(), None);
    let get = api.last();
    assert_eq!(
        (get.method.as_str(), get.path.as_str()),
        ("GET", "/v2/sandboxes/sessions/sbx_1/cmd/cmd_1")
    );
    assert_eq!(
        get.query,
        query(&[("teamId", "team_123"), ("wait", "false")])
    );

    child.signal(Signal::Term).await.unwrap();
    let kill = api.last();
    assert_eq!(kill.path, "/v2/sandboxes/sessions/sbx_1/cmd/cmd_1/kill");
    assert_eq!(kill.body, json!({ "signal": 15 }));

    child.kill().await.unwrap();
    assert_eq!(api.last().body, json!({ "signal": 9 }));
    assert_eq!(child.info().exit_code, Some(137));
    let requests = api.requests().len();

    // A known exit is answered without a request.
    assert_eq!(child.wait().await.unwrap().code(), 137);
    assert_eq!(
        child.try_wait().await.unwrap().map(ExitStatus::code),
        Some(137)
    );
    child.signal(Signal::Hup).await.unwrap();
    child.kill().await.unwrap();
    assert_eq!(api.requests().len(), requests);

    // `wait` long-polls.
    let mut child = sandbox.command("sleep").spawn().await.unwrap();
    assert_eq!(child.wait().await.unwrap().code(), 137);
    assert_eq!(
        api.last().query,
        query(&[("teamId", "team_123"), ("wait", "true")])
    );

    // A reply about another command is refused.
    let (_api, sandbox) = sandbox_api(|request, _| match request.method.as_str() {
        "POST" => command_reply(None),
        _ => reply(200, command_json("cmd_9", "sbx_1", Some(0))),
    })
    .await;
    let mut child = sandbox.command("sleep").spawn().await.unwrap();
    let err = child.wait().await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");

    // Killing a command that has exited is not an error; the API answers
    // `404`, and a lookup confirms the exit.
    for (exit, ok) in [(Some(0), true), (None, false)] {
        let (api, sandbox) =
            sandbox_api(
                move |request, _| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", CMD) => command_reply(None),
                    ("POST", _) => reply(404, error_json("command_not_found_or_exited")),
                    _ => command_reply(exit),
                },
            )
            .await;
        let mut child = sandbox.command("sleep").spawn().await.unwrap();
        let result = child.start_kill().await;
        assert_eq!(result.is_ok(), ok, "{result:?}");
        assert_eq!(api.requests().len(), 4);
    }
}

// @lat: [[tests#vercel-sandbox#A stale response never clears an exit code]]
#[tokio::test]
async fn a_stale_response_never_clears_an_exit_code() {
    let (api, sandbox) = sandbox_api(|request, _| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", CMD) => command_reply(None),
            // Answered after the wait, with what was true when it was sent.
            ("POST", _) => {
                command_reply(None).after(tokio::time::sleep(Duration::from_millis(200)))
            }
            _ => command_reply(Some(143)),
        }
    })
    .await;
    let mut child = sandbox.command("sleep").spawn().await.unwrap();
    let signal = child.signal(Signal::Term);
    let wait = child.wait();
    let (signalled, waited) = tokio::join!(signal, wait);
    signalled.unwrap();
    assert_eq!(waited.unwrap().code(), 143);
    assert_eq!(api.requests().len(), 4);
    assert_eq!(child.info().exit_code, Some(143));
}

// @lat: [[tests#vercel-sandbox#Waiting retries broken reads]]
#[tokio::test]
async fn waiting_retries_broken_reads() {
    let timeout = || reply(504, error_json("timeout"));
    let cases: [(Vec<Reply>, Option<u16>, usize); 4] = [
        (
            vec![
                reply(502, error_json("bad_gateway")),
                command_reply(None).cut(),
            ],
            None,
            3,
        ),
        (
            vec![
                reply(410, error_json("sandbox_stream_closed")),
                reply(429, error_json("slow")),
            ],
            None,
            3,
        ),
        (vec![timeout(), timeout(), timeout()], Some(504), 3),
        (vec![reply(404, error_json("not_found"))], Some(404), 1),
    ];
    for (failures, error, waits) in cases {
        let failures = Mutex::new(failures.into_iter());
        let (api, sandbox) = sandbox_api(move |request, _| match request.method.as_str() {
            "POST" => command_reply(None),
            _ => failures
                .lock()
                .unwrap()
                .next()
                .unwrap_or_else(|| command_reply(Some(5))),
        })
        .await;
        let mut child = sandbox.command("sleep").spawn().await.unwrap();
        match (child.wait().await, error) {
            (Ok(status), None) => assert_eq!(status.code(), 5),
            (Err(err), Some(status)) => {
                assert_eq!(err.status().map(|s| s.as_u16()), Some(status));
            }
            (result, _) => panic!("{result:?}"),
        }
        assert_eq!(api.requests().len() - 2, waits, "{error:?}");
    }
}

// @lat: [[tests#vercel-sandbox#Waits and logs outlast silence cuts]]
#[tokio::test]
async fn waits_and_logs_outlast_silence_cuts() {
    // The first wait and logs request are each held open past the silence
    // cut and then broken. With no retries, they can be followed only
    // because a cut like that is not counted.
    let silence = Duration::from_millis(5_200);
    let (waits, logs) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let api =
        Api::start(
            move |request, n| match (request.method.as_str(), request.path.as_str()) {
                _ if n == 0 => reply(200, sandbox_json("sbx_1", "running")),
                ("POST", CMD) => command_reply(None),
                ("GET", LOGS) => match logs.fetch_add(1, Ordering::SeqCst) {
                    0 => stream(&[stdout(b"a")]).cut_after(silence),
                    _ => stream(&[stdout(b"ab")]),
                },
                _ => match waits.fetch_add(1, Ordering::SeqCst) {
                    0 => command_reply(None).cut().after(tokio::time::sleep(silence)),
                    _ => command_reply(Some(0)),
                },
            },
        )
        .await;
    // An error response is no cut, however long it took.
    let slow_error = Api::start(move |request, n| match request.method.as_str() {
        _ if n == 0 => reply(200, sandbox_json("sbx_1", "running")),
        "POST" => command_reply(None),
        _ => reply(504, error_json("gateway_timeout")).after(tokio::time::sleep(silence)),
    })
    .await;
    let followed = async {
        let client = builder(&api, &context(&[]))
            .retry(RetryPolicy::none())
            .build()
            .unwrap();
        let sandbox = client.get("preview").await.unwrap();
        let mut child = sandbox.command("sh").spawn().await.unwrap();
        let stdout = child.stdout.take().unwrap();
        let (status, output) = tokio::join!(child.wait(), read_all(stdout));
        assert_eq!(status.unwrap().code(), 0);
        assert_eq!(output.unwrap(), b"ab");
    };
    let failed = async {
        let client = builder(&slow_error, &context(&[]))
            .retry(RetryPolicy::none())
            .build()
            .unwrap();
        let sandbox = client.get("preview").await.unwrap();
        let mut child = sandbox.command("sh").spawn().await.unwrap();
        let err = child.wait().await.unwrap_err();
        assert_eq!(err.status().map(|s| s.as_u16()), Some(504), "{err}");
    };
    tokio::join!(followed, failed);
    assert_eq!(sent(&slow_error), [post(CMD), get(CMD_1)]);
    let mut sent = sent(&api);
    sent.sort();
    assert_eq!(
        sent,
        [get(CMD_1), get(CMD_1), get(LOGS), get(LOGS), post(CMD)]
    );
}

// @lat: [[tests#vercel-sandbox#Commands are listed and reattached]]
#[tokio::test]
async fn commands_are_listed_and_reattached() {
    let (api, sandbox) = sandbox_api(|request, _| match request.path.as_str() {
        CMD => {
            let mut sudo = command_json("cmd_2", "sbx_1", Some(0))["command"].clone();
            sudo["name"] = "setpriv".into();
            sudo["args"] = json!(["--pdeathsig", "KILL", "--", "sleep", "60"]);
            let mut plain = command_json("cmd_3", "sbx_1", Some(0))["command"].clone();
            plain["name"] = "setpriv".into();
            plain["args"] = json!(["--pdeathsig", "KILL"]);
            reply(
                200,
                json!({ "commands": [command_json("cmd_1", "sbx_1", None)["command"], sudo, plain] }),
            )
        }
        "/v2/sandboxes/sessions/sbx_1/cmd/a%2Fb" => {
            reply(200, command_json("a/b", "sbx_1", Some(1)))
        }
        _ => reply(404, error_json("not_found")),
    })
    .await;

    let children = sandbox.children().await.unwrap();
    let list = api.last();
    assert_eq!((list.method.as_str(), list.path.as_str()), ("GET", CMD));
    assert_eq!((list.query, list.body), (query(&TEAM), Value::Null));
    let ids: Vec<_> = children
        .iter()
        .map(|child| (child.id(), child.info().exit_code))
        .collect();
    assert_eq!(
        ids,
        [("cmd_1", None), ("cmd_2", Some(0)), ("cmd_3", Some(0))]
    );
    let commands: Vec<_> = children
        .iter()
        .map(|child| (child.info().name, child.info().args))
        .collect();
    let sleep = ("sleep".to_owned(), vec!["60".to_owned()]);
    let setpriv = (
        "setpriv".to_owned(),
        vec!["--pdeathsig".to_owned(), "KILL".to_owned()],
    );
    assert_eq!(commands, [sleep.clone(), sleep, setpriv]);
    let debug = format!("{:?}", children[1].info());
    assert!(
        debug.contains(r#"wire_argv: ["setpriv", "--pdeathsig", "KILL", "--", "sleep", "60"]"#),
        "{debug}"
    );

    let mut child = sandbox.child("a/b").await.unwrap();
    assert_eq!(
        api.last().query,
        query(&[("teamId", "team_123"), ("wait", "false")])
    );
    assert_eq!(child.wait().await.unwrap().code(), 1);
    let requests = api.requests().len();

    let session = sandbox.current_session().unwrap();
    assert_eq!(session.children().await.unwrap().len(), 3);
    let err = session.child("cmd_3").await.unwrap_err();
    assert!(err.is_not_found());
    assert!(is_invalid(&session.child("..").await.unwrap_err()));
    assert_eq!(api.requests().len(), requests + 2);
}

// --- output readers -----------------------------------------------------------

const LOGS: &str = "/v2/sandboxes/sessions/sbx_1/cmd/cmd_1/logs";

fn get(path: &str) -> (String, String) {
    ("GET".to_owned(), path.to_owned())
}

/// A sandbox that starts a command and answers each request for its logs
/// with the next of `logs`. Other requests find the command exited with 3.
async fn logs_api(logs: Vec<Reply>) -> (Api, vercel_sandbox::Sandbox) {
    let logs = Mutex::new(VecDeque::from(logs));
    sandbox_api(
        move |request, _| match (request.method.as_str(), request.path.as_str()) {
            ("POST", CMD) => command_reply(None),
            ("GET", LOGS) => logs
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| reply(404, error_json("not_found"))),
            _ => command_reply(Some(3)),
        },
    )
    .await
}

async fn read_all(mut reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await.map(|_| data)
}

// @lat: [[tests#vercel-sandbox#Output readers split one logs stream]]
#[tokio::test]
async fn output_readers_split_one_logs_stream() {
    let (api, sandbox) = logs_api(vec![stream(&[
        record(None),
        stdout(b"one\n"),
        stderr(b"warn \xff"),
        stdout(b""),
        stdout(b"two\nthr"),
        stderr(b"\n"),
        stdout(b"ee"),
        stdout(b"!"),
        record(Some(0)),
    ])])
    .await;
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let mut out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    // Piped output costs nothing until it is read.
    assert_eq!(sent(&api), [post(CMD)]);

    let mut line = String::new();
    out.read_line(&mut line).await.unwrap();
    assert_eq!(line, "one\n");
    let logs = api.last();
    assert_eq!(logs.query, query(&TEAM));
    assert_eq!(logs.headers["accept"], COMMAND_STREAM);
    assert_eq!(logs.headers["connection"], "close");

    // Stderr arrives through stdout's reads and its own, byte for byte.
    assert_eq!(read_all(err).await.unwrap(), b"warn \xff\n");

    // A read smaller than a chunk leaves the rest for the next read.
    let mut small = [0; 3];
    assert_eq!(out.read(&mut small).await.unwrap(), 3);
    assert_eq!(&small, b"two");
    assert_eq!(out.chunk().await.unwrap().unwrap(), &b"\nthr"[..]);
    let rest: Vec<Bytes> = out.into_stream().try_collect().await.unwrap();
    assert_eq!(rest, ["ee", "!"]);
    assert_eq!(sent(&api), [post(CMD), get(LOGS)]);

    // A command found by id is read from its first byte.
    let (_api, sandbox) = logs_api(vec![stream(&[stdout(b"old"), stderr(b"er")])]).await;
    let mut child = sandbox.child("cmd_1").await.unwrap();
    assert_eq!(read_all(child.stderr.take().unwrap()).await.unwrap(), b"er");
    assert_eq!(
        read_all(child.stdout.take().unwrap()).await.unwrap(),
        b"old"
    );
}

// @lat: [[tests#vercel-sandbox#A null or dropped output stream is discarded]]
#[tokio::test]
async fn a_null_or_dropped_output_stream_is_discarded() {
    let logs = || stream(&[stdout(b"out"), stderr(b"warn"), stdout(b"put")]);

    let (_api, sandbox) = logs_api(vec![logs()]).await;
    let mut command = sandbox.command("sh");
    let mut child = command.stdout(Stdio::null()).spawn().await.unwrap();
    assert!(child.stdout.is_none());
    assert_eq!(
        read_all(child.stderr.take().unwrap()).await.unwrap(),
        b"warn"
    );

    // With nothing piped, or nothing read, the logs are never requested.
    let (api, sandbox) = logs_api(vec![logs()]).await;
    let child = command.stderr(Stdio::null()).spawn().await.unwrap();
    assert!(child.stdout.is_none() && child.stderr.is_none());
    drop(sandbox.command("sh").spawn().await.unwrap());
    assert_eq!(api.requests().len(), 2);

    // Dropping one stream leaves the other readable.
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let mut out = child.stdout.take().unwrap();
    assert_eq!(out.chunk().await.unwrap().unwrap(), "out");
    drop(child.stderr.take());
    assert_eq!(read_all(out).await.unwrap(), b"put");
}

// @lat: [[tests#vercel-sandbox#Logs reconnect by byte offsets]]
#[tokio::test]
async fn logs_reconnect_by_byte_offsets() {
    let half_item = stdout(b"lost");
    let (api, sandbox) = logs_api(vec![
        stream(&[stdout(b"ab"), stderr(b"x"), stdout(b"cd")]).cut(),
        // Replayed in other chunks, then cut mid-item with nothing new.
        stream(&[stdout(b"abc"), half_item[..3].to_vec()]),
        stream(&[
            stdout(b"abcdef"),
            stderr(b"xy"),
            stream_error("sandbox_stream_closed"),
        ]),
        stream(&[stdout(b"abcdefg"), stderr(b"xyz")]),
    ])
    .await;
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    assert_eq!(read_all(out).await.unwrap(), b"abcdefg");
    assert_eq!(read_all(err).await.unwrap(), b"xyz");
    assert_eq!(
        sent(&api)[1..],
        [get(LOGS), get(LOGS), get(LOGS), get(LOGS)]
    );

    // Opening is retried like any read of a command.
    let (api, sandbox) = logs_api(vec![
        reply(502, error_json("bad_gateway")),
        reply(410, error_json("sandbox_stream_closed")),
        stream(&[stdout(b"ok")]),
    ])
    .await;
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    assert_eq!(read_all(child.stdout.take().unwrap()).await.unwrap(), b"ok");
    assert_eq!(sent(&api).len(), 4);
}

// @lat: [[tests#vercel-sandbox#A failed logs stream fails both readers]]
#[tokio::test]
async fn a_failed_logs_stream_fails_both_readers() {
    // Two reconnects without new output, then the failure is final.
    let (api, sandbox) = logs_api(vec![
        stream(&[stdout(b"a"), stderr(b"x")]).cut(),
        stream(&[stdout(b"a")]).cut(),
        stream(&[]).cut(),
    ])
    .await;
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let mut data = Vec::new();
    let failure = out.read_to_end(&mut data).await.unwrap_err();
    assert_eq!(data, b"a");
    let failure = failure.downcast::<Error>().unwrap();
    assert!(matches!(failure, Error::Http(_)), "{failure}");
    assert_eq!(sent(&api)[1..], [get(LOGS), get(LOGS), get(LOGS)]);

    // The other reader gets what arrived, then the failure; so do later reads.
    assert_eq!(err.chunk().await.unwrap().unwrap(), "x");
    for failure in [err.chunk().await, out.chunk().await] {
        let failure = failure.unwrap_err();
        assert!(matches!(failure, Error::Truncated(_)), "{failure}");
        assert!(failure.to_string().contains("output stream failed"));
    }
    let mut chunks = err.into_stream();
    assert!(chunks.try_next().await.is_err());
    assert!(chunks.try_next().await.unwrap().is_none());
    assert_eq!(sent(&api).len(), 4);

    // Failures that are answers are not retried.
    let other_type = reply(200, json!({}));
    let failures = [
        stream(&[stdout(b"a"), stream_error("sandbox_stopped")]),
        reply(410, error_json("sandbox_stopped")),
        reply(404, error_json("not_found")),
        other_type,
        stream(&[cbor::uint(7)]),
    ];
    for (i, failure) in failures.into_iter().enumerate() {
        let (api, sandbox) = logs_api(vec![failure]).await;
        let mut child = sandbox.command("sh").spawn().await.unwrap();
        let mut err = child.stderr.take().unwrap();
        let failure = err.chunk().await.unwrap_err();
        match i {
            0 => assert!(matches!(failure, Error::Stream { .. }), "{failure}"),
            1 => assert!(failure.is_session_gone(), "{failure}"),
            2 => assert!(failure.is_not_found(), "{failure}"),
            _ => assert!(matches!(failure, Error::UnexpectedResponse(_)), "{failure}"),
        }
        assert_eq!(sent(&api), [post(CMD), get(LOGS)], "{i}");
    }
}

// @lat: [[tests#vercel-sandbox#An idle reader does not strand the other]]
#[tokio::test]
async fn an_idle_reader_does_not_strand_the_other() {
    let release = Arc::new(tokio::sync::Notify::new());
    let held = release.clone();
    let (api, sandbox) = sandbox_api(move |request, _| match request.method.as_str() {
        "POST" => command_reply(None),
        _ => {
            let held = held.clone();
            stream(&[stderr(b"warn"), stdout(b"out")]).after(async move { held.notified().await })
        }
    })
    .await;
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());

    let reading = tokio::spawn(async move { err.chunk().await });
    tokio::task::yield_now().await;
    // Stdout is polled last, then left alone: its task still runs, but is
    // not reading it when the output arrives.
    assert!(tokio::time::timeout(DELAY, out.chunk()).await.is_err());
    release.notify_one();
    let warn = tokio::time::timeout(Duration::from_secs(5), reading)
        .await
        .expect("the stderr reader was never woken")
        .unwrap()
        .unwrap();
    assert_eq!(warn.unwrap(), "warn");
    assert_eq!(out.chunk().await.unwrap().unwrap(), "out");
    assert_eq!(sent(&api), [post(CMD), get(LOGS)]);
}

// @lat: [[tests#vercel-sandbox#Wait with output drains both streams]]
#[tokio::test]
async fn wait_with_output_drains_both_streams() {
    let logs = || stream(&[stdout(b"out"), stderr(b"warn"), stdout(b"put")]);
    let (api, sandbox) = logs_api(vec![logs(), logs()]).await;
    let child = sandbox.command("sh").spawn().await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(
        (output.status.code(), &output.stdout[..], &output.stderr[..]),
        (3, &b"output"[..], &b"warn"[..])
    );
    assert_eq!(
        sent(&api),
        [
            post(CMD),
            get(LOGS),
            get("/v2/sandboxes/sessions/sbx_1/cmd/cmd_1")
        ]
    );
    assert_eq!(
        api.last().query,
        query(&[("teamId", "team_123"), ("wait", "true")])
    );

    // A stream that was taken is the caller's, and empty in the output.
    let mut child = sandbox.command("sh").spawn().await.unwrap();
    let out = child.stdout.take().unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(
        (&output.stdout[..], &output.stderr[..]),
        (&b""[..], &b"warn"[..])
    );
    assert_eq!(read_all(out).await.unwrap(), b"output");
}

// @lat: [[tests#vercel-sandbox#Command futures are Send and 'static]]
#[tokio::test]
async fn command_futures_are_send_and_static() {
    let (_api, sandbox) =
        sandbox_api(
            |request, _| match (request.method.as_str(), request.path.as_str()) {
                ("POST", CMD) if request.body["wait"] == true => {
                    stream(&[record(None), record(Some(0))])
                }
                ("POST", CMD) => command_reply(None),
                ("POST", _) => command_reply(Some(137)),
                ("GET", CMD) => reply(200, json!({ "commands": [] })),
                ("GET", LOGS) => stream(&[stdout(b"out")]),
                _ => command_reply(Some(0)),
            },
        )
        .await;
    let session = sandbox.current_session().unwrap();
    let mut child = sandbox.command("sleep").spawn().await.unwrap();
    let mut reading = sandbox.command("sleep").spawn().await.unwrap();
    let mut stdout = reading.stdout.take().unwrap();
    let chunk = async move { stdout.chunk().await };
    let wait_with_output = reading.wait_with_output();

    fn shared<T: Send + Sync + 'static>() {}
    shared::<vercel_sandbox::Child>();
    shared::<vercel_sandbox::ChildStdin>();
    shared::<vercel_sandbox::ChildStdout>();
    shared::<vercel_sandbox::ChildStderr>();
    shared::<vercel_sandbox::OutputStream>();

    let command = sandbox.command("sh");
    let output = command.output();
    let status = command.status();
    let spawn = session.command("sh").spawn();
    let find = sandbox.child("cmd_1");
    let list = session.children();
    let try_wait = child.try_wait();
    let signal = child.signal(Signal::Int);
    let kill = child.kill();
    let wait = child.wait();
    drop((command, sandbox, session, child));

    tokio::spawn(output).await.unwrap().unwrap();
    tokio::spawn(status).await.unwrap().unwrap();
    tokio::spawn(spawn).await.unwrap().unwrap();
    tokio::spawn(find).await.unwrap().unwrap();
    tokio::spawn(list).await.unwrap().unwrap();
    tokio::spawn(try_wait).await.unwrap().unwrap();
    tokio::spawn(signal).await.unwrap().unwrap();
    tokio::spawn(kill).await.unwrap().unwrap();
    tokio::spawn(wait).await.unwrap().unwrap();
    tokio::spawn(chunk).await.unwrap().unwrap();
    tokio::spawn(wait_with_output).await.unwrap().unwrap();
}

const CMD_1: &str = "/v2/sandboxes/sessions/sbx_1/cmd/cmd_1";
const STDIN: &str = "/v2/sandboxes/sessions/sbx_1/cmd/cmd_1/stdin";

/// A sandbox whose commands run until waited for, then exit with 0, and
/// whose stdin requests `stdin` answers, given the body and how many came
/// before it.
async fn stdin_api(
    stdin: impl Fn(&Value, usize) -> Reply + Send + Sync + 'static,
) -> (Api, vercel_sandbox::Sandbox) {
    stdin_api_with(fast_retry(), stdin).await
}

/// [`stdin_api`] with the client's retry policy.
async fn stdin_api_with(
    retry: RetryPolicy,
    stdin: impl Fn(&Value, usize) -> Reply + Send + Sync + 'static,
) -> (Api, vercel_sandbox::Sandbox) {
    let count = AtomicUsize::new(0);
    let api = Api::start(move |request, n| {
        let waiting = request
            .query
            .iter()
            .any(|(k, v)| k == "wait" && v == "true");
        match (request.method.as_str(), request.path.as_str()) {
            _ if n == 0 => reply(200, sandbox_json("sbx_1", "running")),
            ("POST", STDIN) => stdin(&request.body, count.fetch_add(1, Ordering::SeqCst)),
            ("POST", CMD) => command_reply(None),
            ("POST", _) => command_reply(Some(137)),
            ("GET", LOGS) => stream(&[stdout(b"out")]),
            _ if waiting => command_reply(Some(0)),
            _ => command_reply(None),
        }
    })
    .await;
    let client = builder(&api, &context(&[])).retry(retry).build().unwrap();
    let sandbox = client.get("preview").await.unwrap();
    (api, sandbox)
}

/// Confirms every write in full; a probe finds nothing written.
fn confirm(body: &Value, _: usize) -> Reply {
    use base64::Engine as _;
    let offset = body["offset"].as_u64().unwrap_or(0);
    let written = body["data"].as_str().map_or(0, |data| {
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap()
            .len() as u64
    });
    reply(200, json!({ "bytesWritten": offset + written }))
}

fn b64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn stdin_bodies(api: &Api) -> Vec<Value> {
    api.requests()
        .into_iter()
        .filter(|request| request.path == STDIN)
        .map(|request| request.body)
        .collect()
}

async fn piped(sandbox: &vercel_sandbox::Sandbox) -> vercel_sandbox::Child {
    sandbox
        .command("cat")
        .stdin(Stdio::piped())
        .spawn()
        .await
        .unwrap()
}

/// The `Error` an `io::Error` from `ChildStdin` wraps.
fn stdin_error(err: std::io::Error) -> Error {
    *err.into_inner().unwrap().downcast::<Error>().unwrap()
}

// @lat: [[tests#vercel-sandbox#Stdin writes carry the confirmed offset]]
#[tokio::test]
async fn stdin_writes_carry_the_confirmed_offset() {
    let (api, sandbox) = stdin_api(|body, n| match n {
        // No count: the offset advances by what was sent.
        2 => reply(200, json!({})),
        _ => confirm(body, n),
    })
    .await;
    let child = sandbox.command("cat").spawn().await.unwrap();
    assert!(child.stdin.is_none());
    assert!(api.last().body.get("attachStdin").is_none());

    let mut child = piped(&sandbox).await;
    assert_eq!(api.last().body["attachStdin"], true);
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"hello").await.unwrap();
    assert_eq!(api.last().query, query(&TEAM));
    stdin.write_all(b"\xff\n").await.unwrap();
    let big = vec![b'x'; 600 * 1024];
    stdin.write_all(&big).await.unwrap();
    stdin.flush().await.unwrap();
    stdin.shutdown().await.unwrap();
    stdin.shutdown().await.unwrap();
    let late = stdin.write_all(b"late").await.unwrap_err();
    assert_eq!(late.kind(), std::io::ErrorKind::BrokenPipe);
    assert!(stdin_error(late).is_broken_pipe());

    let chunk = 512 * 1024;
    assert_eq!(
        stdin_bodies(&api),
        [
            json!({}),
            json!({ "data": b64(b"hello"), "offset": 0 }),
            json!({ "data": b64(b"\xff\n"), "offset": 5 }),
            json!({ "data": b64(&big[..chunk]), "offset": 7 }),
            json!({ "data": b64(&big[chunk..]), "offset": 7 + chunk }),
            json!({ "offset": 7 + big.len(), "close": true }),
        ]
    );
    // Closed already: waiting sends nothing for it.
    drop(stdin);
    child.wait().await.unwrap();
    assert_eq!(sent(&api).last().unwrap(), &get(CMD_1));
}

fn timeout_json(written: u64) -> Value {
    json!({ "error": { "code": "timeout", "message": "slow", "bytesWritten": written } })
}

// @lat: [[tests#vercel-sandbox#Stdin resends a write while that is safe]]
#[tokio::test]
async fn stdin_resends_a_write_while_that_is_safe() {
    let (api, sandbox) = stdin_api(|body, n| match n {
        0 => Reply {
            headers: vec![("retry-after", "0")],
            ..reply(429, error_json("rate_limited"))
        },
        2 => reply(502, error_json("bad_gateway")),
        // A slow reader: resent past the retry limit while it gains.
        3..=5 => reply(504, timeout_json(n as u64 - 2)),
        // Then twice without progress.
        7 | 8 => reply(504, timeout_json(4)),
        9 => reply(200, json!({ "bytesWritten": 6 })),
        _ => confirm(body, n),
    })
    .await;
    let mut child = piped(&sandbox).await;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"data").await.unwrap();
    let err = stdin_error(stdin.write_all(b"more").await.unwrap_err());
    assert_eq!(err.status(), Some(http::StatusCode::GATEWAY_TIMEOUT));
    assert!(!err.is_broken_pipe());
    // It may have been partly written: no more writes, but it still closes.
    let refused = stdin.write_all(b"again").await.unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::BrokenPipe);
    stdin.shutdown().await.unwrap();

    let data = json!({ "data": b64(b"data"), "offset": 0 });
    let more = json!({ "data": b64(b"more"), "offset": 4 });
    assert_eq!(
        stdin_bodies(&api),
        [
            json!({}),
            json!({}),
            data.clone(),
            data.clone(),
            data.clone(),
            data.clone(),
            data,
            more.clone(),
            more,
            json!({}),
            json!({ "offset": 6, "close": true }),
        ]
    );

    // Progress is not a failure: resent even with retries off.
    let (api, sandbox) = stdin_api_with(RetryPolicy::none(), |body, n| match n {
        1 | 2 => reply(504, timeout_json(n as u64)),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    stdin.write_all(b"data").await.unwrap();
    assert_eq!(stdin_bodies(&api).len(), 4);

    // Timeouts without progress count only in a row.
    let retry = fast_retry().with_max_retries(5);
    let (api, sandbox) = stdin_api_with(retry, |body, n| match n {
        1 | 3 => reply(504, timeout_json(0)),
        2 => reply(503, error_json("unavailable")),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    stdin.write_all(b"data").await.unwrap();
    assert_eq!(stdin_bodies(&api).len(), 5);
}

// @lat: [[tests#vercel-sandbox#A command that stops reading breaks the pipe]]
#[tokio::test]
async fn a_command_that_stops_reading_breaks_the_pipe() {
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => reply(404, error_json("command_not_found")),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let err = stdin.write_all(b"a").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    let err = stdin_error(err);
    let source = std::error::Error::source(&err).unwrap();
    let source = source.downcast_ref::<Box<Error>>().unwrap();
    assert_eq!(source.status(), Some(http::StatusCode::NOT_FOUND));
    // Nothing more is sent, and there is nothing to close.
    let again = stdin.write_all(b"b").await.unwrap_err();
    assert_eq!(again.kind(), std::io::ErrorKind::BrokenPipe);
    stdin.shutdown().await.unwrap();
    assert_eq!(stdin_bodies(&api).len(), 2);

    // A command started with stdin that no longer has it.
    let (_api, sandbox) =
        stdin_api(|_, _| reply(400, error_json("command_stdin_unavailable"))).await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let err = stdin.write_all(b"a").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

    // A session that stopped took the command with it.
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => reply(410, error_json("sandbox_stopped")),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let err = stdin.write_all(b"a").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    stdin.shutdown().await.unwrap();
    assert_eq!(stdin_bodies(&api).len(), 2);

    // A close whose response was lost, then the command exited.
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => reply(200, json!({ "bytesWritten": 0 })).cut(),
        2 => reply(404, error_json("command_not_found")),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    stdin.shutdown().await.unwrap();
    assert_eq!(stdin_bodies(&api).len(), 3);

    // A write rejected before it was applied leaves stdin usable.
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => reply(400, error_json("bad_request")),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let err = stdin_error(stdin.write_all(b"a").await.unwrap_err());
    assert_eq!(err.code(), Some("bad_request"));
    stdin.write_all(b"a").await.unwrap();
    let write = json!({ "data": b64(b"a"), "offset": 0 });
    assert_eq!(stdin_bodies(&api), [json!({}), write.clone(), write]);
}

// @lat: [[tests#vercel-sandbox#Waiting closes stdin left open]]
#[tokio::test]
async fn waiting_closes_stdin_left_open() {
    let (api, sandbox) = stdin_api(confirm).await;
    let since = |before: usize| sent(&api)[before..].to_vec();
    let closed = [post(STDIN), post(STDIN), get(CMD_1)];

    // Still in the child, or dropped: closed first, as tokio's wait does.
    let mut child = piped(&sandbox).await;
    let before = sent(&api).len();
    child.wait().await.unwrap();
    assert_eq!(since(before), closed);
    let mut child = piped(&sandbox).await;
    drop(child.stdin.take());
    let before = sent(&api).len();
    child.wait().await.unwrap();
    assert_eq!(since(before), closed);
    assert_eq!(
        stdin_bodies(&api)[2..],
        [json!({}), json!({ "offset": 0, "close": true })]
    );

    // Held elsewhere, or shut down already: left alone.
    let mut child = piped(&sandbox).await;
    let held = child.stdin.take();
    let before = sent(&api).len();
    child.wait().await.unwrap();
    assert_eq!(since(before), [get(CMD_1)]);
    drop(held);
    let mut child = piped(&sandbox).await;
    let mut stdin = child.stdin.take().unwrap();
    stdin.shutdown().await.unwrap();
    drop(stdin);
    let before = sent(&api).len();
    child.wait().await.unwrap();
    assert_eq!(since(before), [get(CMD_1)]);

    // Killing does not close it.
    let mut child = piped(&sandbox).await;
    let before = sent(&api).len();
    child.kill().await.unwrap();
    assert_eq!(since(before), [post(&format!("{CMD_1}/kill"))]);

    // Waiting for output closes it before reading, or `cat` would not end.
    let child = piped(&sandbox).await;
    let before = sent(&api).len();
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(output.stdout, b"out");
    assert_eq!(
        since(before),
        [post(STDIN), post(STDIN), get(LOGS), get(CMD_1)]
    );

    // A command found by id is not this handle's to close unless written to.
    let mut child = sandbox.child("cmd_1").await.unwrap();
    assert!(child.stdin.is_some());
    let before = sent(&api).len();
    child.wait().await.unwrap();
    assert_eq!(since(before), [get(CMD_1)]);
    let mut child = sandbox.child("cmd_1").await.unwrap();
    child.stdin.as_mut().unwrap().write_all(b"x").await.unwrap();
    let before = sent(&api).len();
    child.wait().await.unwrap();
    // The write found the offset, so the close needs no probe.
    assert_eq!(since(before), [post(STDIN), get(CMD_1)]);
}

// @lat: [[tests#vercel-sandbox#Stdin of a command found by id may not exist]]
#[tokio::test]
async fn stdin_of_a_command_found_by_id_may_not_exist() {
    let (api, sandbox) =
        stdin_api(|_, _| reply(400, error_json("command_stdin_unavailable"))).await;
    let mut child = sandbox.child("cmd_1").await.unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Not a pipe that broke: it never had stdin, so input was not lost.
    let err = stdin.write_all(b"x").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    let err = stdin_error(err);
    assert!(!err.is_broken_pipe());
    assert_eq!(err.code(), Some("command_stdin_unavailable"));
    // Nothing to close.
    stdin.shutdown().await.unwrap();
    assert_eq!(stdin_bodies(&api), [json!({}), json!({})]);
}

// @lat: [[tests#vercel-sandbox#A cancelled write still completes]]
#[tokio::test]
async fn a_cancelled_write_still_completes() {
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => confirm(body, n).after(tokio::time::sleep(DELAY)),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let cancelled = tokio::time::timeout(DELAY / 4, stdin.write_all(b"abc")).await;
    assert!(cancelled.is_err());
    // The next write finishes the one in flight, then sends its own.
    stdin.write_all(b"def").await.unwrap();
    assert_eq!(
        stdin_bodies(&api),
        [
            json!({}),
            json!({ "data": b64(b"abc"), "offset": 0 }),
            json!({ "data": b64(b"def"), "offset": 3 }),
        ]
    );

    // Dropped with a write in flight, its outcome is unknown: the close asks.
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => confirm(body, n).after(tokio::time::sleep(DELAY)),
        2 => reply(200, json!({ "bytesWritten": 3 })),
        _ => confirm(body, n),
    })
    .await;
    let mut child = piped(&sandbox).await;
    let mut stdin = child.stdin.take().unwrap();
    let cancelled = tokio::time::timeout(DELAY / 4, stdin.write_all(b"abc")).await;
    assert!(cancelled.is_err());
    drop(stdin);
    child.wait().await.unwrap();
    assert_eq!(
        stdin_bodies(&api),
        [
            json!({}),
            json!({ "data": b64(b"abc"), "offset": 0 }),
            json!({}),
            json!({ "offset": 3, "close": true }),
        ]
    );
    // An abandoned write that fails is reported by the next call, here the
    // close, which a second call then sends.
    let (api, sandbox) = stdin_api(|body, n| match n {
        1 => reply(400, error_json("bad_request")).after(tokio::time::sleep(DELAY)),
        _ => confirm(body, n),
    })
    .await;
    let mut stdin = piped(&sandbox).await.stdin.take().unwrap();
    let cancelled = tokio::time::timeout(DELAY / 4, stdin.write_all(b"abc")).await;
    assert!(cancelled.is_err());
    let err = stdin_error(stdin.shutdown().await.unwrap_err());
    assert_eq!(err.code(), Some("bad_request"));
    stdin.shutdown().await.unwrap();
    assert_eq!(
        stdin_bodies(&api),
        [
            json!({}),
            json!({ "data": b64(b"abc"), "offset": 0 }),
            json!({ "offset": 0, "close": true }),
        ]
    );
}

const FS_READ: &str = "/v2/sandboxes/sessions/sbx_1/fs/read";
const FS_WRITE: &str = "/v2/sandboxes/sessions/sbx_1/fs/write";
const FS_MKDIR: &str = "/v2/sandboxes/sessions/sbx_1/fs/mkdir";

/// A `200` of raw file bytes.
fn file_reply(data: &[u8]) -> Reply {
    Reply {
        status: 200,
        headers: vec![("content-type", "application/octet-stream")],
        body: data.to_vec(),
        cut: None,
        wait: None,
    }
}

/// The files and directories in a gzip-compressed tar archive: name, mode
/// and contents, a directory's name ending with a slash.
fn untar(gz: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    use std::io::Read;
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .read_to_end(&mut tar)
        .unwrap();
    let field = |block: &[u8], range: std::ops::Range<usize>| {
        String::from_utf8(block[range].to_vec())
            .unwrap()
            .trim_end_matches('\0')
            .to_owned()
    };
    let mut files = Vec::new();
    let mut pax_path = None;
    let mut at = 0;
    while tar[at..at + 512].iter().any(|&b| b != 0) {
        let block = &tar[at..at + 512];
        let size = usize::from_str_radix(&field(block, 124..136), 8).unwrap();
        let mode = u32::from_str_radix(&field(block, 100..108), 8).unwrap();
        let data = tar[at + 512..at + 512 + size].to_vec();
        match block[156] {
            b'x' => {
                let records = String::from_utf8(data).unwrap();
                let (_, record) = records.split_once(' ').unwrap();
                let path = record.strip_prefix("path=").unwrap().trim_end_matches('\n');
                pax_path = Some(path.to_owned());
            }
            b'0' | b'5' => {
                let name = pax_path.take().unwrap_or_else(|| field(block, 0..100));
                files.push((name, mode, data));
            }
            other => panic!("unexpected entry type {other}"),
        }
        at += 512 + size.div_ceil(512) * 512;
    }
    assert!(tar[at..].iter().all(|&b| b == 0) && tar.len() - at >= 1024);
    files
}

/// A running sandbox whose file requests `files` answers.
async fn fs_api(
    files: impl Fn(&Recorded, usize) -> Reply + Send + Sync + 'static,
) -> (Api, vercel_sandbox::Sandbox) {
    sandbox_api(files).await
}

// @lat: [[tests#vercel-sandbox#Files are read as raw bytes]]
#[tokio::test]
async fn files_are_read_as_raw_bytes() {
    let data: Vec<u8> = (0..=255).cycle().take(200_000).collect();
    let served = data.clone();
    let (api, sandbox) = fs_api(move |request, _| match request.path.as_str() {
        FS_READ => file_reply(&served),
        _ => reply(404, error_json("not_found")),
    })
    .await;
    let fs = sandbox.fs();
    assert_eq!(fs.read("/etc/data").await.unwrap(), data);
    let read = api.last();
    assert_eq!(read.method, "POST");
    assert_eq!(read.body, json!({ "path": "/etc/data" }));
    assert_eq!(read.query, query(&TEAM));

    let mut file = fs.with_current_dir("/tmp").open("data").await.unwrap();
    let mut streamed = Vec::new();
    file.read_to_end(&mut streamed).await.unwrap();
    assert_eq!(streamed, data);
    assert_eq!(api.last().body, json!({ "path": "data", "cwd": "/tmp" }));
    fs.with_current_dir("sub").read("data").await.unwrap();
    let relative = json!({ "path": "data", "cwd": "/vercel/sandbox/sub" });
    assert_eq!(api.last().body, relative);

    let err = fs.read_to_string("data").await.unwrap_err();
    assert!(matches!(err, Error::InvalidUtf8(_)), "{err:?}");
}

// @lat: [[tests#vercel-sandbox#Missing files are not found]]
#[tokio::test]
async fn missing_files_are_not_found() {
    let (_api, sandbox) = fs_api(|request, _| match request.path.as_str() {
        FS_READ => reply(400, error_json("file_not_found")),
        FS_MKDIR => reply(500, error_json("ENOENT")),
        _ => reply(400, error_json("bad_request")),
    })
    .await;
    let fs = sandbox.fs();
    assert!(fs.read("nope").await.unwrap_err().is_not_found());
    assert!(fs.create_dir("a/b").await.unwrap_err().is_not_found());
    let err = fs.write("x", "y").await.unwrap_err();
    assert!(!err.is_not_found(), "{err:?}");
}

// @lat: [[tests#vercel-sandbox#Directories are made with one request]]
#[tokio::test]
async fn directories_are_made_with_one_request() {
    let (api, sandbox) = fs_api(|_, _| reply(200, json!({}))).await;
    let fs = sandbox.fs();
    fs.create_dir("src").await.unwrap();
    fs.with_current_dir("/tmp")
        .create_dir_all("a/b")
        .await
        .unwrap();
    let bodies: Vec<_> = api.requests()[1..].iter().map(|r| r.body.clone()).collect();
    assert_eq!(
        bodies,
        [
            json!({ "path": "src", "recursive": false }),
            json!({ "path": "a/b", "cwd": "/tmp", "recursive": true }),
        ]
    );
    assert_eq!(sent(&api), [post(FS_MKDIR), post(FS_MKDIR)]);
}

// @lat: [[tests#vercel-sandbox#A failed create_dir is not retried]]
#[tokio::test]
async fn a_failed_create_dir_is_not_retried() {
    let (api, sandbox) = fs_api(|_, _| reply(503, error_json("unavailable"))).await;
    let fs = sandbox.fs();
    fs.create_dir("src").await.unwrap_err();
    assert_eq!(sent(&api), [post(FS_MKDIR)]);
    fs.create_dir_all("src").await.unwrap_err();
    assert_eq!(sent(&api), vec![post(FS_MKDIR); 4]);
}

// @lat: [[tests#vercel-sandbox#Writes send one gzip tar archive]]
#[tokio::test]
async fn writes_send_one_gzip_tar_archive() {
    let (api, sandbox) = fs_api(|_, _| reply(200, json!({}))).await;
    let fs = sandbox.fs();
    fs.write("notes/a.txt", "hello").await.unwrap();
    let write = api.last();
    assert_eq!(write.path, FS_WRITE);
    assert_eq!(write.query, query(&TEAM));
    assert_eq!(write.headers["content-type"], "application/gzip");
    assert_eq!(write.headers["x-cwd"], "/");
    assert_eq!(
        untar(&write.raw),
        [(
            "vercel/sandbox/notes/a.txt".to_owned(),
            0o644,
            b"hello".to_vec()
        )]
    );

    let long = format!("/tmp/{}/é", "d".repeat(120));
    fs.with_current_dir("sub")
        .write_files()
        .file("../run.txt", "a")
        .file_with_mode("/opt/run.sh", "#!/bin/sh\n", 0o755)
        .file(long.as_str(), Bytes::new())
        .await
        .unwrap();
    assert_eq!(
        untar(&api.last().raw),
        [
            ("vercel/sandbox/run.txt".to_owned(), 0o644, b"a".to_vec()),
            ("opt/run.sh".to_owned(), 0o755, b"#!/bin/sh\n".to_vec()),
            (long.trim_start_matches('/').to_owned(), 0o644, Vec::new()),
        ]
    );

    let before = api.requests().len();
    fs.write_files().await.unwrap();
    let mode = fs.write_files().file_with_mode("x", "", 0o1777).await;
    assert!(is_invalid(&mode.unwrap_err()));
    assert!(is_invalid(&fs.write("/", "").await.unwrap_err()));
    assert_eq!(api.requests().len(), before);

    // The session's cwd wins over one the sandbox reports for itself, as
    // the server resolves reads against the session's.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => {
            let mut sandbox = sandbox_json("sbx_1", "running");
            sandbox["sandbox"]["cwd"] = json!("/sandbox-cwd");
            sandbox["session"]["cwd"] = json!("/work");
            reply(200, sandbox)
        }
        _ => reply(200, json!({})),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox.fs().write("a", "b").await.unwrap();
    assert_eq!(untar(&api.last().raw)[0].0, "work/a");

    // With no cwd known, reads and mkdir send the one writes fall back to.
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" => {
            let mut sandbox = sandbox_json("sbx_1", "running");
            sandbox["sandbox"].as_object_mut().unwrap().remove("cwd");
            sandbox["session"].as_object_mut().unwrap().remove("cwd");
            reply(200, sandbox)
        }
        _ => reply(200, json!({})),
    })
    .await;
    let fs = client(&api).get("preview").await.unwrap().fs();
    fs.write("a", "b").await.unwrap();
    assert_eq!(untar(&api.last().raw)[0].0, "vercel/sandbox/a");
    fs.create_dir("d").await.unwrap();
    let mkdir = json!({ "path": "d", "cwd": "/vercel/sandbox", "recursive": false });
    assert_eq!(api.last().body, mkdir);
}

// @lat: [[tests#vercel-sandbox#A reader is written with its declared size]]
#[tokio::test]
async fn a_reader_is_written_with_its_declared_size() {
    let (api, sandbox) = fs_api(|_, _| reply(200, json!({}))).await;
    let fs = sandbox.fs();
    let data: Vec<u8> = (0..=255).cycle().take(300_000).collect();
    let reader = std::io::Cursor::new(data.clone());
    fs.write_from("/tmp/big", data.len() as u64, reader)
        .await
        .unwrap();
    assert_eq!(
        untar(&api.last().raw),
        [("tmp/big".to_owned(), 0o644, data)]
    );

    for (len, body, message) in [
        (
            10,
            &b"12345"[..],
            "the reader ended after 5 of the declared 10 bytes",
        ),
        (
            3,
            b"12345",
            "the reader yielded more than the declared 3 bytes",
        ),
    ] {
        let err = fs.write_from("f", len, body).await.unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        assert!(err.to_string().contains(message), "{err}");
    }
}

// @lat: [[tests#vercel-sandbox#A failed write returns the API error]]
#[tokio::test]
async fn a_failed_write_returns_the_api_error() {
    let (_api, sandbox) = fs_api(|_, _| reply(403, error_json("forbidden"))).await;
    let body: &[u8] = b"abcd";
    let err = sandbox.fs().write_from("f", 4, body).await.unwrap_err();
    assert_eq!(err.code(), Some("forbidden"));
    let err = sandbox.fs().write("f", "abcd").await.unwrap_err();
    assert_eq!(err.code(), Some("forbidden"));
}

// @lat: [[tests#vercel-sandbox#Uploads and downloads stream local files]]
#[tokio::test]
async fn uploads_and_downloads_stream_local_files() {
    let data: Vec<u8> = (0..=255).cycle().take(150_000).collect();
    let served = data.clone();
    let (api, sandbox) = fs_api(move |request, _| match request.path.as_str() {
        FS_READ if request.body["path"] == "missing" => reply(404, error_json("not_found")),
        FS_READ => file_reply(&served),
        _ => reply(200, json!({})),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("script.sh");
    std::fs::write(&local, &data).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o750)).unwrap();
    }
    let fs = sandbox.fs();
    assert_eq!(
        fs.upload(&local, "bin/script.sh").await.unwrap(),
        data.len() as u64
    );
    let mode = if cfg!(unix) { 0o750 } else { 0o644 };
    assert_eq!(
        untar(&api.last().raw),
        [(
            "vercel/sandbox/bin/script.sh".to_owned(),
            mode,
            data.clone()
        )]
    );

    let copy = dir.path().join("copy");
    assert_eq!(fs.download("/x", &copy).await.unwrap(), data.len() as u64);
    assert_eq!(std::fs::read(&copy).unwrap(), data);

    let untouched = dir.path().join("untouched");
    assert!(
        fs.download("missing", &untouched)
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(!untouched.exists());
    let err = fs.upload(dir.path().join("absent"), "x").await.unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err:?}");
}

// @lat: [[tests#vercel-sandbox#File calls resume a stopped sandbox]]
#[tokio::test]
async fn file_calls_resume_a_stopped_sandbox() {
    let api = Api::start(|request, n| match (n, request.path.as_str()) {
        (0, _) => reply(200, sandbox_json("sbx_1", "running")),
        (_, "/v2/sandboxes/sessions/sbx_1/fs/write") => reply(410, error_json("sandbox_stopped")),
        (_, "/v2/sandboxes/preview") => {
            let mut resumed = sandbox_json("sbx_2", "running");
            resumed["session"]["cwd"] = json!("/work");
            reply(200, resumed)
        }
        _ => reply(200, json!({})),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox.fs().write("a", "b").await.unwrap();
    let paths: Vec<_> = api.requests()[1..].iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths,
        [
            FS_WRITE,
            "/v2/sandboxes/preview",
            "/v2/sandboxes/sessions/sbx_2/fs/write",
        ]
    );
    let written = untar(&api.last().raw);
    assert_eq!(written[0].0, "work/a");
    assert_eq!(written[0].2, b"b");
}

// @lat: [[tests#vercel-sandbox#Stalled transfers time out]]
#[tokio::test]
async fn stalled_transfers_time_out() {
    let api = Api::start(move |request, n| match n {
        0 => reply(200, sandbox_json("sbx_1", "running")),
        _ if request.path == FS_READ => {
            file_reply(b"late").after(tokio::time::sleep(Duration::from_secs(5)))
        }
        _ => reply(200, json!({})).after(tokio::time::sleep(Duration::from_secs(5))),
    })
    .await;
    let client = builder(&api, &context(&[]))
        .timeout(Duration::from_millis(200))
        .retry(RetryPolicy::none())
        .build()
        .unwrap();
    let fs = client.get("preview").await.unwrap().fs();
    let started = std::time::Instant::now();
    let err = fs.read("f").await.unwrap_err();
    assert!(
        matches!(err, Error::Timeout(_)) && err.is_timeout(),
        "{err:?}"
    );
    let err = fs.write("f", "data").await.unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

// @lat: [[tests#vercel-sandbox#File futures are Send and static]]
#[tokio::test]
async fn file_futures_are_send_and_static() {
    let (_api, sandbox) = fs_api(|request, _| match request.path.as_str() {
        FS_READ => file_reply(b"text"),
        _ => reply(200, json!({})),
    })
    .await;
    fn shared<T: Send + Sync + 'static>() {}
    shared::<vercel_sandbox::Fs>();
    shared::<vercel_sandbox::File>();
    shared::<vercel_sandbox::WriteFiles>();

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, b"x").unwrap();
    let fs = sandbox.current_session().unwrap().fs();
    let path = String::from("f");
    let read = fs.read(&path);
    let text = fs.read_to_string(&path);
    let open = fs.open(&path);
    let write = fs.write(&path, "x");
    let files = fs.write_files().file(&path, "x").into_future();
    let mkdir = fs.create_dir(&path);
    let mkdirs = fs.create_dir_all(&path);
    let write_from = fs.write_from(&path, 1, std::io::Cursor::new(b"x".to_vec()));
    let upload = fs.upload(&local, &path);
    let download = fs.download(&path, dir.path().join("g"));
    drop((fs, sandbox, path, local));

    tokio::spawn(read).await.unwrap().unwrap();
    tokio::spawn(text).await.unwrap().unwrap();
    tokio::spawn(open).await.unwrap().unwrap();
    tokio::spawn(write).await.unwrap().unwrap();
    tokio::spawn(files).await.unwrap().unwrap();
    tokio::spawn(mkdir).await.unwrap().unwrap();
    tokio::spawn(mkdirs).await.unwrap().unwrap();
    tokio::spawn(write_from).await.unwrap().unwrap();
    tokio::spawn(upload).await.unwrap().unwrap();
    tokio::spawn(download).await.unwrap().unwrap();
}

fn github_policy() -> CustomNetworkPolicy {
    CustomNetworkPolicy::new().allow("registry.npmjs.org").rule(
        "api.github.com",
        NetworkRule::inject_headers([("authorization", "Bearer ghp_secret")])
            .when(RequestMatch::new().path(Matcher::starts_with("/repos/"))),
    )
}

fn github_policy_json() -> Value {
    json!({
        "allow": {
            "registry.npmjs.org": [],
            "api.github.com": [{
                "match": { "path": { "startsWith": "/repos/" } },
                "transform": [{ "headers": { "authorization": "Bearer ghp_secret" } }],
            }],
        },
    })
}

/// The redacted shape the API reports for [`github_policy`].
fn github_readback() -> Value {
    json!({
        "mode": "custom",
        "allowedDomains": ["registry.npmjs.org", "api.github.com"],
        "injectionRules": [{
            "domain": "api.github.com",
            "headerNames": ["authorization"],
            "matchDimensions": ["path"],
        }],
    })
}

fn custom_info(info: Option<NetworkPolicyInfo>) -> CustomNetworkPolicyInfo {
    match info {
        Some(NetworkPolicyInfo::Custom(custom)) => custom,
        other => panic!("not a custom policy: {other:?}"),
    }
}

// @lat: [[tests#vercel-sandbox#Network policies are sent and read back]]
#[tokio::test]
async fn network_policies_are_sent_and_read_back() {
    let api = Api::start(|_, _| {
        let mut response = sandbox_json("sbx_1", "running");
        response["session"]["networkPolicy"] = github_readback();
        reply(200, response)
    })
    .await;
    let sandboxes = client(&api);

    let sandbox = sandboxes
        .create()
        .network_policy(github_policy())
        .await
        .unwrap();
    assert_eq!(api.last().body["networkPolicy"], github_policy_json());
    // The sandbox reports no policy of its own, so it takes the session's.
    let info = sandbox.info();
    let policy = custom_info(info.network_policy.clone());
    assert_eq!(
        policy.allowed_domains,
        ["registry.npmjs.org", "api.github.com"]
    );
    assert_eq!(policy.header_rules[0].header_names, ["authorization"]);
    assert_eq!(info.network_policy, info.session.unwrap().network_policy);

    sandboxes
        .fork("base")
        .network_policy(NetworkPolicy::AllowAll)
        .await
        .unwrap();
    assert_eq!(
        api.last().body["networkPolicy"],
        json!({ "mode": "allow-all" })
    );

    // Saved on a stopped sandbox without a live step; the sandbox's own
    // policy is the one it reports.
    let stopped = Api::start(|request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", "stopped")),
        _ => reply(
            200,
            json!({ "sandbox": {
                "name": "preview", "currentSessionId": "sbx_1", "networkPolicy": { "mode": "deny-all" },
            } }),
        ),
    })
    .await;
    let sandbox = client(&stopped).get("preview").await.unwrap();
    let info = sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap();
    assert_eq!(stopped.requests().len(), 2);
    assert_eq!(
        stopped.last().body,
        json!({ "networkPolicy": { "mode": "deny-all" } })
    );
    assert_eq!(info.network_policy, Some(NetworkPolicyInfo::DenyAll));

    // Invalid policies fail before anything is sent, on every builder.
    let invalid = || {
        CustomNetworkPolicy::new().rule(
            "example.com",
            NetworkRule::respond(
                ProxyResponse::new(StatusCode::NO_CONTENT).body("text/plain", "x"),
            ),
        )
    };
    let gone = Api::start(|_, _| reply(404, error_json("not_found"))).await;
    let before = api.requests().len();
    let errors = [
        sandboxes
            .create()
            .network_policy(invalid())
            .await
            .unwrap_err(),
        sandboxes
            .fork("base")
            .network_policy(invalid())
            .await
            .unwrap_err(),
        client(&gone)
            .get_or_create("preview")
            .network_policy(invalid())
            .await
            .unwrap_err(),
        sandbox
            .update()
            .network_policy(invalid())
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(is_invalid(&err), "{err}");
    }
    assert_eq!(api.requests().len(), before);
    assert_eq!(stopped.requests().len(), 2);
    assert_eq!(gone.requests().len(), 1);

    // Secrets stay out of `Debug`.
    let debug = format!("{:?}", sandboxes.create().network_policy(github_policy()));
    assert!(
        debug.contains("authorization") && !debug.contains("ghp_secret"),
        "{debug}"
    );

    // A policy this version cannot read leaves the rest of the response
    // readable.
    let api = Api::start(|_, _| {
        let mut response = sandbox_json("sbx_1", "running");
        response["session"]["networkPolicy"] = json!({ "mode": "allow-some" });
        reply(200, response)
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    assert_eq!(
        sandbox.info().network_policy,
        Some(NetworkPolicyInfo::Unknown)
    );
}

/// A sandbox whose session has `status` (none if `None`), answering the
/// live policy POST with `policy` and the `PATCH` with only the sandbox.
async fn update_api(status: Option<&'static str>, policy: u16) -> Api {
    Api::start(move |request, _| match request.method.as_str() {
        "GET" => {
            let mut response = sandbox_json("sbx_1", status.unwrap_or("running"));
            if status.is_none() {
                response["session"]
                    .as_object_mut()
                    .unwrap()
                    .remove("status");
            }
            reply(200, response)
        }
        "POST" if request.path.ends_with("/extend-timeout") => {
            let mut session = session_json("sbx_1", "running");
            session["timeout"] = json!(900_000);
            reply(200, json!({ "session": session }))
        }
        "POST" if policy == 200 => {
            let mut session = session_json("sbx_1", "running");
            session["timeout"] = json!(900_000);
            session["networkPolicy"] = json!({ "mode": "deny-all" });
            reply(200, json!({ "session": session }))
        }
        "POST" => reply(policy, error_json("policy_failed")),
        _ => reply(
            200,
            json!({ "sandbox": { "name": "preview", "currentSessionId": "sbx_1" } }),
        ),
    })
    .await
}

/// The requests after the initial `GET`.
fn sent_after_get(api: &Api) -> Vec<String> {
    api.requests()
        .iter()
        .skip(1)
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

// @lat: [[tests#vercel-sandbox#Update applies a network policy to the live session first]]
#[tokio::test]
async fn update_applies_a_network_policy_to_the_live_session_first() {
    let api = update_api(Some("running"), 200).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let info = sandbox
        .update()
        .execution_time_limit(Duration::from_secs(900))
        .network_policy(NetworkPolicy::DenyAll)
        .tag("env", "prod")
        .await
        .unwrap();
    assert_eq!(
        sent_after_get(&api),
        [
            "POST /v2/sandboxes/sessions/sbx_1/extend-timeout",
            "POST /v2/sandboxes/sessions/sbx_1/network-policy",
            "PATCH /v2/sandboxes/preview",
        ]
    );
    let requests = api.requests();
    assert_eq!(requests[2].query, query(&TEAM));
    assert_eq!(requests[2].body, json!({ "mode": "deny-all" }));
    assert_eq!(
        requests[3].body,
        json!({ "timeout": 900_000, "networkPolicy": { "mode": "deny-all" }, "tags": { "env": "prod" } })
    );
    // The PATCH response leaves the session out: the live one is kept.
    let session = info.session.unwrap();
    assert_eq!(session.network_policy, Some(NetworkPolicyInfo::DenyAll));
    assert_eq!(session.execution_time_limit, Some(Duration::from_secs(900)));
    assert_eq!(
        sandbox.current_session().unwrap().info().network_policy,
        Some(NetworkPolicyInfo::DenyAll)
    );

    // Only a session that is running or may yet run gets the live change.
    for (status, live) in [
        (Some("pending"), true),
        (Some("snapshotting"), true),
        (None, true),
        (Some("stopping"), false),
        (Some("stopped"), false),
        (Some("failed"), false),
        (Some("aborted"), false),
    ] {
        let api = update_api(status, 200).await;
        let sandbox = client(&api).get("preview").await.unwrap();
        sandbox
            .update()
            .network_policy(NetworkPolicy::DenyAll)
            .await
            .unwrap();
        let expected: &[&str] = if live {
            &[
                "POST /v2/sandboxes/sessions/sbx_1/network-policy",
                "PATCH /v2/sandboxes/preview",
            ]
        } else {
            &["PATCH /v2/sandboxes/preview"]
        };
        assert_eq!(sent_after_get(&api), expected, "{status:?}");
    }

    // A listed handle has no session: the sandbox's status decides, and the
    // policy goes to its current session.
    for (status, live) in [("running", true), ("stopped", false)] {
        let api = Api::start(move |request, _| match request.method.as_str() {
            "GET" => reply(
                200,
                json!({
                    "sandboxes": [{ "name": "preview", "currentSessionId": "sbx_1", "status": status }],
                    "pagination": { "count": 1, "next": null },
                }),
            ),
            "POST" => reply(200, json!({ "session": session_json("sbx_1", "running") })),
            _ => reply(
                200,
                json!({ "sandbox": { "name": "preview", "currentSessionId": "sbx_1", "status": status } }),
            ),
        })
        .await;
        let page = client(&api).list().await.unwrap();
        let sandbox = &page.sandboxes[0];
        assert!(sandbox.info().session.is_none());
        sandbox
            .update()
            .network_policy(NetworkPolicy::DenyAll)
            .await
            .unwrap();
        let expected: &[&str] = if live {
            &[
                "POST /v2/sandboxes/sessions/sbx_1/network-policy",
                "PATCH /v2/sandboxes/preview",
            ]
        } else {
            &["PATCH /v2/sandboxes/preview"]
        };
        assert_eq!(sent_after_get(&api), expected, "{status}");
    }

    // A failed live change saves nothing, even when the session has ended
    // since it was fetched, and the sandbox is not resumed; a transient
    // failure is retried first.
    for (status, attempts) in [(500, 3), (403, 1), (410, 1)] {
        let api = update_api(Some("running"), status).await;
        let sandbox = client(&api).get("preview").await.unwrap();
        let err = sandbox
            .update()
            .network_policy(NetworkPolicy::DenyAll)
            .tag("env", "prod")
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("policy_failed"));
        assert_eq!(
            sent_after_get(&api),
            vec!["POST /v2/sandboxes/sessions/sbx_1/network-policy"; attempts],
            "{status}"
        );
    }
}

/// A sandbox remembered with session `sbx_1` in `cached` status, whose
/// `PATCH` reply names session `current` in `status`. A live policy POST
/// to `sbx_1` before the `PATCH` succeeds; the one after it is answered
/// with `post`.
async fn recheck_api(
    cached: &'static str,
    current: &'static str,
    status: &'static str,
    post: u16,
) -> Api {
    Api::start(move |request, _| match request.method.as_str() {
        "GET" => reply(200, sandbox_json("sbx_1", cached)),
        "POST" => {
            let id = request.path.split('/').nth(4).unwrap().to_owned();
            if post == 200 || (cached == "running" && id == "sbx_1") {
                let mut session = session_json(&id, "running");
                session["networkPolicy"] = json!({ "mode": "deny-all" });
                reply(200, json!({ "session": session }))
            } else {
                reply(post, error_json("policy_failed"))
            }
        }
        _ => reply(
            200,
            json!({ "sandbox": { "name": "preview", "currentSessionId": current, "status": status } }),
        ),
    })
    .await
}

// @lat: [[tests#vercel-sandbox#Update applies a network policy to a session the save missed]]
#[tokio::test]
async fn update_applies_a_network_policy_to_a_session_the_save_missed() {
    // The handle thought the session had stopped, but it is running.
    let api = recheck_api("stopped", "sbx_1", "running", 200).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let info = sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap();
    assert_eq!(
        sent_after_get(&api),
        [
            "PATCH /v2/sandboxes/preview",
            "POST /v2/sandboxes/sessions/sbx_1/network-policy",
        ]
    );
    assert_eq!(api.last().body, json!({ "mode": "deny-all" }));
    assert_eq!(info, sandbox.info());
    let session = info.session.unwrap();
    assert_eq!(session.network_policy, Some(NetworkPolicyInfo::DenyAll));

    // Another session started before the save.
    let api = recheck_api("running", "sbx_2", "running", 200).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let info = sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap();
    assert_eq!(
        sent_after_get(&api),
        [
            "POST /v2/sandboxes/sessions/sbx_1/network-policy",
            "PATCH /v2/sandboxes/preview",
            "POST /v2/sandboxes/sessions/sbx_2/network-policy",
        ]
    );
    assert_eq!(info.session.unwrap().id, "sbx_2");

    // A current session that has ended, or ends before the POST, starts
    // nothing that could miss the saved policy.
    let api = recheck_api("stopped", "sbx_1", "stopped", 200).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap();
    assert_eq!(sent_after_get(&api), ["PATCH /v2/sandboxes/preview"]);
    let api = recheck_api("stopped", "sbx_1", "running", 410).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap();
    assert_eq!(api.requests().len(), 3);

    // Any other failure is returned, though the change was saved.
    let api = recheck_api("stopped", "sbx_1", "running", 403).await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let err = sandbox
        .update()
        .network_policy(NetworkPolicy::DenyAll)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some("policy_failed"));
    assert_eq!(
        sent_after_get(&api),
        [
            "PATCH /v2/sandboxes/preview",
            "POST /v2/sandboxes/sessions/sbx_1/network-policy",
        ]
    );
    assert_eq!(sandbox.info().status, Some(Status::Running));
}

// @lat: [[tests#vercel-sandbox#A session's network policy changes only that session]]
#[tokio::test]
async fn a_sessions_network_policy_changes_only_that_session() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "GET" if request.path.contains("/sessions/") => session_reply("sbx_2", "running"),
        "GET" => reply(200, sandbox_json("sbx_1", "running")),
        _ if request.path.contains("/sbx_1/") => {
            let mut session = session_json("sbx_1", "running");
            session["networkPolicy"] = github_readback();
            reply(200, json!({ "session": session }))
        }
        _ => session_reply("sbx_1", "running"),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();
    let session = sandbox.current_session().unwrap();

    let update = session.clone().update_network_policy(github_policy());
    let info = tokio::spawn(update).await.unwrap().unwrap();
    let post = api.last();
    assert_eq!(
        (post.method.as_str(), post.path.as_str()),
        ("POST", "/v2/sandboxes/sessions/sbx_1/network-policy")
    );
    assert_eq!(
        (post.query, post.body),
        (query(&TEAM), github_policy_json())
    );
    let policy = custom_info(info.network_policy);
    assert_eq!(policy.header_rules[0].domain, "api.github.com");
    assert_eq!(
        session.info().network_policy,
        Some(NetworkPolicyInfo::Custom(policy))
    );
    // The sandbox's saved policy is untouched; nothing else was sent.
    assert_eq!(sandbox.info().network_policy, None);
    assert_eq!(api.requests().len(), 2);

    // An invalid policy sends nothing; a reply about another session is
    // refused.
    let err = session
        .update_network_policy(CustomNetworkPolicy::new().rule("a", NetworkRule::transform([])))
        .await
        .unwrap_err();
    assert!(is_invalid(&err), "{err}");
    assert_eq!(api.requests().len(), 2);
    let other = sandboxes.session("sbx_2").await.unwrap();
    let err = other
        .update_network_policy(NetworkPolicy::AllowAll)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err}");
}

/// A finished run that printed `out` and `err` and exited with `code`.
fn ran(out: &[u8], err: &[u8], code: u64) -> Reply {
    stream(&[record(None), stdout(out), stderr(err), record(Some(code))])
}

/// The program and arguments of the last command run.
fn last_command(api: &Api) -> (String, Vec<String>) {
    let body = api.last().body;
    let args = body["args"].as_array().unwrap().iter();
    let args = args.map(|arg| arg.as_str().unwrap().to_owned()).collect();
    (body["command"].as_str().unwrap().to_owned(), args)
}

/// For the Python helper, `python3 -I -S -c <program>` and then the call's
/// name and paths.
fn python_args(api: &Api) -> Vec<String> {
    let (program, args) = last_command(api);
    assert_eq!(
        (program.as_str(), &args[..3]),
        ("python3", &["-I", "-S", "-c"].map(String::from)[..])
    );
    args[4..].to_vec()
}

// @lat: [[tests#vercel-sandbox#Command-backed file calls run one command each]]
#[tokio::test]
async fn command_backed_file_calls_run_one_command_each() {
    let (api, sandbox) = sandbox_api(|request, _| {
        let op = request.body["args"][4].as_str().unwrap_or_default();
        match request.body["command"].as_str().unwrap() {
            "stat" => ran(b"41ed 4096 1000 1001 10 20\n", b"", 0),
            "python3" if op == "read_dir" => ran(b"f\0b\0d\0a\0l\0.hidden\0", b"", 0),
            "python3" if op == "copy" => ran(b"12", b"", 0),
            _ => ran(b"", b"", 0),
        }
    })
    .await;
    let fs = sandbox.fs();

    let meta = fs.metadata("d").await.unwrap();
    assert!(meta.is_dir() && !meta.is_file());
    assert_eq!((meta.len(), meta.uid(), meta.gid()), (4096, 1000, 1001));
    assert_eq!(meta.permissions().mode(), 0o755);
    assert_eq!(
        meta.modified().unwrap(),
        UNIX_EPOCH + Duration::from_secs(20)
    );
    assert_eq!(
        api.last().body,
        json!({
            "command": "stat",
            "args": ["-L", "-c", "%f %s %u %g %X %Y", "--", "d"],
            "env": { "LC_ALL": "C" },
            "sudo": false,
            "wait": true,
            "logs": true,
        })
    );
    fs.symlink_metadata("-l").await.unwrap();
    let stat = ["-c", "%f %s %u %g %X %Y", "--", "-l"];
    assert_eq!(
        last_command(&api),
        ("stat".to_owned(), stat.map(String::from).to_vec())
    );
    assert!(fs.try_exists("d").await.unwrap());
    fs.metadata("-").await.unwrap();
    assert_eq!(last_command(&api).1.last().unwrap(), "./-");

    let mut list = fs.read_dir("dir").await.unwrap();
    let mut entries = Vec::new();
    while let Some(entry) = list.next_entry().await.unwrap() {
        entries.push(entry);
    }
    let listed: Vec<_> = entries.iter().map(|e| (e.file_name(), e.path())).collect();
    let listed: Vec<_> = listed
        .iter()
        .map(|(name, path)| (*name, path.as_str()))
        .collect();
    assert_eq!(
        listed,
        [("b", "dir/b"), ("a", "dir/a"), (".hidden", "dir/.hidden")]
    );
    assert!(entries[1].file_type().is_dir() && entries[2].file_type().is_symlink());
    assert_eq!(python_args(&api), ["read_dir", "dir"]);

    let ran = |program: &str, args: &[&str]| {
        assert_eq!(
            last_command(&api),
            (
                program.to_owned(),
                args.iter().map(|a| a.to_string()).collect::<Vec<_>>()
            )
        );
    };
    fs.remove_file("x").await.unwrap();
    ran("rm", &["--", "x"]);
    fs.remove_dir("x").await.unwrap();
    ran("rmdir", &["--", "x"]);
    fs.rename("a", "b").await.unwrap();
    ran("mv", &["-T", "--", "a", "b"]);
    let setuid = vercel_sandbox::Permissions::from_mode(0o4755);
    fs.set_permissions("x", setuid).await.unwrap();
    ran("chmod", &["--", "04755", "x"]);

    fs.remove_dir_all("x").await.unwrap();
    assert_eq!(python_args(&api), ["remove_dir_all", "x"]);
    assert_eq!(fs.copy("a", "b").await.unwrap(), 12);
    assert_eq!(python_args(&api), ["copy", "a", "b"]);

    // A `with_current_dir` directory is where the command runs.
    fs.with_current_dir("/work").remove_file("x").await.unwrap();
    assert_eq!(api.last().body["cwd"], "/work");

    // Empty paths are refused before anything is sent.
    let before = api.requests().len();
    assert!(is_invalid(&fs.remove_file("").await.unwrap_err()));
    assert!(is_invalid(&fs.rename("a", "").await.unwrap_err()));
    assert!(is_invalid(&fs.copy("", "b").await.unwrap_err()));
    assert!(is_invalid(&fs.metadata("").await.unwrap_err()));
    assert!(is_invalid(&fs.read_dir("").await.unwrap_err()));
    assert_eq!(api.requests().len(), before);

    // The futures own what they need.
    fn shared<T: Send + Sync + 'static>() {}
    shared::<vercel_sandbox::Metadata>();
    shared::<vercel_sandbox::ReadDir>();
    let fs = sandbox.current_session().unwrap().fs();
    let path = String::from("p");
    let exists = fs.try_exists(&path);
    let meta = fs.metadata(&path);
    let link = fs.symlink_metadata(&path);
    let list = fs.read_dir(&path);
    let removes = [
        fs.remove_file(&path),
        fs.remove_dir(&path),
        fs.remove_dir_all(&path),
    ];
    let rename = fs.rename(&path, &path);
    let copy = fs.copy(&path, &path);
    let chmod = fs.set_permissions(&path, setuid);
    drop((fs, sandbox, path));
    assert!(tokio::spawn(exists).await.unwrap().unwrap());
    tokio::spawn(meta).await.unwrap().unwrap();
    tokio::spawn(link).await.unwrap().unwrap();
    tokio::spawn(list).await.unwrap().unwrap();
    for remove in removes {
        tokio::spawn(remove).await.unwrap().unwrap();
    }
    tokio::spawn(rename).await.unwrap().unwrap();
    tokio::spawn(copy).await.unwrap().unwrap();
    tokio::spawn(chmod).await.unwrap().unwrap();
}

// @lat: [[tests#vercel-sandbox#File failures are told apart as std reports them]]
#[tokio::test]
async fn file_failures_are_told_apart_as_std_reports_them() {
    let (_api, sandbox) = sandbox_api(|request, _| match request.path.as_str() {
        FS_MKDIR => {
            let message = match request.body["path"].as_str().unwrap() {
                "d" => "error creating directory: /tmp/t/d: File exists",
                _ => "error creating directory: No such file or directory",
            };
            reply(
                400,
                json!({ "error": { "code": "file_error", "message": message } }),
            )
        }
        _ => match request.body["command"].as_str().unwrap() {
            "rm" => ran(
                b"",
                b"rm: cannot remove 'x': No such file or directory\n",
                1,
            ),
            "rmdir" => ran(
                b"",
                b"rmdir: failed to remove 'd': Directory not empty\n",
                1,
            ),
            "stat" if request.body["args"][4] == "nope" => ran(
                b"",
                b"stat: cannot statx 'nope': No such file or directory\n",
                1,
            ),
            "stat" if request.body["args"][4] == "f/x" => {
                ran(b"", b"stat: cannot statx 'f/x': Not a directory\n", 1)
            }
            "stat" if request.body["args"][4] == "gone" => reply(404, error_json("not_found")),
            "stat" => ran(b"garbage\n", b"", 0),
            _ => ran(b"", b"", 2),
        },
    })
    .await;
    let fs = sandbox.fs();
    use std::io::ErrorKind;

    let err = fs.remove_file("x").await.unwrap_err();
    assert!(err.is_not_found());
    assert_eq!(err.io_error_kind(), Some(ErrorKind::NotFound));
    assert!(
        matches!(
            err,
            Error::Fs {
                op: "remove_file",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        "remove_file failed: rm: cannot remove 'x': No such file or directory"
    );

    let err = fs.remove_dir("d").await.unwrap_err();
    assert!(!err.is_not_found());
    assert_eq!(err.io_error_kind(), Some(ErrorKind::DirectoryNotEmpty));

    assert!(!fs.try_exists("nope").await.unwrap());
    assert!(fs.metadata("nope").await.unwrap_err().is_not_found());
    let err = fs.try_exists("f/x").await.unwrap_err();
    assert_eq!(err.io_error_kind(), Some(ErrorKind::NotADirectory));
    let err = fs.metadata("f").await.unwrap_err();
    assert!(matches!(err, Error::UnexpectedResponse(_)), "{err:?}");
    // A session that is not found is an error, not a missing file.
    let err = fs.try_exists("gone").await.unwrap_err();
    assert_eq!(err.status(), Some(http::StatusCode::NOT_FOUND));

    // With nothing on stderr the exit status is the message.
    let err = fs.rename("a", "b").await.unwrap_err();
    assert_eq!(err.io_error_kind(), Some(ErrorKind::Other));
    assert!(
        err.to_string().ends_with("exited with exit status: 2"),
        "{err}"
    );

    // A native call's `file_error` is read the same way.
    let err = fs.create_dir("d").await.unwrap_err();
    assert_eq!(err.io_error_kind(), Some(ErrorKind::AlreadyExists));
    assert!(
        matches!(err, Error::Api(_)) && !err.is_not_found(),
        "{err:?}"
    );
    let err = fs.create_dir("a/b").await.unwrap_err();
    assert!(err.is_not_found(), "{err:?}");
    let other = Error::InvalidInput("x".into());
    assert_eq!(other.io_error_kind(), None);
}

// @lat: [[tests#vercel-sandbox#Command-backed file calls resolve cwd per attempt]]
#[tokio::test]
async fn command_backed_file_calls_resolve_cwd_per_attempt() {
    let api = Api::start(|request, n| match request.method.as_str() {
        "GET" if n > 0 => {
            let mut sandbox = sandbox_json("sbx_2", "running");
            sandbox["session"]["cwd"] = json!("/app");
            reply(200, sandbox)
        }
        "GET" => {
            let mut sandbox = sandbox_json("sbx_1", "running");
            sandbox["sandbox"].as_object_mut().unwrap().remove("cwd");
            sandbox["session"].as_object_mut().unwrap().remove("cwd");
            reply(200, sandbox)
        }
        _ if request.path.contains("/sbx_1/") => reply(410, error_json("sandbox_stopped")),
        _ => ran(b"", b"", 0),
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    sandbox.fs().remove_file("x").await.unwrap();
    let commands: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| (r.path, r.body.get("cwd").cloned()))
        .collect();
    assert_eq!(
        commands,
        [
            (
                "/v2/sandboxes/sessions/sbx_1/cmd".to_owned(),
                Some(json!("/vercel/sandbox"))
            ),
            ("/v2/sandboxes/sessions/sbx_2/cmd".to_owned(), None),
        ]
    );
}

// --- users ---------------------------------------------------------------------

/// The arguments of a command run as a user, without the helper's source:
/// `-I -S -c`, then the helper's operation, the user, the directory and the
/// rest.
fn helper_args(body: &Value) -> Vec<String> {
    assert_eq!(body["sudo"], true);
    let mut args: Vec<String> = body["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap().to_owned())
        .collect();
    match body["command"].as_str() {
        Some("setpriv") => {
            assert_eq!(args[..4], ["--pdeathsig", "KILL", "--", "python3"]);
            args.drain(..4);
        }
        command => assert_eq!(command, Some("python3")),
    }
    assert_eq!(args[..3], ["-I", "-S", "-c"]);
    assert!(args[3].contains("def place("), "{}", args[3]);
    [&args[..3], &args[4..]].concat()
}

/// `getent passwd <name>` answered for `known` accounts, homed in `/home`;
/// `None` for any other request.
fn getent(request: &Recorded, known: &[&str]) -> Option<Reply> {
    if request.body["command"] != "getent" {
        return None;
    }
    assert_eq!(request.body["args"][0], "passwd");
    let name = request.body["args"][1].as_str().unwrap();
    Some(match known.contains(&name) {
        true => {
            let entry = format!("{name}:x:1001:1001::/home/{name}:/bin/bash\n");
            ran(entry.as_bytes(), b"", 0)
        }
        false => ran(b"", b"", 2),
    })
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

// @lat: [[tests#vercel-sandbox#User commands run through the helper]]
#[tokio::test]
async fn user_commands_run_through_the_helper() {
    let first = Mutex::new(None);
    let (api, sandbox) = sandbox_api(move |request, _| {
        if let Some(reply) = getent(request, &["alice", "carol"]) {
            return reply;
        }
        let args = request.body["args"].to_string();
        let first = first
            .lock()
            .unwrap()
            .get_or_insert(request.body.clone())
            .clone();
        match request.method.as_str() {
            // The first command, as sent.
            "GET" => {
                let mut listed = command_json("cmd_1", "sbx_1", Some(0))["command"].clone();
                listed["name"] = first["command"].clone();
                listed["args"] = first["args"].clone();
                reply(200, json!({ "commands": [listed] }))
            }
            _ if args.contains("\"carol\"") => ran(b"", b"carol: no\n", 2),
            _ => ran(b"ok", b"", 0),
        }
    })
    .await;

    let alice = sandbox.user("alice").unwrap();
    assert_eq!(alice.name(), "alice");
    let output = alice
        .command("ls")
        .arg("-l")
        .env("HOME", "/x")
        .env("A", "1")
        .current_dir("w")
        .kill_after(Duration::from_millis(1500))
        .output()
        .await
        .unwrap();
    assert_eq!(output.stdout, b"ok");
    let run = api.last().body;
    assert_eq!(
        helper_args(&run),
        strings(&[
            "-I",
            "-S",
            "-c",
            "run",
            "alice",
            "/home/alice/w",
            "ls",
            "-l"
        ])
    );
    let mut rest = run.as_object().unwrap().clone();
    rest.remove("args");
    assert_eq!(
        Value::Object(rest),
        json!({
            "command": "python3",
            "env": { "VERCEL_SANDBOX_USER_HOME": "/x", "A": "1" },
            "sudo": true,
            "timeout": 1500,
            "wait": true,
            "logs": true,
        })
    );

    // As root, it is a plain `sudo` command.
    alice
        .command("ls")
        .env("HOME", "/x")
        .sudo(true)
        .status()
        .await
        .unwrap();
    assert_eq!(
        api.last().body,
        json!({
            "command": "setpriv",
            "args": ["--pdeathsig", "KILL", "--", "ls"],
            "env": { "HOME": "/x" },
            "sudo": true,
            "wait": true,
            "logs": true,
        })
    );

    let bob = sandbox.user("bob").unwrap();
    let err = bob.command("true").output().await.unwrap_err();
    assert!(
        matches!(&err, Error::NoSuchUser { name } if name == "bob"),
        "{err:?}"
    );
    let err = bob.command("true").status().await.unwrap_err();
    assert!(matches!(err, Error::NoSuchUser { .. }), "{err:?}");
    let carol = sandbox.user("carol").unwrap();
    assert_eq!(carol.command("true").status().await.unwrap().code(), 2);
    let output = carol.command("true").output().await.unwrap();
    assert_eq!(output.stderr, b"carol: no\n");

    let children = sandbox.children().await.unwrap();
    let info = children[0].info();
    let given = strings(&["-l"]);
    assert_eq!((info.name.as_str(), info.args), ("ls", given));
    assert_eq!(info.cwd, "/home/alice/w");

    let before = api.requests().len();
    for name in ["", "Alice", "9a", "a b", &"a".repeat(33)] {
        assert!(is_invalid(&sandbox.user(name).unwrap_err()), "{name:?}");
        assert!(is_invalid(&sandbox.create_user(name).await.unwrap_err()));
    }
    assert_eq!(api.requests().len(), before);
}

// @lat: [[tests#vercel-sandbox#Users are looked up once per session]]
#[tokio::test]
async fn users_are_looked_up_once_per_session() {
    let api = Api::start(|request, n| {
        if request.method == "GET" {
            let session = if n == 0 { "sbx_1" } else { "sbx_2" };
            return reply(200, sandbox_json(session, "running"));
        }
        let stopped = request.path.contains("/sbx_1/") && request.body["args"][0] == "-I";
        if let Some(reply) = getent(request, &["alice"]) {
            return reply;
        }
        match stopped && request.body["args"][6] == "/home/alice/again" {
            true => reply(410, error_json("sandbox_stopped")),
            false => ran(b"", b"", 0),
        }
    })
    .await;
    let sandbox = client(&api).get("preview").await.unwrap();
    let alice = sandbox.user("alice").unwrap();
    alice.command("ls").status().await.unwrap();
    alice.fs().remove_file("x").await.unwrap();
    assert_eq!(alice.home_dir().await.unwrap(), "/home/alice");
    let commands: Vec<_> = api.requests()[1..]
        .iter()
        .map(|r| r.body["command"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(commands, ["getent", "python3", "python3"]);
    assert_eq!(api.requests()[1].body["sudo"], false);

    // A resumed session is looked up again.
    let before = api.requests().len();
    alice
        .command("ls")
        .current_dir("again")
        .status()
        .await
        .unwrap();
    let sent: Vec<_> = api.requests()[before..]
        .iter()
        .map(|r| {
            (
                r.path.clone(),
                r.body["command"].as_str().map(str::to_owned),
            )
        })
        .collect();
    let in_new = |command: &str| {
        (
            "/v2/sandboxes/sessions/sbx_2/cmd".to_owned(),
            Some(command.to_owned()),
        )
    };
    assert_eq!(sent[0].1.as_deref(), Some("python3"));
    assert_eq!(
        sent[sent.len() - 2..],
        [in_new("getent"), in_new("python3")]
    );

    // A missing account fails every call, and nothing else is sent.
    let dave = sandbox.user("dave").unwrap();
    let before = api.requests().len();
    let missing = |err: Error| matches!(&err, Error::NoSuchUser { name } if name == "dave");
    assert!(missing(dave.command("ls").output().await.unwrap_err()));
    assert!(missing(dave.command("ls").spawn().await.unwrap_err()));
    assert!(missing(dave.fs().read("f").await.unwrap_err()));
    assert!(missing(dave.fs().write("f", "x").await.unwrap_err()));
    assert!(missing(dave.home_dir().await.unwrap_err()));
    let sent: Vec<_> = api.requests()[before..]
        .iter()
        .map(|r| r.body["command"].clone())
        .collect();
    assert_eq!(sent, vec![json!("getent"); 5]);
}

// @lat: [[tests#vercel-sandbox#A user's staged upload is removed if never placed]]
#[tokio::test]
async fn a_users_staged_upload_is_removed_if_never_placed() {
    let uploads = Mutex::new(0);
    let (api, sandbox) = sandbox_api(move |request, _| {
        if let Some(reply) = getent(request, &["alice"]) {
            return reply;
        }
        match (request.path.as_str(), request.body["command"].as_str()) {
            (FS_WRITE, _) => {
                let mut uploads = uploads.lock().unwrap();
                *uploads += 1;
                match *uploads {
                    1 => reply(500, error_json("internal_error")),
                    _ => reply(200, json!({})),
                }
            }
            (_, Some("setpriv")) if request.body["args"][3] == "python3" => {
                reply(500, error_json("internal_error"))
            }
            _ => ran(b"", b"", 0),
        }
    })
    .await;
    let fs = sandbox.user("alice").unwrap().fs();
    for _ in 0..2 {
        fs.write("a", "1").await.unwrap_err();
        let requests = api.requests();
        let upload = requests.iter().rfind(|r| r.path == FS_WRITE).unwrap();
        let staging = format!("/{}", untar(&upload.raw)[0].0.strip_suffix('/').unwrap());
        let rm = requests.last().unwrap();
        assert_eq!(
            (&rm.body["command"], &rm.body["args"], &rm.body["sudo"]),
            (
                &json!("setpriv"),
                &json!(["--pdeathsig", "KILL", "--", "rm", "-rf", "--", staging]),
                &json!(true)
            )
        );
    }
    let sent: Vec<_> = sent(&api).into_iter().map(|(_, path)| path).collect();
    assert_eq!(sent, [CMD, FS_WRITE, CMD, FS_WRITE, CMD, CMD]);
}

// @lat: [[tests#vercel-sandbox#Users are created with useradd]]
#[tokio::test]
async fn users_are_created_with_useradd() {
    let (api, sandbox) = sandbox_api(|request, _| {
        let name = request.body["args"].as_array().unwrap().last().unwrap();
        match (request.body["command"].as_str(), name.as_str()) {
            (Some("getent"), Some("bob")) => ran(b"bob:x:1001:1001::/home/bob:/bin/bash\n", b"", 0),
            (Some("getent"), _) => ran(b"", b"", 2),
            (_, Some("alice")) => ran(b"", b"", 0),
            (_, Some("bob")) => ran(b"", b"useradd: user 'bob' already exists\n", 9),
            (_, Some("staff")) => ran(b"", b"useradd: group staff exists\n", 9),
            _ => ran(
                b"",
                b"useradd: cannot lock /etc/passwd; try again later.\n",
                10,
            ),
        }
    })
    .await;
    let alice = sandbox.create_user("alice").await.unwrap();
    assert_eq!(alice.name(), "alice");
    assert_eq!(
        api.last().body,
        json!({
            "command": "setpriv",
            "args": [
                "--pdeathsig", "KILL", "--",
                "useradd", "--create-home", "--user-group", "--shell", "/bin/bash", "--", "alice",
            ],
            "env": { "LC_ALL": "C" },
            "sudo": true,
            "wait": true,
            "logs": true,
        })
    );
    let err = sandbox.create_user("bob").await.unwrap_err();
    assert!(
        matches!(&err, Error::UserExists { name } if name == "bob"),
        "{err:?}"
    );
    let err = sandbox.create_user("staff").await.unwrap_err();
    assert!(
        matches!(&err, Error::Fs { op: "create_user", message, .. } if message.contains("group staff exists")),
        "{err:?}"
    );
    let session = sandbox.current_session().unwrap();
    let err = session.create_user("carol").await.unwrap_err();
    assert!(
        matches!(&err, Error::Fs { op: "create_user", message, .. } if message.contains("cannot lock")),
        "{err:?}"
    );
}

// @lat: [[tests#vercel-sandbox#User file calls run as the user]]
#[tokio::test]
async fn user_file_calls_run_as_the_user() {
    let opened = Arc::new(Mutex::new(String::new()));
    let spawned = opened.clone();
    let (api, sandbox) = sandbox_api(move |request, _| {
        if let Some(reply) = getent(request, &["alice"]) {
            return reply;
        }
        let args = request.body["args"].as_array().cloned().unwrap_or_default();
        let last = args.last().and_then(Value::as_str).unwrap_or_default();
        let streamed = request
            .query
            .iter()
            .any(|(k, v)| k == "wait" && v == "true");
        let missing = spawned.lock().unwrap().as_str() == "missing";
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", FS_WRITE) => reply(200, json!({})),
            ("POST", CMD) if !streamed => {
                *spawned.lock().unwrap() = last.to_owned();
                command_reply(None)
            }
            ("POST", CMD) if last == "missing" => {
                ran(b"", b"cat: missing: No such file or directory\n", 1)
            }
            ("POST", CMD) if last == "/root/x" => {
                ran(b"", b"write: /root/x: Permission denied\n", 1)
            }
            ("POST", CMD) if args.iter().any(|arg| arg == "cat") => ran(b"data", b"", 0),
            ("POST", CMD) => ran(b"", b"", 0),
            ("GET", LOGS) if missing => {
                stream(&[stderr(b"cat: missing: No such file or directory\n")])
            }
            ("GET", LOGS) => stream(&[stdout(b"stre"), stdout(b"amed")]),
            ("GET", CMD_1) => command_reply(Some(if missing { 1 } else { 0 })),
            _ => reply(404, error_json("not_found")),
        }
    })
    .await;
    let fs = sandbox.user("alice").unwrap().fs();

    assert_eq!(fs.read("f").await.unwrap(), b"data");
    assert_eq!(
        helper_args(&api.last().body),
        strings(&[
            "-I",
            "-S",
            "-c",
            "run",
            "alice",
            "/home/alice",
            "cat",
            "--",
            "f"
        ])
    );
    assert_eq!(api.last().body["env"], json!({ "LC_ALL": "C" }));
    assert!(fs.read("missing").await.unwrap_err().is_not_found());

    fs.with_current_dir("w")
        .create_dir_all("a/b")
        .await
        .unwrap();
    assert_eq!(
        helper_args(&api.last().body)[3..],
        strings(&["run", "alice", "/home/alice/w", "mkdir", "-p", "--", "a/b"])
    );
    fs.remove_file("x").await.unwrap();
    assert_eq!(
        helper_args(&api.last().body)[3..],
        strings(&["run", "alice", "/home/alice", "rm", "--", "x"])
    );

    fs.write_files()
        .file("a/x", "1")
        .file_with_mode("/abs/y", "2", 0o755)
        .await
        .unwrap();
    let requests = api.requests();
    let [upload, place] = &requests[requests.len() - 2..] else {
        unreachable!()
    };
    assert_eq!(upload.path, FS_WRITE);
    let files = untar(&upload.raw);
    let staging = files[0].0.strip_suffix('/').unwrap().to_owned();
    assert!(staging.starts_with("tmp/vercel-upload-"), "{staging}");
    assert_eq!(
        files,
        [
            (format!("{staging}/"), 0o700, vec![]),
            (format!("{staging}/0"), 0o644, b"1".to_vec()),
            (format!("{staging}/1"), 0o755, b"2".to_vec()),
        ]
    );
    let staging = format!("/{staging}");
    assert_eq!(
        helper_args(&place.body)[3..],
        strings(&[
            "place",
            "alice",
            "/home/alice",
            &staging,
            "/home/alice/a/x",
            "/abs/y"
        ])
    );
    assert_eq!(place.body["env"], json!({ "LC_ALL": "C" }));
    fs.write("./b/../c/", "z").await.unwrap();
    assert_eq!(
        helper_args(&api.last().body)[7..],
        strings(&["/home/alice/c"])
    );
    let before = api.requests().len();
    let err = fs.write("/", "z").await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert_eq!(api.requests().len(), before);
    let err = fs.write("/root/x", "y").await.unwrap_err();
    assert_eq!(
        err.io_error_kind(),
        Some(std::io::ErrorKind::PermissionDenied)
    );

    let mut file = fs.open("f").await.unwrap();
    assert_eq!(read_all(&mut file).await.unwrap(), b"streamed");
    let spawn = api
        .requests()
        .into_iter()
        .rfind(|r| r.method == "POST" && r.path == CMD)
        .unwrap();
    assert_eq!(
        helper_args(&spawn.body)[3..],
        strings(&["run", "alice", "/home/alice", "cat", "--", "f"])
    );
    let err = fs.open("missing").await.map(drop).unwrap_err();
    assert!(err.is_not_found(), "{err:?}");
    assert_eq!(opened.lock().unwrap().as_str(), "missing");
}
