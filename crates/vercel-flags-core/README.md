# vercel-flags-core

The [Vercel Flags](https://vercel.com/docs/flags/vercel-flags) evaluation engine
for Rust: loads a project's flag definitions, keeps them current and evaluates
flags by key. The counterpart of `@vercel/flags-core`.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

Most applications want the typed flags of
[`vercel-flags`](https://crates.io/crates/vercel-flags), which is built on this
crate. Use this crate directly for custom integrations.

```sh
cargo add vercel-flags-core@0.1.0-alpha
```

```rust,no_run
use serde_json::json;
use vercel_flags_core::FlagsClient;

#[tokio::main]
async fn main() -> vercel_flags_core::Result<()> {
    // FLAGS (an SDK key), else the deployment's Vercel OIDC token.
    let client = FlagsClient::from_env()?;
    let sale = client
        .evaluate("summer-sale", false)
        .entities(&json!({ "user": { "id": "u1" } }))
        .await;
    println!("{} ({})", sale.value(), sale.reason());
    client.shutdown().await; // sends pending usage reports
    Ok(())
}
```

- Evaluates locally against the project's datafile, bit for bit like the other Vercel Flags SDKs.
- On Vercel, per-request version headers keep the datafile current without a stream; elsewhere `sync()` streams updates.
- Optional synchronous API (feature `blocking`). Portable: rustls TLS, no system libraries, static musl builds.

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
