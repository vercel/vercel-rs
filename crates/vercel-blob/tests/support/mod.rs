//! A scripted HTTP/1.1 server on 127.0.0.1 for wire-level tests: it answers
//! requests with queued replies, in order, and records what it received.
#![allow(dead_code, unreachable_pub)] // shared by several test binaries

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use vercel_blob::{BlobClient, RetryPolicy};

/// A token whose store id is `store123`.
pub const TOKEN: &str = "vercel_blob_rw_store123_secretpart";

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    /// Path and query, e.g. `/api/blob/?pathname=a.txt`.
    pub target: String,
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

    /// Decoded query parameters.
    pub fn query(&self) -> Vec<(String, String)> {
        let url = reqwest::Url::parse(&format!("http://h{}", self.target)).unwrap();
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    pub fn param(&self, key: &str) -> Option<String> {
        self.query()
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap()
    }
}

/// Computes a reply from the request (e.g. for concurrent multipart parts).
pub type Handler = Arc<dyn Fn(&Recorded) -> Reply + Send + Sync>;

#[derive(Clone)]
pub enum Reply {
    Respond {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Close the connection without answering.
    Drop,
    /// Keep the connection open without answering, until the client leaves.
    Stall,
    /// Send `first`, wait until `gate` is notified, then send `rest`: a
    /// download held midway until the test lets it finish.
    Gated {
        first: Vec<u8>,
        gate: Arc<tokio::sync::Notify>,
        rest: Vec<u8>,
    },
    /// Send `chunks` one at a time with a pause before each: a download that
    /// keeps making progress but takes longer than any single pause.
    Trickle {
        chunks: Vec<Vec<u8>>,
        every: Duration,
    },
    /// Send the status, `content-length: total` and the first `body` bytes,
    /// then stall: a download that stops mid-body.
    Partial {
        status: u16,
        total: usize,
        body: Vec<u8>,
    },
    /// Reply computed from the request.
    With(Handler),
    /// Answer with the inner reply after a pause, once the request is read:
    /// a server that takes a while to process an upload.
    After(Duration, Box<Reply>),
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Respond { status, .. } => write!(f, "Respond({status})"),
            Self::Drop => f.write_str("Drop"),
            Self::Stall => f.write_str("Stall"),
            Self::Gated { .. } => f.write_str("Gated"),
            Self::Trickle { .. } => f.write_str("Trickle"),
            Self::Partial { status, .. } => write!(f, "Partial({status})"),
            Self::With(_) => f.write_str("With(..)"),
            Self::After(pause, reply) => write!(f, "After({pause:?}, {reply:?})"),
        }
    }
}

impl Reply {
    pub fn with(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        Self::With(Arc::new(handler))
    }

    pub fn json(status: u16, value: serde_json::Value) -> Self {
        Self::Respond {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: value.to_string().into_bytes(),
        }
    }

    pub fn error(status: u16, code: &str, message: &str) -> Self {
        Self::json(
            status,
            serde_json::json!({ "error": { "code": code, "message": message } }),
        )
    }

    pub fn body(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self::Respond {
            status,
            headers: vec![("content-type".into(), content_type.into())],
            body: body.into(),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Self::Respond { headers, .. } = &mut self {
            headers.push((name.into(), value.into()));
        }
        self
    }
}

#[derive(Clone)]
pub struct MockServer {
    /// Plain HTTP: the Blob API.
    pub addr: SocketAddr,
    /// HTTPS: the blob hosts (`store123.<access>.blob.vercel-storage.com`),
    /// signed by a throwaway CA that test clients trust.
    pub tls_addr: SocketAddr,
    ca_der: Vec<u8>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

/// The blob hosts the TLS listener presents a certificate for.
const BLOB_HOSTS: [&str; 2] = [
    "store123.public.blob.vercel-storage.com",
    "store123.private.blob.vercel-storage.com",
];

/// A throwaway CA and a leaf for [`BLOB_HOSTS`] signed by it.
fn tls_config() -> (Arc<rustls::ServerConfig>, Vec<u8>) {
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose,
        IsCa, KeyPair, KeyUsagePurpose,
    };
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let now = time::OffsetDateTime::now_utc();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Distinct subjects: rcgen's default CN is the same for every
    // certificate, so the leaf's issuer would equal its own subject and
    // Windows would verify it as self-signed (and fail).
    ca.distinguished_name
        .push(DnType::CommonName, "vercel-blob test CA");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.not_before = now - time::Duration::days(1);
    ca.not_after = now + time::Duration::days(30);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();

    // macOS requires the serverAuth EKU and a short validity for TLS leaves.
    let mut leaf = CertificateParams::new(BLOB_HOSTS.map(String::from).to_vec()).unwrap();
    leaf.distinguished_name
        .push(DnType::CommonName, "store123.blob.vercel-storage.com");
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.not_before = now - time::Duration::days(1);
    leaf.not_after = now + time::Duration::days(30);
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = leaf.signed_by(&leaf_key, &*ca).unwrap();

    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone(), ca.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    (Arc::new(config), ca.der().to_vec())
}

impl MockServer {
    pub async fn start(replies: impl IntoIterator<Item = Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tls, ca_der) = tls_config();
        let server = Self {
            addr: listener.local_addr().unwrap(),
            tls_addr: tls_listener.local_addr().unwrap(),
            ca_der,
            replies: Arc::new(Mutex::new(replies.into_iter().collect())),
            requests: Arc::default(),
        };
        let handle = server.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let handle = handle.clone();
                tokio::spawn(async move { handle.serve(socket).await });
            }
        });
        let handle = server.clone();
        let acceptor = tokio_rustls::TlsAcceptor::from(tls);
        tokio::spawn(async move {
            while let Ok((socket, _)) = tls_listener.accept().await {
                let (handle, acceptor) = (handle.clone(), acceptor.clone());
                tokio::spawn(async move {
                    if let Ok(socket) = acceptor.accept(socket).await {
                        handle.serve(socket).await;
                    }
                });
            }
        });
        server
    }

    /// Queues another reply (e.g. one that needs the server's own URLs).
    pub fn push(&self, reply: Reply) {
        self.replies.lock().unwrap().push_back(reply);
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The API base URL to configure clients with.
    pub fn api_url(&self) -> String {
        format!("{}/api/blob", self.url())
    }

    /// A client for this server: test token, fast retries.
    pub fn client(&self) -> BlobClient {
        self.client_with_retries(3)
    }

    /// A blob URL on this server's HTTPS listener:
    /// `https://store123.<access>.blob.vercel-storage.com:<port>/<path>`, which
    /// [`pool_builder`](Self::pool_builder) resolves to 127.0.0.1 and trusts.
    pub fn blob_url(&self, access: &str, path: &str) -> String {
        format!(
            "https://store123.{access}.blob.vercel-storage.com:{}/{path}",
            self.tls_addr.port()
        )
    }

    /// Trusts this server's throwaway CA, like a corporate root.
    pub fn tls(&self) -> vercel_blob::TlsConfig {
        vercel_blob::TlsConfig::new().add_root_certificate_der(self.ca_der.clone())
    }

    /// A context with an empty environment and a pool for this server.
    pub fn context(&self) -> vercel_blob::vercel_core::Context {
        self.context_with(&[])
    }

    /// A context whose environment holds only `vars`, with a pool for this
    /// server.
    pub fn context_with(&self, vars: &[(&str, &str)]) -> vercel_blob::vercel_core::Context {
        vercel_blob::vercel_core::Context::builder()
            .env(vars.iter().copied().collect())
            .http_client(self.pool_builder().build().unwrap())
            .build()
            .unwrap()
    }

    pub fn client_with_retries(&self, retries: u32) -> BlobClient {
        BlobClient::builder(&self.context())
            .token(TOKEN)
            .api_url(self.api_url())
            .retry(
                RetryPolicy::new(retries)
                    .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
            )
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    /// A pool that resolves this server's blob hosts to 127.0.0.1 and trusts
    /// its CA.
    pub fn pool_builder(&self) -> vercel_blob::vercel_core::reqwest::ClientBuilder {
        let mut pool = vercel_blob::vercel_core::http::builder_with_tls(&self.tls()).unwrap();
        for host in BLOB_HOSTS {
            pool = pool.resolve(host, self.tls_addr);
        }
        pool
    }

    /// A blocking context with an empty environment and a pool for this
    /// server.
    #[cfg(feature = "blocking")]
    pub fn blocking_context(&self) -> vercel_blob::vercel_core::blocking::Context {
        vercel_blob::vercel_core::blocking::Context::builder()
            .env(vercel_blob::vercel_core::env::Env::default())
            .http_client_builder(self.pool_builder())
            .build()
            .unwrap()
    }

    /// A blocking client for this server.
    #[cfg(feature = "blocking")]
    pub fn blocking_client(&self) -> vercel_blob::blocking::BlobClient {
        vercel_blob::blocking::BlobClient::builder(&self.blocking_context())
            .token(TOKEN)
            .api_url(self.api_url())
            .retry(
                RetryPolicy::new(3)
                    .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
            )
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request(&self, index: usize) -> Recorded {
        let requests = self.requests();
        requests
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("no request #{index}; got {requests:#?}"))
    }

    async fn serve(&self, socket: impl AsyncRead + AsyncWrite + Unpin) {
        let raw_reply = Arc::new(Mutex::new(None));
        let handle = self.clone();
        let raw = raw_reply.clone();
        let service = service_fn(move |request| {
            let (handle, raw) = (handle.clone(), raw.clone());
            // Boxing makes the service future Unpin, so the socket can be
            // recovered through poll_without_shutdown for fault injection.
            Box::pin(async move {
                let recorded = read_request(request).await?;
                let reply = handle.replies.lock().unwrap().pop_front();
                let reply = match reply {
                    Some(Reply::With(handler)) => Some(handler(&recorded)),
                    Some(Reply::After(pause, reply)) => {
                        tokio::time::sleep(pause).await;
                        Some(*reply)
                    }
                    other => other,
                };
                handle.requests.lock().unwrap().push(recorded);
                match reply {
                    Some(Reply::Respond {
                        status,
                        headers,
                        body,
                    }) => Ok(response(status, headers, body)),
                    Some(Reply::With(_) | Reply::After(..)) => {
                        Ok(response(500, Vec::new(), b"nested handler".to_vec()))
                    }
                    None => Ok(response(599, Vec::new(), b"no reply queued".to_vec())),
                    Some(fault) => {
                        *raw.lock().unwrap() = Some(fault);
                        // Stop HTTP processing without shutting down the IO;
                        // the scripted raw response is written below.
                        Err(io::Error::other("scripted raw response"))
                    }
                }
            })
        });
        let mut connection = http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(socket), service);
        let _ = poll_fn(|cx| connection.poll_without_shutdown(cx)).await;
        let fault = raw_reply.lock().unwrap().take();
        if let Some(fault) = fault {
            let mut socket = connection.into_parts().io.into_inner();
            write_fault(&mut socket, fault).await;
        }
    }
}

/// Hyper owns request-line, header and chunked-body parsing.
async fn read_request(request: Request<Incoming>) -> io::Result<Recorded> {
    let (parts, body) = request.into_parts();
    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
        .collect();
    let body = body
        .collect()
        .await
        .map_err(io::Error::other)?
        .to_bytes()
        .to_vec();
    Ok(Recorded {
        method: parts.method.to_string(),
        target: parts.uri.to_string(),
        headers,
        body,
    })
}

fn response(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Response<Full<Bytes>> {
    let mut response = Response::builder()
        .status(status)
        .header("connection", "close");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        response = response.header("content-length", body.len());
    }
    for (name, value) in headers {
        response = response.header(name, value);
    }
    response.body(Full::new(Bytes::from(body))).unwrap()
}

/// Raw responses are limited to deliberate transport faults and timing tests.
async fn write_fault(socket: &mut (impl AsyncRead + AsyncWrite + Unpin), reply: Reply) {
    match reply {
        Reply::Drop => {}
        Reply::Stall => {
            let mut sink = [0u8; 1024];
            while socket.read(&mut sink).await.is_ok_and(|n| n > 0) {}
        }
        Reply::Gated { first, gate, rest } => {
            let head = format!(
                "HTTP/1.1 200 X\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                first.len() + rest.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&first).await;
            let _ = socket.flush().await;
            gate.notified().await;
            let _ = socket.write_all(&rest).await;
            let _ = socket.shutdown().await;
        }
        Reply::Trickle { chunks, every } => {
            let total: usize = chunks.iter().map(Vec::len).sum();
            let head = format!(
                "HTTP/1.1 200 X\r\ncontent-type: application/octet-stream\r\ncontent-length: {total}\r\nconnection: close\r\n\r\n"
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.flush().await;
            for chunk in chunks {
                tokio::time::sleep(every).await;
                let _ = socket.write_all(&chunk).await;
                let _ = socket.flush().await;
            }
            let _ = socket.shutdown().await;
        }
        Reply::Partial {
            status,
            total,
            body,
        } => {
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/octet-stream\r\ncontent-length: {total}\r\n\r\n"
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.flush().await;
            let mut sink = [0u8; 1024];
            while socket.read(&mut sink).await.is_ok_and(|n| n > 0) {}
        }
        Reply::Respond { .. } | Reply::With(_) | Reply::After(..) => {
            unreachable!("normal replies go through hyper")
        }
    }
}

/// A successful put/copy response body.
pub fn put_response(pathname: &str) -> serde_json::Value {
    let url = format!("https://store123.public.blob.vercel-storage.com/{pathname}");
    serde_json::json!({
        "url": url,
        "downloadUrl": format!("{url}?download=1"),
        "pathname": pathname,
        "contentType": "text/plain",
        "contentDisposition": format!("inline; filename=\"{pathname}\""),
    })
}

/// A successful head response body.
pub fn head_response(url: &str, pathname: &str) -> serde_json::Value {
    serde_json::json!({
        "url": url,
        "downloadUrl": format!("{url}?download=1"),
        "pathname": pathname,
        "contentType": "text/plain",
        "contentDisposition": "inline",
        "size": 5,
        "uploadedAt": "2024-01-15T10:30:00.000Z",
        "cacheControl": "public, max-age=2592000",
    })
}
