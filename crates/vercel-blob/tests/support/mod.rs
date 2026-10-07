//! A scripted HTTP/1.1 server on 127.0.0.1 for wire-level tests: it answers
//! requests with queued replies, in order, and records what it received.
#![allow(dead_code, unreachable_pub)] // shared by several test binaries

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    /// Send `first`, pause, then send `rest`: a download that is slow midway.
    Delayed {
        first: Vec<u8>,
        pause: Duration,
        rest: Vec<u8>,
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
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Respond { status, .. } => write!(f, "Respond({status})"),
            Self::Drop => f.write_str("Drop"),
            Self::Stall => f.write_str("Stall"),
            Self::Delayed { .. } => f.write_str("Delayed"),
            Self::Partial { status, .. } => write!(f, "Partial({status})"),
            Self::With(_) => f.write_str("With(..)"),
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

    pub fn client_with_retries(&self, retries: u32) -> BlobClient {
        BlobClient::builder()
            .token(TOKEN)
            .http_client(self.pool_builder().build().unwrap())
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

    /// A blocking client for this server.
    #[cfg(feature = "blocking")]
    pub fn blocking_client(&self) -> vercel_blob::blocking::BlobClient {
        vercel_blob::blocking::BlobClient::builder()
            .token(TOKEN)
            .api_url(self.api_url())
            .http_client_builder(self.pool_builder())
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

    async fn serve(&self, mut socket: impl AsyncRead + AsyncWrite + Unpin) {
        let Some(recorded) = read_request(&mut socket).await else {
            return;
        };
        let reply = self.replies.lock().unwrap().pop_front();
        let reply = match reply {
            Some(Reply::With(handler)) => Some(handler(&recorded)),
            other => other,
        };
        self.requests.lock().unwrap().push(recorded);
        let (status, headers, body) = match reply {
            Some(Reply::Respond {
                status,
                headers,
                body,
            }) => (status, headers, body),
            Some(Reply::Drop) => return,
            Some(Reply::Stall) => {
                let mut sink = [0u8; 1024];
                while socket.read(&mut sink).await.is_ok_and(|n| n > 0) {}
                return;
            }
            Some(Reply::Delayed { first, pause, rest }) => {
                let head = format!(
                    "HTTP/1.1 200 X\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    first.len() + rest.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&first).await;
                let _ = socket.flush().await;
                tokio::time::sleep(pause).await;
                let _ = socket.write_all(&rest).await;
                let _ = socket.shutdown().await;
                return;
            }
            Some(Reply::Partial {
                status,
                total,
                body,
            }) => {
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/octet-stream\r\ncontent-length: {total}\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.flush().await;
                let mut sink = [0u8; 1024];
                while socket.read(&mut sink).await.is_ok_and(|n| n > 0) {}
                return;
            }
            Some(Reply::With(_)) => (500, Vec::new(), b"nested handler".to_vec()),
            None => (599, Vec::new(), b"no reply queued".to_vec()),
        };
        let mut head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n");
        let has_length = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        for (name, value) in &headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if !has_length {
            head.push_str(&format!("content-length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&body).await;
        let _ = socket.shutdown().await;
    }
}

async fn read_request(socket: &mut (impl AsyncRead + Unpin)) -> Option<Recorded> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let chunked = header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let length: usize = header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut raw = buf[head_end + 4..].to_vec();
    let body = if chunked {
        // `<hex size>\r\n<data>\r\n` ... `0\r\n\r\n`
        let mut body = Vec::new();
        let mut pos = 0;
        loop {
            let line_end = loop {
                if let Some(i) = raw[pos..].windows(2).position(|w| w == b"\r\n") {
                    break pos + i;
                }
                let n = socket.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                raw.extend_from_slice(&chunk[..n]);
            };
            let size_text = std::str::from_utf8(&raw[pos..line_end]).ok()?;
            let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
            let data_start = line_end + 2;
            while raw.len() < data_start + size + 2 {
                let n = socket.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            if size == 0 {
                break body;
            }
            body.extend_from_slice(&raw[data_start..data_start + size]);
            pos = data_start + size + 2;
        }
    } else {
        while raw.len() < length {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        raw
    };
    Some(Recorded {
        method,
        target,
        headers,
        body,
    })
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
