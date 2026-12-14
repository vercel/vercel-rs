//! Shared with vercel-oidc's verification tests: tokens signed by test keys,
//! and a scripted key server.
#![allow(dead_code, unreachable_pub)]

pub mod fixtures;

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

/// The audience of the fixtures' tokens.
pub const AUD: &str = "https://vercel.com/acme";

/// A key server on 127.0.0.1, serving `handler`'s key set after `delay` (or
/// a bare status), and recording each request's path.
pub struct KeyServer {
    pub url: String,
    paths: Arc<Mutex<Vec<String>>>,
}

impl KeyServer {
    pub async fn start(handler: impl Fn() -> &'static str + Send + Sync + 'static) -> Self {
        Self::delayed(Duration::ZERO, handler).await
    }

    pub async fn delayed(
        delay: Duration,
        handler: impl Fn() -> &'static str + Send + Sync + 'static,
    ) -> Self {
        Self::respond(delay, move || (200, handler())).await
    }

    pub async fn status(status: u16) -> Self {
        Self::respond(Duration::ZERO, move || (status, "")).await
    }

    async fn respond(
        delay: Duration,
        handler: impl Fn() -> (u16, &'static str) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let paths = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let recorded = paths.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (handler, recorded) = (handler.clone(), recorded.clone());
                let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                    let (handler, recorded) = (handler.clone(), recorded.clone());
                    async move {
                        recorded
                            .lock()
                            .unwrap()
                            .push(request.uri().path().to_owned());
                        tokio::time::sleep(delay).await;
                        let (status, body) = handler();
                        let response = Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from_static(body.as_bytes())))
                            .unwrap();
                        Ok::<_, Infallible>(response)
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        Self { url, paths }
    }

    pub fn requests(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}
