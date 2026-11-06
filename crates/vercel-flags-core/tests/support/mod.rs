//! A scripted Vercel Flags server on 127.0.0.1 for wire-level tests: a
//! handler answers each request (by path), and every request is recorded.
#![allow(dead_code, unreachable_pub)] // shared by several test binaries

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, Incoming};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use vercel_flags_core::vercel_core::env::Env;
use vercel_flags_core::{Datafile, FlagsClient, FlagsClientBuilder, RetryPolicy};

pub const SDK_KEY: &str = "vf_server_test_key";

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub enum Reply {
    Json(u16, Value),
    /// A status with headers and an empty body.
    Status(u16, Vec<(&'static str, String)>),
    /// A long-lived body fed by the test, one chunk per message.
    Stream(mpsc::UnboundedReceiver<Bytes>),
}

pub type Handler = Arc<dyn Fn(&Recorded) -> Reply + Send + Sync>;

#[derive(Clone)]
pub struct MockServer {
    pub addr: SocketAddr,
    handler: Handler,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl MockServer {
    pub async fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            addr: listener.local_addr().unwrap(),
            handler: Arc::new(handler),
            requests: Arc::default(),
        };
        let handle = server.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let handle = handle.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let handle = handle.clone();
                        async move { Ok::<_, Infallible>(handle.respond(request).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });
        server
    }

    async fn respond(&self, request: Request<Incoming>) -> Response<ReplyBody> {
        let (parts, body) = request.into_parts();
        let recorded = Recorded {
            method: parts.method.to_string(),
            path: parts.uri.path().to_owned(),
            headers: parts
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_owned(),
                        v.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect(),
            body: body
                .collect()
                .await
                .map(|b| b.to_bytes().to_vec())
                .unwrap_or_default(),
        };
        let reply = (self.handler)(&recorded);
        self.requests.lock().unwrap().push(recorded);
        let (status, headers, body) = match reply {
            Reply::Json(status, value) => (
                status,
                vec![("content-type", "application/json".to_owned())],
                ReplyBody::Full(Some(Bytes::from(value.to_string()))),
            ),
            Reply::Status(status, headers) => (status, headers, ReplyBody::Full(None)),
            Reply::Stream(rx) => (
                200,
                vec![("content-type", "application/x-ndjson".to_owned())],
                ReplyBody::Stream(rx),
            ),
        };
        let mut response = Response::builder().status(status);
        for (name, value) in headers {
            response = response.header(name, value);
        }
        response.body(body).unwrap()
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    /// Requests to `path`, in order.
    pub fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }

    /// A builder pointed at this server with the test SDK key and fast retries.
    pub fn builder(&self) -> FlagsClientBuilder {
        FlagsClient::builder()
            // Nothing from the process environment.
            .env(Env::default())
            .sdk_key(SDK_KEY)
            .api_url(self.url())
            .version_headers(false)
            .retry(
                RetryPolicy::new(2)
                    .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
            )
            .timeout(Duration::from_secs(5))
    }
}

pub enum ReplyBody {
    Full(Option<Bytes>),
    Stream(mpsc::UnboundedReceiver<Bytes>),
}

impl Body for ReplyBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Self::Full(body) => Poll::Ready(body.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream(rx) => rx
                .poll_recv(cx)
                .map(|chunk| chunk.map(|b| Ok(Frame::data(b)))),
        }
    }
}

/// A datafile for `prj_test` in production with the given flags.
pub fn datafile_json(updated_at: u64, revision: u64, definitions: Value) -> Value {
    json!({
        "projectId": "prj_test",
        "environment": "production",
        "configUpdatedAt": updated_at,
        "revision": revision,
        "digest": "d",
        "definitions": definitions,
    })
}

/// `summer-sale` paused on `value`.
pub fn sale(value: bool) -> Value {
    json!({ "summer-sale": { "variants": [false, true], "environments": { "production": u8::from(value) } } })
}

/// Like [`datafile`], recorded as fetched just now (`fetchedAt`).
pub fn fetched_datafile(updated_at: u64, revision: u64, definitions: Value) -> Datafile {
    let mut json = datafile_json(updated_at, revision, definitions);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    json["fetchedAt"] = now.into();
    Datafile::from_value(json).unwrap()
}

pub fn datafile(updated_at: u64, revision: u64, definitions: Value) -> Datafile {
    Datafile::from_value(datafile_json(updated_at, revision, definitions)).unwrap()
}

/// One NDJSON line.
pub fn line(value: Value) -> Bytes {
    Bytes::from(format!("{value}\n"))
}
