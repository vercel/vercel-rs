# vercel

The Vercel SDK for Rust: one dependency, each service behind a cargo feature,
so builds only compile what they use.

| Feature | Default | Service |
|---|---|---|
| `blob` | yes | [Vercel Blob](https://docs.rs/vercel-blob-rs) object storage |
| `blob-blocking` | | Vercel Blob's synchronous API |

```rust,no_run
# async fn run() -> vercel::blob::Result<()> {
let blob = vercel::blob::BlobClient::from_env()?;
blob.put("hello.txt", "hello").send().await?;
# Ok(()) }
```

TLS, compression and protocol features are forwarded to
[`vercel-core`](https://docs.rs/vercel-core). Minimum supported Rust version:
1.88. Licensed under MIT.
