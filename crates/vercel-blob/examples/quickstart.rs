//! A five-minute tour: upload, inspect, download, list and delete a blob.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example quickstart
//! ```

use vercel_blob::BlobClient;
use vercel_blob::vercel_core::Context;

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // Reads BLOB_READ_WRITE_TOKEN from the environment.
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;

    // Upload. Every operation is a builder: set options, then `.send().await`.
    let uploaded = client
        .put("examples/quickstart/hello.txt", "Hello from Rust!")
        .content_type("text/plain")
        // A fresh pathname each run: the CDN can serve a stale miss for a
        // pathname that was deleted and re-created.
        .add_random_suffix(true)
        .send()
        .await?;
    println!("uploaded {}", uploaded.url);
    // A link that makes browsers save the file instead of showing it. For a
    // URL you stored earlier, `vercel_blob::download_url(&url)` builds it.
    println!("download link {}", uploaded.download_url);

    // Results can be passed straight back in as the blob to target.
    let meta = client.head(&uploaded).send().await?;
    println!(
        "{} is {} bytes ({})",
        meta.pathname, meta.size, meta.content_type
    );

    // Download. The body streams; `bytes()` reads it all into memory.
    let text = client.get(&uploaded).send().await?.bytes().await?;
    println!("downloaded {:?}", String::from_utf8_lossy(&text));

    // List everything under a prefix.
    let page = client.list().prefix("examples/quickstart/").send().await?;
    for blob in &page.blobs {
        println!("listed {} ({} bytes)", blob.pathname, blob.size);
    }

    // Delete, then show how errors are matched.
    client.delete([&uploaded]).send().await?;
    match client.head(&uploaded).send().await {
        Err(err) if err.is_not_found() => println!("deleted"),
        Err(err) => return Err(err),
        Ok(_) => println!("still there?"),
    }
    Ok(())
}
