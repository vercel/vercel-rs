# vercel-drives

Rust SDK for Vercel Drives: named persistent filesystems that belong to one project and one region, and mount into Vercel Sandboxes.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

## Manage Drives

```rust,no_run
use vercel_drives::vercel_core::Context;
use vercel_drives::DriveClient;

async fn run() -> vercel_drives::Result<()> {
    let ctx = Context::from_env()?;
    let drives = DriveClient::new(&ctx)?;

    let cache = drives.get_or_create("cache").region("sfo1").await?;
    println!("{} in {} (created: {})", cache.drive.id, cache.drive.region, cache.created);

    // By project-local name or Drive id. A missing Drive is a 404.
    let cache = drives.get("cache").await?;

    let mut pages = drives.list().name_prefix("cache").pages();
    while let Some(page) = pages.next_page().await {
        for drive in page?.drives {
            println!("{} ({} bytes max)", drive.name, drive.max_size_bytes);
        }
    }

    // A fork copies committed data into an independent Drive, inheriting its
    // region and maximum size.
    let fork = drives.fork(&cache.name, "cache-fork").await?;
    println!("forked from {:?}", fork.parent_drive_id);

    // A Drive must be unmounted before it can be deleted.
    drives.delete(&fork.name).await?;
    Ok(())
}
```

Without a region, the API places a new Drive; `Region::Current` uses the
current Vercel Function's region (`VERCEL_REGION`).

## Credentials

Requests use the context's Vercel OIDC token, for the project and team it
names (or `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`), else `VERCEL_TOKEN`,
`VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`. Locally, `vercel env pull` provides
an OIDC token for a linked project. Drives always belong to the project the
credentials are for. To supply them yourself:

```rust,no_run
use vercel_drives::credentials::DriveCredentials;
use vercel_drives::vercel_core::Context;
use vercel_drives::DriveClient;

fn client(ctx: &Context) -> vercel_drives::Result<DriveClient> {
    DriveClient::builder(ctx)
        .credentials(DriveCredentials::new("a Vercel token", "team_...", "prj_..."))
        .build()
}
```

## Synchronous API

With the `blocking` feature, `vercel_drives::blocking` has the same client and
builders with a synchronous `send()`.
