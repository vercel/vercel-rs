//! The Drives client against a scripted local Drives API.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use vercel_core::context::{OIDC_HEADER, OIDC_TOKEN_VAR};
use vercel_core::{Context, RetryPolicy};
use vercel_drives::credentials::DriveCredentials;
use vercel_drives::{DriveClient, DriveMount, Error, MountMode, Region, SortBy, SortOrder};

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

/// A Drives API answering request `n` (0-based) with `handler`'s reply.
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

fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

const SCOPE: [(&str, &str); 2] = [("teamId", "team_123"), ("projectId", "prj_123")];

fn drive_json(overrides: Value) -> Value {
    let mut drive = json!({
        "id": "drive_123",
        "name": "cache",
        "projectId": "prj_123",
        "region": "iad1",
        "maxSizeBytes": 1u64 << 30,
        "workloadType": "sandbox",
        "currentSessionId": "sbx_123",
        "currentSandboxName": "preview",
        "createdAt": 1,
        "updatedAt": 2,
    });
    for (key, value) in overrides.as_object().unwrap() {
        match value {
            Value::Null => drive.as_object_mut().unwrap().remove(key),
            value => drive
                .as_object_mut()
                .unwrap()
                .insert(key.clone(), value.clone()),
        };
    }
    json!({ "drive": drive })
}

fn page(names: &[&str], next: Option<&str>) -> Value {
    let drives: Vec<Value> = names
        .iter()
        .map(|name| drive_json(json!({ "name": name }))["drive"].clone())
        .collect();
    json!({ "drives": drives, "pagination": { "count": names.len(), "next": next } })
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

fn client(api: &Api, ctx: &Context) -> DriveClient {
    DriveClient::builder(ctx)
        .api_url(&api.url)
        .credentials(DriveCredentials::new("token", "team_123", "prj_123"))
        .retry(fast_retry())
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-drives#Get or create sends the Drives wire format]]
#[tokio::test]
async fn get_or_create_sends_the_drives_wire_format() {
    let api = Api::start(|_, n| reply(if n == 0 { 201 } else { 200 }, drive_json(json!({})))).await;
    let drives = client(&api, &context(&[]));

    let created = drives
        .get_or_create("cache")
        .region("sfo1")
        .max_size_bytes(1 << 30)
        .await
        .unwrap();
    assert!(created.created);
    let drive = &created.drive;
    assert_eq!(
        (
            drive.id.as_str(),
            drive.name.as_str(),
            drive.project_id.as_str()
        ),
        ("drive_123", "cache", "prj_123")
    );
    assert_eq!(
        (drive.region.as_str(), drive.max_size_bytes),
        ("iad1", 1 << 30)
    );
    assert_eq!(drive.current_session_id.as_deref(), Some("sbx_123"));
    assert_eq!(drive.current_sandbox_name.as_deref(), Some("preview"));
    assert_eq!(drive.created_at, UNIX_EPOCH + Duration::from_millis(1));
    assert_eq!(drive.updated_at, UNIX_EPOCH + Duration::from_millis(2));
    assert_eq!(
        (drive.parent_drive_id.as_ref(), drive.root_drive_id.as_ref()),
        (None, None)
    );

    let request = api.last();
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/v1/drives/cache")
    );
    assert_eq!(request.headers["authorization"], "Bearer token");
    assert_eq!(request.headers["content-type"], "application/json");
    let user_agent = request.headers["user-agent"].to_str().unwrap();
    assert!(user_agent.starts_with("vercel-rs-drives/"), "{user_agent}");
    // The project goes in the body of get-or-create, not the query.
    assert_eq!(request.query, query(&[("teamId", "team_123")]));
    assert_eq!(
        request.body,
        json!({ "projectId": "prj_123", "maxSizeBytes": 1u64 << 30, "region": "sfo1" })
    );

    // 200 means the Drive already existed.
    let existing = drives.get_or_create("cache").send().await.unwrap();
    assert!(!existing.created);
    assert_eq!(api.last().body, json!({ "projectId": "prj_123" }));

    // Mounts carry the Drive's name, project and region.
    let snapshot = existing.drive.snapshot();
    assert_eq!(
        (snapshot.name(), snapshot.mode()),
        ("cache", MountMode::Snapshot)
    );
    assert_eq!(
        (snapshot.project_id(), snapshot.region()),
        (Some("prj_123"), Some("iad1"))
    );
    assert_eq!(existing.drive.mount().mode().as_str(), "read-write");
    let by_name = DriveMount::from("cache");
    assert_eq!(
        (by_name.project_id(), by_name.mode()),
        (None, MountMode::ReadWrite)
    );
}

/// (client default, per call, `VERCEL_REGION`, sent)
type RegionCase = (
    Option<Region>,
    Option<Region>,
    Option<&'static str>,
    Option<&'static str>,
);

// @lat: [[tests#vercel-drives#Regions are sent only when requested]]
#[tokio::test]
async fn regions_are_sent_only_when_requested() {
    let api = Api::start(|_, _| reply(200, drive_json(json!({})))).await;
    let cases: [RegionCase; 7] = [
        (None, None, Some("sfo1"), None),
        (None, Some("iad1".into()), Some("sfo1"), Some("iad1")),
        (None, Some(Region::Current), Some("sfo1"), Some("sfo1")),
        (None, Some(Region::Current), None, None),
        (Some("cdg1".into()), None, Some("sfo1"), Some("cdg1")),
        (Some(Region::Current), None, Some("sfo1"), Some("sfo1")),
        (Some("cdg1".into()), Some(Region::Current), None, None),
    ];
    for (default, call, env, sent) in cases {
        let vars: Vec<(&str, &str)> = env.map(|r| (Region::ENV_VAR, r)).into_iter().collect();
        let mut builder = DriveClient::builder(&context(&vars))
            .api_url(&api.url)
            .credentials(DriveCredentials::new("token", "team_123", "prj_123"));
        if let Some(default) = default.clone() {
            builder = builder.region(default);
        }
        let mut request = builder.build().unwrap().get_or_create("cache");
        if let Some(call) = call.clone() {
            request = request.region(call);
        }
        request.await.unwrap();
        assert_eq!(
            api.last().body.get("region").and_then(Value::as_str),
            sent,
            "{default:?} {call:?} {env:?}"
        );
    }
}

// @lat: [[tests#vercel-drives#Names are one path segment]]
#[tokio::test]
async fn names_are_one_path_segment() {
    let api = Api::start(|_, _| reply(200, drive_json(json!({})))).await;
    let drives = client(&api, &context(&[]));

    for (name, path) in [
        ("cache", "/v1/drives/cache"),
        ("drive_123", "/v1/drives/drive_123"),
        ("cache/with space", "/v1/drives/cache%2Fwith%20space"),
        ("50%?#", "/v1/drives/50%25%3F%23"),
    ] {
        let found = drives.get(name).await.unwrap();
        assert_eq!(found.id, "drive_123");
        let request = api.last();
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("GET", path)
        );
        assert_eq!(request.query, query(&SCOPE));
    }

    // Names URL resolution would turn into another route fail before sending.
    let sent = api.requests().len();
    for name in ["", " ", ".", ".."] {
        let err = drives.get(name).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{name:?}: {err}");
        let err = drives.fork("cache", name).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{name:?}: {err}");
        assert!(drives.fork(name, "copy").await.is_err());
        assert!(drives.delete(name).await.is_err());
        assert!(drives.get_or_create(name).await.is_err());
    }
    for limit in [0, DriveClient::MAX_PAGE_SIZE + 1] {
        let err = drives.list().limit(limit).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{limit}: {err}");
    }
    let err = drives
        .list()
        .sort(SortBy::CreatedAt, SortOrder::Asc)
        .name_prefix("cache")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    assert_eq!(api.requests().len(), sent);
}

/// (sort, name prefix, expected sort parameters)
type ListCase = (
    Option<(SortBy, SortOrder)>,
    Option<&'static str>,
    Vec<(&'static str, &'static str)>,
);

// @lat: [[tests#vercel-drives#List pages follow the cursor]]
#[tokio::test]
async fn list_pages_follow_the_cursor() {
    let cases: [ListCase; 4] = [
        (None, None, vec![]),
        (
            Some((SortBy::CreatedAt, SortOrder::Asc)),
            None,
            vec![("sortBy", "createdAt"), ("sortOrder", "asc")],
        ),
        (
            Some((SortBy::UpdatedAt, SortOrder::Desc)),
            None,
            vec![("sortBy", "updatedAt"), ("sortOrder", "desc")],
        ),
        (
            None,
            Some("cache-"),
            vec![
                ("sortBy", "name"),
                ("sortOrder", "desc"),
                ("namePrefix", "cache-"),
            ],
        ),
    ];
    for (sort, prefix, sorting) in cases {
        let api = Api::start(|_, n| match n {
            0 => reply(200, page(&["cache-1", "cache-2"], Some("cursor_2"))),
            _ => reply(200, page(&["cache-3"], None)),
        })
        .await;
        let mut request = client(&api, &context(&[])).list().limit(2);
        if let Some((by, order)) = sort {
            request = request.sort(by, order);
        }
        if let Some(prefix) = prefix {
            request = request.name_prefix(prefix);
        }
        let mut pages = request.pages();
        let mut names = Vec::new();
        while let Some(page) = pages.next_page().await {
            names.extend(page.unwrap().drives.into_iter().map(|d| d.name));
        }
        assert_eq!(names, ["cache-1", "cache-2", "cache-3"]);

        let first = [SCOPE.as_slice(), &[("limit", "2")], &sorting].concat();
        let second = [
            SCOPE.as_slice(),
            &[("limit", "2"), ("cursor", "cursor_2")],
            &sorting,
        ]
        .concat();
        let sent: Vec<_> = api.requests().into_iter().map(|r| r.query).collect();
        assert_eq!(sent, [query(&first), query(&second)]);
        assert_eq!(api.last().path, "/v1/drives");
    }

    // A listing can start at a cursor, and stops at an empty page even if it
    // has a cursor.
    let api = Api::start(|_, _| reply(200, page(&[], Some("loop")))).await;
    let mut pages = client(&api, &context(&[])).list().cursor("start").pages();
    let first = pages.next_page().await.unwrap().unwrap();
    assert!(first.drives.is_empty());
    assert!(pages.next_page().await.is_none());
    let sent: Vec<_> = api.requests().into_iter().map(|r| r.query).collect();
    assert_eq!(sent, [query(&[SCOPE[0], SCOPE[1], ("cursor", "start")])]);
}

// @lat: [[tests#vercel-drives#Drive streams flatten pages]]
#[tokio::test]
async fn drive_streams_flatten_pages() {
    let api = Api::start(|_, n| match n {
        0 => reply(200, page(&["a", "b"], Some("c2"))),
        1 => reply(200, page(&["c"], Some("c3"))),
        _ => reply(
            403,
            json!({ "error": { "code": "forbidden", "message": "no" } }),
        ),
    })
    .await;
    let mut all = client(&api, &context(&[])).list().limit(2).drives();
    assert!(api.requests().is_empty(), "nothing is sent until polled");
    let mut names = Vec::new();
    let mut errors = Vec::new();
    while let Some(drive) = all.next_drive().await {
        match drive {
            Ok(drive) => names.push(drive.name),
            Err(err) => errors.push(err.status().map(|s| s.as_u16())),
        }
    }
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(errors, [Some(403)]);
    let cursors: Vec<_> = api
        .requests()
        .into_iter()
        .map(|r| {
            r.query
                .into_iter()
                .find(|(k, _)| k == "cursor")
                .map(|(_, v)| v)
        })
        .collect();
    assert_eq!(
        cursors,
        [None, Some("c2".to_owned()), Some("c3".to_owned())]
    );
}

// @lat: [[tests#vercel-drives#Fork and delete scope by project and name]]
#[tokio::test]
async fn fork_and_delete_scope_by_project_and_name() {
    let api = Api::start(|request, _| match request.method.as_str() {
        "POST" => {
            let name = request.body["name"].as_str().unwrap().to_owned();
            reply(
                201,
                drive_json(json!({
                    "id": format!("drive_{name}"),
                    "name": name,
                    "parentDriveId": "drive_123",
                    "rootDriveId": "drive_root",
                    "currentSessionId": null,
                    "currentSandboxName": null,
                })),
            )
        }
        _ => reply(
            200,
            drive_json(json!({ "id": "drive_replacement", "updatedAt": 3 })),
        ),
    })
    .await;
    let drives = client(&api, &context(&[]));

    let forked = drives.fork("cache", "cache-fork").await.unwrap();
    assert_eq!(
        (forked.id.as_str(), forked.name.as_str()),
        ("drive_cache-fork", "cache-fork")
    );
    assert_eq!(forked.parent_drive_id.as_deref(), Some("drive_123"));
    assert_eq!(forked.root_drive_id.as_deref(), Some("drive_root"));
    assert_eq!(forked.current_session_id, None);
    let request = api.last();
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/v1/drives/cache/fork")
    );
    assert_eq!(request.query, query(&SCOPE));
    assert_eq!(request.body, json!({ "name": "cache-fork" }));

    // Deletion is by name: the Drive returned is whichever had that name.
    let deleted = drives.delete("cache").await.unwrap();
    assert_eq!(deleted.id, "drive_replacement");
    assert_eq!(deleted.updated_at, UNIX_EPOCH + Duration::from_millis(3));
    let request = api.last();
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("DELETE", "/v1/drives/cache")
    );
    assert_eq!(request.query, query(&SCOPE));
    assert!(!request.headers.contains_key("content-type"));
}

// @lat: [[tests#vercel-drives#API errors keep their status and code]]
#[tokio::test]
async fn api_errors_keep_their_status_and_code() {
    for (status, code) in [
        (404, "not_found"),
        (409, "conflict"),
        (409, "drive_not_initialized"),
        (403, "forbidden"),
    ] {
        let api = Api::start(move |_, _| {
            reply(
                status,
                json!({ "error": { "code": code, "message": "The request failed." } }),
            )
        })
        .await;
        let err = client(&api, &context(&[]))
            .fork("cache", "cache-fork")
            .await
            .unwrap_err();
        assert_eq!(err.status().map(|s| s.as_u16()), Some(status));
        assert_eq!(err.code(), Some(code));
        assert_eq!(err.is_not_found(), status == 404);
        assert_eq!(err.is_conflict(), status == 409);
        assert!(err.to_string().contains("The request failed."), "{err}");
        let api_error = err.api_error().unwrap();
        assert_eq!(
            api_error.body,
            Some(json!({ "error": { "code": code, "message": "The request failed." } }))
        );
        // Client errors are not retried.
        assert_eq!(api.requests().len(), 1);
    }
}

// @lat: [[tests#vercel-drives#Transient failures are retried twice]]
#[tokio::test]
async fn transient_failures_are_retried_twice() {
    for status in [500, 503, 429] {
        let api = Api::start(move |_, n| match n {
            0 | 1 => reply(
                status,
                json!({ "error": { "code": "busy", "message": "busy" } }),
            ),
            _ => reply(200, drive_json(json!({}))),
        })
        .await;
        let drive = client(&api, &context(&[])).delete("cache").await.unwrap();
        assert_eq!(drive.name, "cache");
        assert_eq!(api.requests().len(), 3, "{status}");
    }

    // The last error is returned once the retries are spent.
    let api =
        Api::start(|_, _| reply(503, json!({ "error": { "code": "service_unavailable" } }))).await;
    let err = client(&api, &context(&[])).get("cache").await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(503));
    assert_eq!(api.requests().len(), 3);

    // A rate limit asking for more than 20 s is returned at once.
    let api = Api::start(|_, _| Reply {
        status: 429,
        headers: vec![("retry-after", "21")],
        body: json!({ "error": { "code": "rate_limited" } }).to_string(),
    })
    .await;
    let err = client(&api, &context(&[])).get("cache").await.unwrap_err();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(429));
    assert_eq!(api.requests().len(), 1);

    // Connection failures are retried too, then returned as transport errors.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let err = DriveClient::builder(&context(&[]))
        .api_url(closed)
        .credentials(DriveCredentials::new("token", "team_123", "prj_123"))
        .retry(fast_retry())
        .build()
        .unwrap()
        .get("cache")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Http(_)), "{err}");
}

// @lat: [[tests#vercel-drives#Malformed responses are decode errors]]
#[tokio::test]
async fn malformed_responses_are_decode_errors() {
    for body in [
        "not json".to_owned(),
        json!({ "drives": [] }).to_string(),
        json!({ "drive": { "id": "drive_123" } }).to_string(),
    ] {
        let api = Api::start(move |_, _| Reply {
            status: 200,
            headers: Vec::new(),
            body: body.clone(),
        })
        .await;
        let err = client(&api, &context(&[])).get("cache").await.unwrap_err();
        assert!(matches!(err, Error::Decode(_)), "{err}");
        assert_eq!(api.requests().len(), 1);
    }
}

/// An unexpired JWT with these claims.
fn jwt(mut claims: Value) -> String {
    claims["exp"] = json!(4102444800u64);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("e30.{payload}.sig")
}

// @lat: [[tests#vercel-drives#Default credentials follow the OIDC token]]
#[tokio::test]
async fn default_credentials_follow_the_oidc_token() {
    let api = Api::start(|_, _| reply(200, drive_json(json!({})))).await;
    let get = |vars: &[(&str, &str)]| {
        let drives = DriveClient::builder(&context(vars))
            .api_url(&api.url)
            .build()
            .unwrap();
        async move { drives.get("cache").await }
    };
    let oidc = jwt(json!({ "owner_id": "team_oidc", "project_id": "prj_oidc" }));

    // The OIDC token, for the project and team it names.
    get(&[(OIDC_TOKEN_VAR, &oidc)]).await.unwrap();
    let request = api.last();
    assert_eq!(request.headers["authorization"], format!("Bearer {oidc}"));
    assert_eq!(
        request.query,
        query(&[("teamId", "team_oidc"), ("projectId", "prj_oidc")])
    );

    // Both scope variables win over the claims, and the OIDC token over
    // VERCEL_TOKEN.
    get(&[
        (OIDC_TOKEN_VAR, &oidc),
        ("VERCEL_TOKEN", "env-token"),
        ("VERCEL_TEAM_ID", "team_env"),
        ("VERCEL_PROJECT_ID", "prj_env"),
    ])
    .await
    .unwrap();
    let request = api.last();
    assert_eq!(request.headers["authorization"], format!("Bearer {oidc}"));
    assert_eq!(
        request.query,
        query(&[("teamId", "team_env"), ("projectId", "prj_env")])
    );

    // Without an OIDC token: VERCEL_TOKEN and both ids.
    get(&[
        ("VERCEL_TOKEN", "env-token"),
        ("VERCEL_TEAM_ID", "team_env"),
        ("VERCEL_PROJECT_ID", "prj_env"),
    ])
    .await
    .unwrap();
    assert_eq!(api.last().headers["authorization"], "Bearer env-token");

    // A request's context sends the request's token.
    let request_token = jwt(json!({ "owner_id": "team_req", "project_id": "prj_req" }));
    let mut headers = HeaderMap::new();
    headers.insert(OIDC_HEADER, HeaderValue::from_str(&request_token).unwrap());
    let ctx = context(&[(OIDC_TOKEN_VAR, &oidc)]);
    let drives = DriveClient::builder(&ctx)
        .api_url(&api.url)
        .build()
        .unwrap();
    drives
        .with_context(&ctx.with_headers(&headers))
        .get("cache")
        .await
        .unwrap();
    assert_eq!(
        api.last().query,
        query(&[("teamId", "team_req"), ("projectId", "prj_req")])
    );

    // Nothing to go on fails before any request.
    let sent = api.requests().len();
    for vars in [
        &[][..],
        &[
            ("VERCEL_TOKEN", "env-token"),
            ("VERCEL_TEAM_ID", "team_env"),
        ][..],
        &[(OIDC_TOKEN_VAR, "not-a-jwt")][..],
    ] {
        let err = get(vars).await.unwrap_err();
        assert!(err.is_missing_credentials(), "{vars:?}: {err}");
    }
    assert_eq!(api.requests().len(), sent);
}

// @lat: [[tests#vercel-drives#Futures are Send and 'static]]
#[tokio::test]
async fn futures_are_send_and_static() {
    let api = Api::start(|_, _| reply(200, drive_json(json!({})))).await;
    let drives = client(&api, &context(&[]));
    let get = drives.get("cache").send();
    let list = drives.list().send();
    drop(drives);
    let (get, list) = (tokio::spawn(get), tokio::spawn(list));
    assert_eq!(get.await.unwrap().unwrap().name, "cache");
    assert!(list.await.unwrap().is_err()); // a Drive body is not a list page
}

// @lat: [[tests#vercel-drives#Blocking client mirrors the async API]]
#[cfg(feature = "blocking")]
#[test]
fn blocking_client_mirrors_the_async_api() {
    use vercel_drives::blocking;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let api = runtime.block_on(Api::start(|request, _| {
        let cursor = request.query.iter().find(|(k, _)| k == "cursor");
        match (request.path.as_str(), cursor.map(|(_, v)| v.as_str())) {
            ("/v1/drives", None) => reply(200, page(&["a"], Some("c1"))),
            ("/v1/drives", Some("c1")) => reply(200, page(&["a"], Some("c2"))),
            ("/v1/drives", Some(_)) => reply(200, page(&["b"], None)),
            _ => reply(201, drive_json(json!({}))),
        }
    }));
    let server = std::thread::spawn(move || runtime.block_on(std::future::pending::<()>()));

    let ctx = vercel_core::blocking::Context::builder()
        .env(Default::default())
        .build()
        .unwrap();
    let drives = blocking::DriveClient::builder(&ctx)
        .api_url(&api.url)
        .credentials(DriveCredentials::new("token", "team_123", "prj_123"))
        .build()
        .unwrap();

    let created = drives.get_or_create("cache").region("sfo1").send().unwrap();
    assert!(created.created);
    assert_eq!(api.last().body["region"], "sfo1");
    let names: Vec<String> = drives
        .list()
        .limit(1)
        .pages()
        .flat_map(|page| page.unwrap().drives)
        .map(|drive| drive.name)
        .collect();
    assert_eq!(names, ["a", "a", "b"]);
    let names: Vec<String> = drives
        .list()
        .drives()
        .map(|drive| drive.unwrap().name)
        .collect();
    assert_eq!(names, ["a", "a", "b"]);
    assert_eq!(drives.fork("cache", "copy").send().unwrap().name, "cache");
    assert_eq!(drives.delete("cache").send().unwrap().name, "cache");
    drop(server);
}
