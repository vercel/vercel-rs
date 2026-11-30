# vercel-sandbox

Rust SDK for Vercel Sandbox: isolated microVMs for running untrusted code.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

This version looks up and lists sandboxes and their sessions. Creating and
changing them, running commands and file access are not implemented yet.

## Look up sandboxes

```rust,no_run
use vercel_sandbox::vercel_core::Context;
use vercel_sandbox::SandboxClient;

async fn run() -> vercel_sandbox::Result<()> {
    let ctx = Context::from_env()?;
    let sandboxes = SandboxClient::new(&ctx)?;

    // By project-local name. A missing sandbox is a 404.
    let sandbox = sandboxes.get("preview").await?;
    let info = sandbox.info();
    println!("{} is {:?} at {:?}", info.name, info.status, info.url(3000));

    let mut all = sandboxes.list().tag("env", "preview").sandboxes();
    while let Some(sandbox) = all.next_sandbox().await {
        println!("{}", sandbox?.name());
    }
    Ok(())
}
```

## Credentials

Requests use the Vercel OIDC token of the context (`vercel env pull` locally),
for the project and team it names, or `VERCEL_TOKEN` with `VERCEL_PROJECT_ID`
and `VERCEL_TEAM_ID`. Pass fixed credentials or your own provider with
`SandboxClient::builder(&ctx).credentials(..)`.

## License

Apache-2.0
