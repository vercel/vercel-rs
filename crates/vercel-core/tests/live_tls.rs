//! Network tests, ignored by default. CI runs them inside a `scratch`
//! container (no CA files on disk) to prove the bundled-roots fallback.
#![cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#![allow(clippy::unwrap_used)] // test code: panicking is the point

// @lat: [[tests#vercel-core#Verifies public TLS with default roots]]
#[tokio::test]
#[ignore = "requires network"]
async fn public_tls_handshake_with_default_roots() {
    let client = vercel_core::http::build_client().unwrap();
    let response = client
        .get("https://vercel.com/api/blob")
        .send()
        .await
        .unwrap();
    // No token: the API rejects the request, but only after a verified handshake.
    assert!(response.status().is_client_error(), "{}", response.status());
}
