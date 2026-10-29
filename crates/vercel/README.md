# vercel

The Vercel SDK for Rust: one dependency, each service behind a cargo feature,
so builds only compile what they use.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

| Feature | Default | Service |
|---|---|---|
| `blob` | yes | [Vercel Blob](https://docs.rs/vercel-blob) object storage |
| `blob-blocking` | | Vercel Blob's synchronous API |
| `context` | | [Deployment config and request context](https://docs.rs/vercel-context) |
| `oidc` | | [Vercel OIDC](https://docs.rs/vercel-oidc) tokens: resolve, exchange, verify |

```rust,no_run
# async fn run() -> vercel::blob::Result<()> {
let blob = vercel::blob::BlobClient::from_env()?;
blob.put("hello.txt", "hello").send().await?;
# Ok(()) }
```

TLS, compression and protocol features are forwarded to
[`vercel-core`](https://docs.rs/vercel-core). Minimum supported Rust version:
1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
