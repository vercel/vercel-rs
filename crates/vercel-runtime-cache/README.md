# vercel-runtime-cache

Rust SDK for [Vercel Runtime Cache](https://vercel.com/docs/runtime-cache): a regional key-value cache shared by a project's Vercel Functions, Routing Middleware and builds, holding JSON values with a TTL and tags.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

## Read and write

```rust,no_run
use std::time::Duration;
use vercel_runtime_cache::vercel_core::Context;
use vercel_runtime_cache::RuntimeCacheClient;

async fn run() -> vercel_runtime_cache::Result<()> {
    let ctx = Context::from_env()?;
    let cache = RuntimeCacheClient::builder(&ctx).namespace("products").build()?;

    cache
        .set("product:123", serde_json::json!({ "name": "Notebook" }))
        .ttl(Duration::from_secs(60))
        .tags(["catalog", "inventory"])
        .name("Product 123")
        .await?;

    // A missing, stale or expired entry is `None`.
    let product: Option<serde_json::Value> = cache.get("product:123").await?;
    println!("{product:?}");

    cache.delete("product:123").await?;
    // Expires entries with any of the tags, in every namespace.
    cache.expire_tags(["catalog"]).await?;
    Ok(())
}
```

The platform tells the client where the cache is through the environment:
builds and `vercel dev` have it today, deployed Rust functions not yet.

Runtime Cache is not durable storage: each region has its own cache, an
entry holds at most 2 MB, and entries can be evicted before their TTL. Treat
every read as a possible miss.

## Values are JSON

`set` stores any `Serialize` value encoded as JSON with `serde_json`, and
`get` decodes it into any `DeserializeOwned` type, `serde_json::Value`
included. This is what the other SDKs store, so they can read entries
written here and vice versa. There is no raw-bytes mode: a `Vec<u8>` is
stored as a JSON array of numbers, so encode binary data (for example as
base64) first.

## Namespaces

`namespace` keeps the keys of different parts of an app apart. Entries are
shared with `getCache` in `@vercel/functions` and with `vercel-cache` in
Python: a client of either with the same namespace reads and writes the same
entries. A namespace is not an access-control boundary: tags are shared
across namespaces.

## Errors and timeouts

A miss is `Ok(None)`; any other failure is an error, so an outage is never
mistaken for a miss. Requests time out after 500 ms, response body included,
and are not retried; `RuntimeCacheClientBuilder::timeout` and `retry` change
that.
