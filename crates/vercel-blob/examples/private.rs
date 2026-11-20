//! Private blobs: authenticated reads, fresh reads, conditional requests and
//! streaming a download to disk.
//!
//! Needs the token of a store created with private access:
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example private
//! ```

use tokio::io::AsyncWriteExt;
use vercel_blob::vercel_core::Context;
use vercel_blob::{Access, BlobClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;
    let pathname = "examples/private/notes.json";

    let uploaded = client
        .put(pathname, r#"{"version": 1}"#)
        .access(Access::Private)
        .add_random_suffix(true) // a fresh pathname each run
        .send()
        .await?;

    // By URL, the token is sent automatically: the URL says the blob is private.
    let first = client.get(&uploaded).send().await?;
    let etag = first.etag().map(str::to_owned);
    println!("read {:?}", String::from_utf8_lossy(&first.bytes().await?));

    // Conditional request: an unchanged blob answers `304` without a body.
    if let Some(etag) = etag {
        let check = client.get(&uploaded).if_none_match(etag).send().await?;
        println!("unchanged since first read: {}", check.is_not_modified());
    }

    // Overwrite, then read again. `use_cache(false)` skips the CDN cache so
    // the new version is returned straight away. By pathname, say the access.
    client
        .put(&uploaded.pathname, r#"{"version": 2}"#)
        .access(Access::Private)
        .allow_overwrite(true)
        .send()
        .await?;
    let fresh = client
        .get(&uploaded.pathname)
        .access(Access::Private)
        .use_cache(false)
        .send()
        .await?;
    println!("read {:?}", String::from_utf8_lossy(&fresh.bytes().await?));

    // Stream a download to a file chunk by chunk, without holding it in memory.
    let mut download = client.get(&uploaded).use_cache(false).send().await?;
    // `create_new` refuses an existing path, so a file (or symlink) someone
    // planted under this name is never written through.
    let path = std::env::temp_dir().join(format!("vercel-blob-notes-{}.json", std::process::id()));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .await?;
    while let Some(chunk) = download.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    println!("saved to {}", path.display());

    tokio::fs::remove_file(&path).await?;
    client.delete([&uploaded]).send().await?;
    Ok(())
}
