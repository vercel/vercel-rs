# vercel-flags-core

The [Vercel Flags](https://vercel.com/docs/flags/vercel-flags) evaluation engine for Rust: parses a project's flag definitions (the datafile) and evaluates flags by key, locally, deciding exactly as `@vercel/flags-core` does.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

```rust
use serde_json::json;
use vercel_flags_core::Datafile;

fn run(datafile_json: &[u8]) -> vercel_flags_core::Result<()> {
    // `vercel flags datafile --json` prints a project's datafile.
    let datafile = Datafile::from_json(datafile_json)?;

    // Key, default, entities. Never fails: errors serve the default.
    let sale = datafile.evaluate("summer-sale", false, &json!({ "user": { "id": "u1" } }));
    println!("{} ({})", sale.value(), sale.reason());
    Ok(())
}
```

The crate does no I/O yet: fetching the datafile, keeping it current and
reporting usage are not part of it.
