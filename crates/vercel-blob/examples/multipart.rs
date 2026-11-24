//! Multipart uploads: automatic for in-memory bodies, and driving the parts
//! yourself, including resuming an upload from saved ids.
//!
//! For files and streams, see the `files` example (`put_file`, `put_stream`).
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... cargo run -p vercel-blob --example multipart
//! ```

use vercel_blob::vercel_core::Context;
use vercel_blob::{BlobClient, Part};

const MIB: usize = 1024 * 1024;

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;
    let data: Vec<u8> = (0..20 * MIB).map(|i| (i % 251) as u8).collect();

    // 1. Automatic: the body is split into 8 MiB parts, 8 uploaded at a time,
    //    and a failed part is retried on its own.
    let auto = client
        .put("examples/multipart/auto.bin", data.clone())
        .multipart(true)
        .allow_overwrite(true)
        .send()
        .await?;
    println!("uploaded {} in parts", auto.pathname);

    // 2. Manual: you decide what goes in each part. Every part except the
    //    last must be at least 5 MiB.
    let upload = client
        .create_multipart_upload("examples/multipart/manual.bin")
        .allow_overwrite(true)
        .send()
        .await?;
    let (first_half, second_half) = data.split_at(10 * MIB);
    let first = upload.upload_part(1, first_half.to_vec()).send().await?;
    println!("  part {} uploaded", first.part_number);

    // Save what is needed to finish later, even from another process...
    let saved = (
        upload.pathname().to_owned(),
        upload.upload_id().to_owned(),
        upload.key().to_owned(),
        (first.part_number, first.etag.clone()),
    );

    // ...then rebuild the handle and finish. Nothing exists until `complete`.
    let (pathname, upload_id, key, (number, etag)) = saved;
    let resumed = client
        .resume_multipart_upload(pathname, upload_id, key)
        .allow_overwrite(true) // the same options as at creation
        .build()?;
    let second = resumed.upload_part(2, second_half.to_vec()).send().await?;
    let manual = resumed
        .complete([Part::new(number, etag), second])
        .send()
        .await?;

    let size = client.head(&manual).send().await?.size;
    println!("uploaded {} ({size} bytes)", manual.pathname);

    client.delete([&auto, &manual]).send().await?;
    Ok(())
}
