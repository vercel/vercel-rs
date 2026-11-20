//! List a store page by page, flat or folder by folder.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example list -- [prefix] [--folded]
//! ```

use vercel_blob::vercel_core::Context;
use vercel_blob::{BlobClient, ListMode};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folded = args.iter().any(|arg| arg == "--folded");
    let prefix = args.iter().find(|arg| !arg.starts_with("--"));

    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;
    let mut request = client.list().limit(100); // up to 100 blobs per page
    if let Some(prefix) = prefix {
        request = request.prefix(prefix);
    }
    if folded {
        // Only direct children; deeper paths are reported as folders.
        request = request.mode(ListMode::Folded);
    }

    // `pages()` follows the cursor, fetching one page per request.
    let (mut count, mut bytes) = (0u64, 0u64);
    let mut pages = request.pages();
    while let Some(page) = pages.next_page().await {
        let page = page?;
        for folder in &page.folders {
            println!("{:>10}  {folder}", "<dir>");
        }
        for blob in &page.blobs {
            println!("{:>10}  {}", blob.size, blob.pathname);
            count += 1;
            bytes += blob.size;
        }
    }
    println!("{count} blobs, {bytes} bytes");
    Ok(())
}
