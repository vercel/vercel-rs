# vercel-sandbox

Rust SDK for Vercel Sandbox: isolated microVMs for running untrusted code.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

This version manages sandboxes and their sessions. Running commands and
reading and writing files are not implemented yet.

## Manage sandboxes

```rust,no_run
use std::time::Duration;

use vercel_sandbox::vercel_core::Context;
use vercel_sandbox::SandboxClient;

async fn run() -> vercel_sandbox::Result<()> {
    let ctx = Context::from_env()?;
    let sandboxes = SandboxClient::new(&ctx)?;

    // Returns once the sandbox is running.
    let sandbox = sandboxes
        .create()
        .name("preview")
        .image("node:24")
        .port(3000)
        .execution_time_limit(Duration::from_secs(600))
        .await?;
    println!("{} at {:?}", sandbox.name(), sandbox.info().url(3000));

    // A sandbox persists across sessions: stop it, then resume it by name.
    sandbox.stop().await?;
    let sandbox = sandboxes.resume("preview").await?;

    // Or get it if it exists and create it otherwise.
    let found = sandboxes.get_or_create("preview").image("node:24").await?;
    assert!(!found.created);

    let mut all = sandboxes.list().tag("env", "preview").sandboxes();
    while let Some(sandbox) = all.next_sandbox().await {
        println!("{}", sandbox?.name());
    }

    sandbox.stop().await?;
    sandbox.delete().await?;
    Ok(())
}
```

Nothing stops or deletes a sandbox when its handle is dropped.

## Credentials

Requests use the Vercel OIDC token of the context (`vercel env pull` locally),
for the project and team it names, or `VERCEL_TOKEN` with `VERCEL_PROJECT_ID`
and `VERCEL_TEAM_ID`. Pass fixed credentials or your own provider with
`SandboxClient::builder(&ctx).credentials(..)`.

## License

Apache-2.0
