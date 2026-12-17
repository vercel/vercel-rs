# vercel-blob

Rust SDK for [Vercel Blob](https://vercel.com/docs/vercel-blob): object storage for files and media.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

- Async on tokio. Synchronous code runs it on a runtime: see the [guide](https://github.com/vercel/vercel-rs/blob/main/skills/vercel-rs-blocking/SKILL.md).
- Same behaviour as Vercel's other Blob SDKs (endpoints, headers, retries, error codes); idiomatic Rust interface.
- Streams uploads and downloads without buffering them whole: files, any byte stream, multipart, atomic saves to disk.
- Portable: rustls TLS that trusts the host certificate store, no system libraries, static musl builds.

```sh
cargo add vercel-blob@0.1.0-alpha
```

```rust,no_run
use vercel_blob::vercel_core::Context;
use vercel_blob::{Access, BlobClient};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // One context per app, shared by every SDK client: the environment
    // (BLOB_READ_WRITE_TOKEN) and the connection pool.
    let ctx = Context::from_env()?;
    let client = BlobClient::new(&ctx)?;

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

On Vercel, a store connected to the project needs no read-write token: set
`BLOB_STORE_ID`, and requests authenticate with the deployment's OIDC token.
Inside a request handler, use the client's copy for the request, so the token
Vercel sends with the request is used:

```rust,no_run
# async fn handle(
#     blob: vercel_blob::BlobClient,
#     ctx: vercel_blob::vercel_core::Context,
#     headers: http::HeaderMap,
# ) -> vercel_blob::Result<()> {
let blob = blob.with_context(&ctx.with_headers(&headers));
blob.put("uploads/report.csv", "region,total\n").send().await?;
# Ok(()) }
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

See the [API documentation](https://docs.rs/vercel-blob) and the
[examples](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-blob/examples),
one per feature area.

## Features

| Feature | Default | Effect |
|---|---|---|
| `rustls-aws-lc-rs`, `native-roots`, `webpki-roots` | yes | TLS: host certificate store, bundled roots as fallback |
| `compression` | yes | decode gzip, deflate and brotli responses |
| `rustls-ring`, `http2`, `hickory-dns`, `system-proxy` | | forwarded to `vercel-core` |

Turning off default features also turns off TLS: enable `rustls-aws-lc-rs` or `rustls-ring`, plus `native-roots` and/or `webpki-roots` for trusted roots, or pass your own TLS-capable `reqwest::Client` to `ContextBuilder::http_client`.

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
