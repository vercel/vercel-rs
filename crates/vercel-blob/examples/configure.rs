//! Configuring clients: explicit tokens, timeouts, retries, a context whose
//! connection pool they share, and refreshing token providers.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example configure
//! ```

use std::time::Duration;

use vercel_blob::credentials::{self, BlobCredentials};
use vercel_blob::vercel_core::{Context, http};
use vercel_blob::{BlobClient, RetryPolicy};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // Read the token yourself (e.g. from a secret manager). `Token` wipes its
    // memory when dropped and never prints its value.
    let secret =
        vercel_blob::vercel_core::env::token("BLOB_READ_WRITE_TOKEN")?.ok_or_else(|| {
            vercel_blob::vercel_core::Error::missing_credentials("set BLOB_READ_WRITE_TOKEN")
        })?;

    // One context shared by several clients: its connection pool, built
    // once with the SDK's TLS and timeout defaults, serves them all.
    let pool = http::builder()?.pool_max_idle_per_host(16).build()?;
    let context = Context::builder().http_client(pool).build()?;

    // A client for quick metadata calls: short timeout, few retries.
    let fast = BlobClient::builder(&context)
        .token(secret.clone())
        .timeout(Duration::from_secs(5))
        .retry(RetryPolicy::new(2))
        .build()?;

    // A client tolerating longer stalls, same pool. Progressing transfers can
    // already outlast the timeout; this is not a total transfer budget.
    let bulk = BlobClient::builder(&context)
        .token(secret.clone())
        .timeout(Duration::from_secs(300))
        .build()?;

    // A credentials provider is asked before every request attempt, so
    // short-lived credentials can be refreshed transparently.
    let refreshing = BlobClient::builder(&context)
        .credentials(credentials::from_fn(move |_ctx| {
            let secret = secret.clone(); // fetch or refresh a token here
            async move { Ok(BlobCredentials::read_write(secret)) }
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
