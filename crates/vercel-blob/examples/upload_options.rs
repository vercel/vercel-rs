//! Upload options, overwriting, copies and folders.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example upload_options
//! ```

use std::time::Duration;

use vercel_blob::vercel_core::Context;
use vercel_blob::{BlobClient, Error};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;
    let dir = "examples/upload_options/";

    // Content type and CDN caching. Without `content_type` the service infers
    // it from the extension.
    let report = client
        .put(format!("{dir}report.csv"), "region,total\nemea,42\n")
        .content_type("text/csv")
        .cache_control_max_age(Duration::from_secs(60 * 60))
        .allow_overwrite(true)
        .send()
        .await?;
    println!("uploaded {}", report.pathname);

    // Uploading to an existing pathname fails unless overwriting is allowed.
    match client.put(&report.pathname, "new contents").send().await {
        Err(Error::BadRequest(api)) => println!("refused: {}", api.message),
        other => println!("unexpected: {other:?}"),
    }

    // A random suffix gives every upload a unique pathname instead.
    let unique = client
        .put(format!("{dir}avatar.png"), vec![0u8; 16])
        .add_random_suffix(true)
        .send()
        .await?;
    println!("unique pathname {}", unique.pathname);

    // Copy within the store (the source can be a URL, pathname or result).
    let copy = client
        .copy(&report, format!("{dir}archive/report-copy.csv"))
        .allow_overwrite(true)
        .send()
        .await?;
    println!("copied to {}", copy.pathname);

    // Folders are zero-byte entries ending in `/`.
    let folder = client
        .create_folder(format!("{dir}empty-folder"))
        .allow_overwrite(true)
        .send()
        .await?;
    println!("created folder {}", folder.pathname);

    // Clean up everything under the prefix, in one request.
    let page = client.list().prefix(dir).send().await?;
    client.delete(&page.blobs).send().await?;
    println!("deleted {} blobs", page.blobs.len());
    Ok(())
}
