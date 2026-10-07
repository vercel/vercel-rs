//! Files and streams: upload from disk, upload any byte stream and save a
//! download to disk, never holding a whole blob in memory.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example files -- [file]
//! ```
//!
//! Without a file argument, a 12 MiB sample file is generated.

use std::path::PathBuf;

use vercel_blob::BlobClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = BlobClient::from_env()?;
    let path = match std::env::args().nth(1) {
        Some(path) => PathBuf::from(path),
        None => sample_file(12 * 1024 * 1024)?,
    };

    // 1. A file in one request, streamed from disk. A retry reopens the file.
    let single = client
        .put_file("examples/files/single.bin", &path)
        .allow_overwrite(true)
        .send()
        .await?;
    println!("uploaded {}", single.pathname);

    // 2. The same file in 8 MiB parts, each retried on its own if it fails.
    let parts = client
        .put_file("examples/files/parts.bin", &path)
        .multipart(true)
        .allow_overwrite(true)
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
        .allow_overwrite(true)
        .send()
        .await?;
    println!("streamed into {}", streamed.pathname);

    // 4. Save a blob to disk. It is written to `<file>.part` and renamed when
    //    complete, so the target never holds half a download.
    let target = std::env::temp_dir().join("vercel-blob-files-download.bin");
    let written = client.get(&streamed).send().await?.save_to(&target).await?;
    println!("saved {written} bytes to {}", target.display());

    client.delete([&single, &parts, &streamed]).send().await?;
    Ok(())
}

/// Writes `len` bytes of sample data to a temporary file.
fn sample_file(len: usize) -> std::io::Result<PathBuf> {
    let path = std::env::temp_dir().join("vercel-blob-files-sample.bin");
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, data)?;
    Ok(path)
}
