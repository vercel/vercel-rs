//! The Sandbox client against a scripted local Sandbox API.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::TryStreamExt;
use http::HeaderMap;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use vercel_core::credentials::ProjectCredentials;
use vercel_core::{Context, RetryPolicy};
use vercel_drives::MountMode;
use vercel_sandbox::{Error, SandboxClient, SortBy, SortOrder, Status, StopReason};

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    /// The path as sent, still percent-encoded.
    path: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Value,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string(),
    }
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
                        let body = body.collect().await.unwrap().to_bytes();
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
                        };
                        let n = {
                            let mut recorded = recorded.lock().unwrap();
                            recorded.push(request.clone());
                            recorded.len() - 1
                        };
                        let reply = handler(&request, n);
                        let mut response = Response::builder()
                            .status(reply.status)
                            .header("content-type", "application/json");
                        for (name, value) in reply.headers {
                            response = response.header(name, value);
                        }
                        let response = response.body(Full::new(Bytes::from(reply.body))).unwrap();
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

fn is_invalid(err: &Error) -> bool {
    matches!(err, Error::InvalidInput(_))
}

// @lat: [[tests#vercel-sandbox#Get decodes the sandbox, its session and routes]]
#[tokio::test]
async fn get_decodes_the_sandbox_its_session_and_routes() {
    let api = Api::start(|request, _| match request.path.as_str() {
        "/v2/sandboxes/preview" => reply(200, sandbox_json("sbx_1", "running")),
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
    assert!(agent.starts_with("vercel-rs-sandbox/"), "{agent}");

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

    // Names are one percent-encoded segment; a missing sandbox is a 404.
    let err = sandboxes.get("a/b?c").await.unwrap_err();
    assert_eq!(api.last().path, "/v2/sandboxes/a%2Fb%3Fc");
    assert!(matches!(err, Error::Api(_)), "{err}");
    assert!(err.is_not_found());
    assert_eq!(err.code(), Some("not_found"));
    assert_eq!(err.api_error().unwrap().message, "nope");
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
    let err = client(&api).get("preview").await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(502));
    assert_eq!(api.requests().len(), 3);

    let api = Api::start(|_, _| Reply {
        status: 429,
        headers: vec![("retry-after", "21")],
        body: error_json("rate_limited").to_string(),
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
    let api = Api::start(|request, _| match request.path.as_str() {
        "/v2/sandboxes/sessions" => reply(404, error_json("not_found")),
        path if path.contains("/sessions/") => session_reply("sbx_1", "running"),
        _ => reply(200, sandbox_json("sbx_1", "running")),
    })
    .await;
    let sandboxes = client(&api);
    let sandbox = sandboxes.get("preview").await.unwrap();
    let session = sandbox.current_session().unwrap();

    let get = sandboxes.get("preview").send();
    let list = sandboxes.sessions().send();
    let refresh = sandbox.refresh();
    let session_refresh = session.refresh();
    drop((sandboxes, sandbox, session));

    tokio::spawn(get).await.unwrap().unwrap();
    tokio::spawn(list).await.unwrap().unwrap_err();
    tokio::spawn(refresh).await.unwrap().unwrap();
    tokio::spawn(session_refresh).await.unwrap().unwrap();
}
