//! Configuring clients: explicit tokens, timeouts, retries, a shared
//! connection pool and refreshing token providers.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob-rs --example configure
//! ```

use std::time::Duration;

use vercel_blob::vercel_core::{http, token};
use vercel_blob::{BlobClient, RetryPolicy, Token};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // Read the token yourself (e.g. from a secret manager). `Token` wipes its
    // memory when dropped and never prints its value.
    let secret =
        vercel_blob::vercel_core::env::token("BLOB_READ_WRITE_TOKEN")?.ok_or_else(|| {
            vercel_blob::vercel_core::Error::missing_credentials("set BLOB_READ_WRITE_TOKEN")
        })?;

    // One connection pool shared by several clients: build it once with the
    // SDK's TLS and timeout defaults, then pass clones around.
    let pool = http::builder()?.pool_max_idle_per_host(16).build()?;

    // A client for quick metadata calls: short timeout, few retries.
    let fast = BlobClient::builder()
        .token(secret.clone())
        .http_client(pool.clone())
        .timeout(Duration::from_secs(5))
        .retry(RetryPolicy::new(2))
        .build()?;

    // A client tolerating longer stalls, same pool. Progressing transfers can
    // already outlast the timeout; this is not a total transfer budget.
    let bulk = BlobClient::builder()
        .token(secret.clone())
        .http_client(pool)
        .timeout(Duration::from_secs(300))
        .build()?;

    // A provider is asked for a token before every request attempt, so
    // short-lived credentials can be refreshed transparently.
    let refreshing = BlobClient::builder()
        .token_provider(token::from_fn(move || {
            let secret = secret.clone(); // fetch or refresh a token here
            async move { Ok::<Token, _>(secret) }
        }))
        .build()?;

    for (name, client) in [
        ("fast", &fast),
        ("bulk", &bulk),
        ("refreshing", &refreshing),
    ] {
        let page = client.list().limit(1).send().await?;
        println!("{name}: listed {} blob(s)", page.blobs.len());
    }

    // Timeouts can also be set per operation.
    let page = fast.list().timeout(Duration::from_secs(1)).send().await?;
    println!("first page has {} blobs", page.blobs.len());
    Ok(())
}
