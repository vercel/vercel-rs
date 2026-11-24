//! Files and streams: upload from disk, upload any byte stream and save a
//! download to disk, never holding a whole blob in memory.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example files -- [file]
//! ```
//!
//! Without a file argument, a 12 MiB sample file is generated.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use vercel_blob::BlobClient;
use vercel_blob::vercel_core::Context;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;
    let (path, generated) = match std::env::args().nth(1) {
        Some(path) => (PathBuf::from(path), false),
        None => (sample_file(12 * 1024 * 1024)?, true),
    };

    // 1. A file in one request, streamed from disk. A retry reopens the file.
    let single = client
        .put_file("examples/files/single.bin", &path)
        // A fresh pathname each run: the CDN can serve a stale miss for a
        // pathname that was deleted and re-created.
        .add_random_suffix(true)
        .send()
        .await?;
    println!("uploaded {}", single.pathname);

    // 2. The same file in 8 MiB parts, each retried on its own if it fails,
    //    reporting progress as it goes (any upload can). Events come every
    //    64 KiB, from parallel parts, so print only each new tenth.
    let printed = AtomicU64::new(0);
    let parts = client
        .put_file("examples/files/parts.bin", &path)
        .multipart(true)
        .add_random_suffix(true)
        .on_progress(move |p| {
            let tenth = p.percentage().map_or(0, |percent| percent as u64 / 10);
            if printed.fetch_max(tenth, Ordering::Relaxed) < tenth {
                println!("  {}%", tenth * 10);
            }
        })
        .send()
        .await?;
    println!("uploaded {} in parts", parts.pathname);

    // 3. Any stream of byte chunks, e.g. an axum request body. Here a download
    //    is piped straight into an upload (for blob-to-blob, `copy` is better).
    //    `multipart(true)` makes it retryable: a stream cannot be replayed.
    let download = client.get(&single).send().await?;
    let streamed = client
        .put_stream("examples/files/streamed.bin", download.into_stream())
        .multipart(true)
        .add_random_suffix(true)
        .send()
        .await?;
    println!("streamed into {}", streamed.pathname);

    // 4. Save a blob to disk. It is written to a fresh temporary file and
    //    renamed when complete, so the target never holds half a download.
    let target = std::env::temp_dir().join("vercel-blob-files-download.bin");
    let written = client.get(&streamed).send().await?.save_to(&target).await?;
    println!("saved {written} bytes to {}", target.display());

    client.delete([&single, &parts, &streamed]).send().await?;
    std::fs::remove_file(&target)?;
    if generated {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// Writes `len` bytes of sample data to a new temporary file. The name is
/// unique to this run and `create_new` refuses existing paths (including a
/// planted symlink), so nothing else can be overwritten.
fn sample_file(len: usize) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!("vercel-blob-sample-{}-{nanos}.bin", std::process::id());
    let path = std::env::temp_dir().join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    file.write_all(&data)?;
    Ok(path)
}
