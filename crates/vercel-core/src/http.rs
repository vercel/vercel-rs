//! HTTP client construction.
//!
//! # Connection pools
//!
//! The SDK keeps no global state. Each SDK client builds its own connection pool
//! when it is created, unless you give it one. A [`reqwest::Client`] *is* a pool
//! and clones are cheap (`Arc`), so to share one pool across SDK clients, or to
//! keep an app-wide singleton, build it once and pass clones around:
//!
//! ```no_run
//! # async fn run() -> vercel_core::Result<()> {
//! use std::time::Duration;
//!
//! // One pool for the whole app: SDK defaults (TLS, timeouts) plus your tweaks.
//! let pool = vercel_core::http::builder()?
//!     .pool_max_idle_per_host(64)
//!     .timeout(Duration::from_secs(30)) // pool-wide default
//!     .build()?;
//!
//! // Pass `pool.clone()` to each SDK client builder. A timeout set per request
//! // (directly, or by an SDK client) overrides the pool-wide default:
//! let response = pool
//!     .get("https://vercel.com/api/blob")
//!     .timeout(Duration::from_secs(300))
//!     .send()
//!     .await?;
//! # drop(response);
//! # Ok(()) }
//! ```
//!
//! # Timeouts
//!
//! Pools built here default to a total request timeout of [`DEFAULT_TIMEOUT`],
//! so a stalled server can never hang a request. A per-request timeout
//! (`reqwest::RequestBuilder::timeout`) replaces it for that request, longer
//! or shorter. SDK clients apply their configured timeouts this way, so they
//! work the same with an injected or shared pool.
//!
//! # Compression
//!
//! With the `compression` feature (default), pools send `Accept-Encoding` and
//! transparently decode gzip, deflate and brotli responses; decoded responses
//! carry no `Content-Encoding` or `Content-Length`. Turn it off per pool with
//! `reqwest::ClientBuilder::{gzip, deflate, brotli}(false)`, or for the whole
//! build with `default-features = false`.
//!
//! # Proxies
//!
//! `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` are always honoured.
//! Enable the `system-proxy` feature to also use macOS/Windows system proxy
//! settings.

use std::time::Duration;

use crate::Result;
use crate::tls::{self, TlsConfig};

/// Default total request timeout (connect until the response body is read) for
/// pools built by [`builder`] and [`build_client`].
///
/// Override it for a whole pool with `reqwest::ClientBuilder::timeout`, or for
/// one request with `reqwest::RequestBuilder::timeout`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Default connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Identifies the SDK product first and Rust in the runtime comment.
pub fn user_agent(product: &str, version: &str) -> String {
    let key = product.to_ascii_uppercase().replace('-', "_");
    let disabled = crate::env::is_set("VERCEL_TELEMETRY_DISABLED")
        || crate::env::is_set(&format!("VERCEL_{key}_TELEMETRY_DISABLED"));
    let agent = if disabled {
        None
    } else {
        crate::agent::detect_agent_name()
    };
    format_user_agent(product, version, agent.as_deref())
}

fn format_user_agent(product: &str, version: &str, agent: Option<&str>) -> String {
    use std::env::consts::{ARCH, OS};
    let mut ua = format!("vercel-{product}/{version}");
    if let Some(name) = agent {
        ua.push_str(" agent/");
        ua.extend(name.chars().map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '_',
        }));
    }
    format!(
        "{ua} (Rust/{}; {OS}/{ARCH})",
        env!("DETECTED_RUSTC_VERSION")
    )
}

/// A [`reqwest::ClientBuilder`] with the SDK's defaults: TLS configuration,
/// request and connect timeouts, and pool settings. Customise it further and
/// call `.build()` to get a pool you can share between SDK clients.
pub fn builder() -> Result<reqwest::ClientBuilder> {
    builder_with_tls(&TlsConfig::default())
}

/// Like [`builder`], with explicit TLS settings (e.g. extra corporate roots).
pub fn builder_with_tls(tls_config: &TlsConfig) -> Result<reqwest::ClientBuilder> {
    configured_builder(tls_config, DEFAULT_TIMEOUT)
}

// @lat: [[tests#vercel-core#Enforces request timeout on stalled servers]]
fn configured_builder(tls_config: &TlsConfig, timeout: Duration) -> Result<reqwest::ClientBuilder> {
    // reqwest has no request timeout by default: without this, a server that
    // accepts the connection and then stalls would hang the request forever.
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(32);
    // reqwest's 30 s default leaves time for one keepalive probe (sent after
    // 15 s idle, then every 15 s), so a single lost probe resets a response
    // that is merely silent. 60 s allows two lost probes, as keepalive alone
    // does, and still bounds how long sent data may go unacknowledged.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(Duration::from_secs(60));
    tls::configure(builder, tls_config)
}

/// Builds a pool with the SDK defaults. Equivalent to `builder()?.build()`.
pub fn build_client() -> Result<reqwest::Client> {
    Ok(builder()?.build()?)
}

/// Builds a pool with the SDK defaults and explicit TLS settings.
pub fn build_client_with_tls(tls_config: &TlsConfig) -> Result<reqwest::Client> {
    Ok(builder_with_tls(tls_config)?.build()?)
}

/// Appends the response body to `buf` until it ends or `buf` has grown by
/// more than `limit`; returns `false` in the second case, so callers can
/// either fail or keep the start (as for error bodies). Whole chunks are
/// appended, so `buf` may overshoot by up to one chunk, and nothing read is
/// dropped: later chunks are still in `response`.
pub async fn read_capped(
    response: &mut reqwest::Response,
    limit: usize,
    buf: &mut Vec<u8>,
) -> Result<bool, reqwest::Error> {
    let limit = buf.len().saturating_add(limit);
    while let Some(chunk) = response.chunk().await? {
        buf.extend_from_slice(&chunk);
        if buf.len() > limit {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Serves HTTP on 127.0.0.1: reads each request, waits `delay`, then
    /// answers `200 ok`. `None` never answers.
    async fn server(delay: Option<Duration>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let Some(delay) = delay else {
                        // Stall: keep the connection open until the client leaves.
                        while socket.read(&mut chunk).await.is_ok_and(|n| n > 0) {}
                        return;
                    };
                    tokio::time::sleep(delay).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                });
            }
        });
        addr
    }

    fn pool(timeout: Duration) -> reqwest::Client {
        configured_builder(&TlsConfig::default(), timeout)
            .unwrap()
            .build()
            .unwrap()
    }

    /// Fails fast (instead of hanging the test run) if a request never ends.
    async fn guarded(
        request: reqwest::RequestBuilder,
    ) -> std::result::Result<reqwest::Response, reqwest::Error> {
        tokio::time::timeout(Duration::from_secs(5), request.send())
            .await
            .expect("request hung: timeout not applied")
    }

    #[test]
    fn user_agent_format() {
        let runtime = format!(
            "(Rust/{}; {}/{})",
            env!("DETECTED_RUSTC_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        assert_eq!(
            format_user_agent("blob", "1.2.3", None),
            format!("vercel-blob/1.2.3 {runtime}")
        );
        assert_eq!(
            format_user_agent("sandbox", "2.0.0", Some("claude-code/1 test")),
            format!("vercel-sandbox/2.0.0 agent/claude-code_1_test {runtime}")
        );
    }

    #[test]
    fn builds_default_pool() {
        build_client().unwrap();
        build_client_with_tls(&TlsConfig::default()).unwrap();
    }

    #[tokio::test]
    async fn request_times_out_when_server_stalls() {
        let addr = server(None).await;
        let err = guarded(pool(Duration::from_millis(200)).get(format!("http://{addr}/")))
            .await
            .unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
    }

    // @lat: [[tests#vercel-core#Per-request timeout overrides pool timeout]]
    #[tokio::test]
    async fn per_request_timeout_overrides_pool_timeout() {
        // Longer: the pool would give up after 100 ms, the request allows 2 s.
        let addr = server(Some(Duration::from_millis(400))).await;
        let pool = pool(Duration::from_millis(100));
        let url = format!("http://{addr}/");
        let err = guarded(pool.get(&url)).await.unwrap_err();
        assert!(err.is_timeout(), "pool default must apply: {err:?}");
        let response = guarded(pool.get(&url).timeout(Duration::from_secs(2)))
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");

        // Shorter: the pool allows 30 s, the request gives up after 200 ms.
        let addr = server(None).await;
        let started = std::time::Instant::now();
        let err = guarded(
            self::pool(Duration::from_secs(30))
                .get(format!("http://{addr}/"))
                .timeout(Duration::from_millis(200)),
        )
        .await
        .unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    // @lat: [[tests#vercel-core#Capped body reads stop at the limit]]
    #[tokio::test]
    async fn capped_body_reads_stop_at_the_limit() {
        let response = |body: &'static str| reqwest::Response::from(http::Response::new(body));
        for (body, limit, complete, read) in [
            ("hello", 10, true, "hello"),
            ("hello", 5, true, "hello"),
            ("hello", 3, false, "hello"),
            ("", 0, true, ""),
        ] {
            let mut buf = b">".to_vec();
            let got = read_capped(&mut response(body), limit, &mut buf)
                .await
                .unwrap();
            assert_eq!(
                (got, &buf[1..]),
                (complete, read.as_bytes()),
                "{body:?}, {limit}"
            );
        }
    }
}
