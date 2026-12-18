# vercel-flags-core

[Vercel Flags](https://vercel.com/docs/flags/vercel-flags) for Rust: loads a project's flag definitions, keeps them current and evaluates flags by key, locally, deciding exactly as `@vercel/flags-core` does.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

```rust,no_run
use serde_json::json;
use vercel_flags_core::vercel_core::Context;
use vercel_flags_core::FlagsClient;

async fn run() -> vercel_flags_core::Result<()> {
    let ctx = Context::from_env()?;
    // FLAGS (an SDK key), else the deployment's Vercel OIDC token.
    let (flags, driver) = FlagsClient::new(&ctx)?;
    tokio::spawn(driver); // loads the definitions and keeps them current

    // Key, default, entities. Never fails: errors serve the default.
    let sale = flags
        .evaluate("summer-sale", false)
        .entities(&json!({ "user": { "id": "u1" } }))
        .await;
    println!("{} ({})", sale.value(), sale.reason());

    flags.shutdown().await; // sends pending usage reports
    Ok(())
}
```

The client does no network work itself: the `Driver` returned with it does,
and the application spawns it. **Without a running driver every flag serves
its default and no usage is reported.**

On Vercel, give each request's headers to the client
(`flags.with_context(&ctx.with_headers(&headers))`): they name the current
version of the definitions, so the driver fetches a flag change as soon as a
request reports it, identify the request for the usage report, and carry the
deployment's OIDC token.

A `Datafile` (`vercel flags datafile --json`) also evaluates by itself, with
no client or network: `Datafile::from_json(bytes)?.evaluate(key, default, &entities)`.

## Usage reports

The driver reports config reads (one per request that reads flags, which is
what Vercel Flags bills) and evaluation counts (the dashboard's charts) to
Vercel in batches; no entities or flag values are sent. Call
`flags.shutdown().await` before the process exits, for example on `SIGTERM`,
so the last batch is sent.

The update stream is not implemented yet.
