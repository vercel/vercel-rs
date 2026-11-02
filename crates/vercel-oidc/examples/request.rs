//! In a request handler on Vercel: use the request's `x-vercel-oidc-token`,
//! and let work outside the request (jobs, reports) use it too.
//!
//! Runs anywhere: it builds the request headers itself, with an unsigned
//! sample token.
//!
//! ```sh
//! cargo run -p vercel-oidc --example request
//! ```

use std::sync::Arc;

use http::{HeaderMap, HeaderValue};
use vercel_core::{Token, TokenProvider};
use vercel_oidc::{Claims, OidcTokenProvider};

/// An unsigned token for `prj_example`, expiring in 2100.
const SAMPLE_TOKEN: &str = "e30.eyJwcm9qZWN0X2lkIjoicHJqX2V4YW1wbGUiLCJvd25lcl9pZCI6InRlYW1fZXhhbXBsZSIsImV4cCI6NDEwMjQ0NDgwMH0.unsigned";

/// What a handler does: prefer this request's token.
async fn handle(oidc: &OidcTokenProvider, headers: &HeaderMap) -> vercel_oidc::Result<String> {
    let token = oidc.token_for(headers).await?;
    let claims = Claims::decode(&token)?;
    Ok(format!(
        "handled for {}",
        claims.project_id().unwrap_or("an unknown project")
    ))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One provider for the whole app, kept in its state (it is an `Arc`).
    // No CLI-login refresh, so the example behaves the same everywhere.
    let oidc = OidcTokenProvider::builder().without_local_refresh().build();

    // On Vercel, every function request carries the header.
    let mut headers = HeaderMap::new();
    headers.insert(
        OidcTokenProvider::HEADER,
        HeaderValue::from_static(SAMPLE_TOKEN),
    );
    println!("{}", handle(&oidc, &headers).await?);

    // Later, outside any request: the token the request carried is used.
    let token = oidc.token().await?;
    println!(
        "background work for {}",
        Claims::decode(&token)?.project_id().unwrap_or("-")
    );

    // As a vercel-core `TokenProvider`, for SDK clients that take one.
    let provider: Arc<dyn TokenProvider> = Arc::new(oidc.clone());
    provider.token().await?;

    // A header read elsewhere (say, in middleware) can be offered directly;
    // `observe` says whether it is usable (not expired).
    let usable = oidc.observe(&Token::from(SAMPLE_TOKEN));
    println!("observed a usable token: {usable}");
    Ok(())
}
