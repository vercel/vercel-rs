//! Enterprise TLS: a server whose certificate chains to a private ("corporate")
//! root CA, as presented by TLS-terminating proxies.
#![cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::net::SocketAddr;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vercel_core::TlsConfig;

struct CorporateProxy {
    addr: SocketAddr,
    ca_pem: String,
    ca_der: CertificateDer<'static>,
}

/// Starts an HTTPS server on 127.0.0.1 presenting `localhost`, signed by a
/// freshly generated private root CA.
async fn start_proxy() -> CorporateProxy {
    let now = OffsetDateTime::now_utc();

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Example Corp TLS Inspection CA");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.not_before = now - Duration::days(1);
    ca_params.not_after = now + Duration::days(30);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

    // macOS requires serverAuth EKU and a short validity for TLS leaves.
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf_params.not_before = now - Duration::days(1);
    leaf_params.not_after = now + Duration::days(30);
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &*ca).unwrap();

    let mut server = rustls::ServerConfig::builder_with_provider(Arc::new(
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
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // Handshakes fail by design when the client rejects the CA.
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let group = tls
                    .get_ref()
                    .1
                    .negotiated_key_exchange_group()
                    .map(|g| format!("{:?}", g.name()))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nx-kx-group: {group}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                );
                let _ = tls.write_all(response.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });

    CorporateProxy {
        addr,
        ca_pem: ca.pem(),
        ca_der: ca.der().clone(),
    }
}

async fn get(proxy: &CorporateProxy, tls: &TlsConfig) -> Result<String, reqwest::Error> {
    let client = vercel_core::http::builder_with_tls(tls)
        .unwrap()
        .resolve("localhost", proxy.addr)
        .build()?;
    let url = format!("https://localhost:{}/", proxy.addr.port());
    client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        out.push_str(": ");
        out.push_str(&err.to_string());
        source = err.source();
    }
    out
}

// @lat: [[tests#vercel-core#Negotiates post-quantum key exchange]]
#[cfg(feature = "rustls-aws-lc-rs")]
#[tokio::test]
async fn negotiates_post_quantum_key_exchange() {
    let proxy = start_proxy().await;
    let tls = TlsConfig::new()
        .add_root_certificates_pem(proxy.ca_pem.as_bytes())
        .unwrap();
    let client = vercel_core::http::builder_with_tls(&tls)
        .unwrap()
        .resolve("localhost", proxy.addr)
        .build()
        .unwrap();
    let response = client
        .get(format!("https://localhost:{}/", proxy.addr.port()))
        .send()
        .await
        .unwrap();
    let group = response.headers()["x-kx-group"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(group, "X25519MLKEM768");
}

// @lat: [[tests#vercel-core#Rejects untrusted private CA]]
#[tokio::test]
async fn rejects_untrusted_private_ca() {
    let proxy = start_proxy().await;
    let err = get(&proxy, &TlsConfig::new()).await.unwrap_err();
    let chain = error_chain(&err).to_lowercase();
    assert!(err.is_connect(), "{chain}");
    assert!(chain.contains("certificate"), "{chain}");
}

// @lat: [[tests#vercel-core#Trusts extra corporate root]]
#[tokio::test]
async fn trusts_extra_corporate_root() {
    let proxy = start_proxy().await;

    let pem = TlsConfig::new()
        .add_root_certificates_pem(proxy.ca_pem.as_bytes())
        .unwrap();
    assert_eq!(get(&proxy, &pem).await.unwrap(), "ok");

    let der = TlsConfig::new().add_root_certificate_der(proxy.ca_der.to_vec());
    assert_eq!(get(&proxy, &der).await.unwrap(), "ok");
}

#[cfg(feature = "native-roots")]
const CHILD_ADDR_ENV: &str = "VERCEL_CORE_TEST_PROXY_ADDR";

// @lat: [[tests#vercel-core#Honours SSL_CERT_FILE]]
#[cfg(feature = "native-roots")]
#[tokio::test]
async fn honours_ssl_cert_file() {
    let proxy = start_proxy().await;
    let ca_file = std::env::temp_dir().join(format!(
        "vercel-core-test-ca-{}-{}.pem",
        std::process::id(),
        proxy.addr.port()
    ));
    std::fs::write(&ca_file, &proxy.ca_pem).unwrap();

    // Re-run this test binary with SSL_CERT_FILE set, executing only the child
    // test below; the parent keeps serving TLS meanwhile.
    let exe = std::env::current_exe().unwrap();
    let addr = proxy.addr.to_string();
    let file = ca_file.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["ssl_cert_file_child", "--exact", "--ignored", "--nocapture"])
            .env("SSL_CERT_FILE", &file)
            .env_remove("SSL_CERT_DIR")
            .env(CHILD_ADDR_ENV, addr)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let _ = std::fs::remove_file(&ca_file);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Spawned by `honours_ssl_cert_file` with `SSL_CERT_FILE` pointing at the
/// private CA; uses the default `TlsConfig`.
#[cfg(feature = "native-roots")]
#[tokio::test]
#[ignore = "spawned by honours_ssl_cert_file"]
async fn ssl_cert_file_child() {
    let addr: SocketAddr = std::env::var(CHILD_ADDR_ENV).unwrap().parse().unwrap();
    let client = vercel_core::http::builder()
        .unwrap()
        .resolve("localhost", addr)
        .build()
        .unwrap();
    let body = client
        .get(format!("https://localhost:{}/", addr.port()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok");
}
