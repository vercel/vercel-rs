# vercel-blob-rs

Rust SDK for [Vercel Blob](https://vercel.com/docs/vercel-blob): object storage for files and media.
The package is `vercel-blob-rs`; the library is imported as `vercel_blob`.

- Async on tokio, with an optional synchronous API (feature `blocking`).
- Same behaviour as Vercel's other Blob SDKs (endpoints, headers, retries, error codes); idiomatic Rust interface.
- Streams uploads and downloads without buffering them whole: files, any byte stream, multipart, atomic saves to disk.
- Portable: rustls TLS that trusts the host certificate store, no system libraries, static musl builds.

```sh
cargo add vercel-blob-rs
```

```rust,no_run
use vercel_blob::{Access, BlobClient};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // Reads BLOB_READ_WRITE_TOKEN.
    let client = BlobClient::from_env()?;

    let put = client
        .put("reports/q3.csv", "region,total\nemea,42\n")
        .access(Access::Private)
        .add_random_suffix(true)
        .send()
        .await?;

    // Pass results straight back in; private access is read from the URL.
    let csv = client.get(&put).send().await?.bytes().await?;
    println!("{} bytes, download link {}", csv.len(), put.download_url);

    client.delete([&put]).send().await?;
    Ok(())
}
```

Large files upload from disk in one streamed request or in parallel parts,
with progress reporting:

```rust,no_run
# async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
let video = client
    .put_file("videos/talk.mp4", "talk.mp4")
    .multipart(true)
    .on_progress(|p| println!("{:.0}%", p.percentage().unwrap_or(0.0)))
    .send()
    .await?;
client.get(&video).send().await?.save_to("copy.mp4").await?;
# Ok(()) }
```

See the [API documentation](https://docs.rs/vercel-blob-rs) and the
[examples](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-blob/examples),
one per feature area.

## Features

| Feature | Default | Effect |
|---|---|---|
| `rustls-aws-lc-rs`, `native-roots`, `webpki-roots` | yes | TLS: host certificate store, bundled roots as fallback |
| `compression` | yes | decode gzip, deflate and brotli responses |
| `blocking` | | the synchronous `vercel_blob::blocking` API |
| `rustls-ring`, `http2`, `hickory-dns`, `system-proxy` | | forwarded to `vercel-core` |

Minimum supported Rust version: 1.88. Licensed under MIT.
