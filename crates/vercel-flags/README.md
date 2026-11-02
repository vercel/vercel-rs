# vercel-flags

The [Vercel Flags](https://vercel.com/docs/flags/vercel-flags) SDK for Rust:
typed feature flags declared once as constants, evaluated per request.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

```sh
cargo add vercel-flags@0.1.0-alpha
```

```rust,no_run
use serde_json::json;
use vercel_flags::{Flag, Source};

// Declared once: key, type and default.
pub const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);

#[tokio::main]
async fn main() -> vercel_flags::Result<()> {
    // Vercel Flags of this project: FLAGS (an SDK key), else Vercel OIDC.
    let source = Source::from_env()?;

    // One evaluator per request; reads never fail.
    let flags = source
        .evaluator()
        .entities(&json!({ "user": { "id": "u1" } }))
        .await;
    if flags.get(&SUMMER_SALE).await {
        println!("summer sale!");
    }

    source.shutdown().await; // sends pending usage reports
    Ok(())
}
```

- Flags are typed constants (`Flag<T>`, any `serde` type) with their default; `#[derive(FlagSet)]` (feature `derive`) loads a struct of flags at once.
- Flags of another project are typed by their source, so reading one from the wrong source does not compile.
- Local flags (`Flag<T, Local<C>>`) are decided in code from the request's entities.
- Built on [`vercel-flags-core`](https://crates.io/crates/vercel-flags-core), which evaluates locally, bit for bit like the other Vercel Flags SDKs. Optional synchronous API (feature `blocking`).

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
