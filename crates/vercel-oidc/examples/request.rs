//! In a request handler on Vercel: use the request's `x-vercel-oidc-token`,
//! directly or through a `RequestContext` for code that only sees a
//! `TokenProvider`.
//!
//! Runs anywhere: it builds the request headers itself, with an unsigned
//! sample token.
//!
//! ```sh
//! cargo run -p vercel-oidc --example request
//! ```

use std::sync::Arc;

use http::{HeaderMap, HeaderValue};
use vercel_core::TokenProvider;
use vercel_oidc::{Claims, OidcClient, RequestContext};

/// An unsigned token for `prj_example`, expiring in 2100.
const SAMPLE_TOKEN: &str = "e30.eyJwcm9qZWN0X2lkIjoicHJqX2V4YW1wbGUiLCJvd25lcl9pZCI6InRlYW1fZXhhbXBsZSIsImV4cCI6NDEwMjQ0NDgwMH0.unsigned";

/// A handler that sees the headers: it passes them.
async fn handle(oidc: &OidcClient, headers: &HeaderMap) -> vercel_oidc::Result<String> {
    let token = oidc.token().headers(headers).await?;
    let claims = Claims::decode(&token)?;
    Ok(format!(
        "handled for {}",
        claims.project_id().unwrap_or("an unknown project")
    ))
}

/// Code that only has a `TokenProvider` (an SDK client, say).
async fn call_service(provider: &dyn TokenProvider) -> vercel_core::Result<String> {
    let token = provider.token().await?;
    Ok(Claims::decode(&token)
        .ok()
        .and_then(|claims| claims.project_id().map(str::to_owned))
        .unwrap_or_default())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One client for the whole app, kept in its state (it is an `Arc`). The
    // empty environment makes the example behave the same everywhere.
    let oidc = OidcClient::builder()
        .env(std::iter::empty::<(String, String)>())
        .without_local_refresh()
        .build()?;

    // On Vercel, every function request carries the header.
    let mut headers = HeaderMap::new();
    headers.insert(OidcClient::HEADER, HeaderValue::from_static(SAMPLE_TOKEN));
    println!("{}", handle(&oidc, &headers).await?);

    // Through a `TokenProvider`, the request's token is visible inside its
    // scope only.
    let provider: Arc<dyn TokenProvider> = Arc::new(oidc.clone());
    let project = RequestContext::from_headers(&headers)
        .scope(call_service(provider.as_ref()))
        .await?;
    println!("a service call for {project}");

    // Outside any request there is no token here: tokens are never shared
    // between requests.
    match oidc.token().await {
        Ok(_) => println!("a token from the environment"),
        Err(err) => println!("outside the request: {err}"),
    }
    Ok(())
}
