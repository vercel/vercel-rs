# vercel-context

Where a Vercel application runs: its deployment configuration and the request
it is handling, gathered in one crate.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

- `Env` (from [`vercel-env`](https://docs.rs/vercel-env)): the deployment's
  `VERCEL_*` configuration as a snapshot, read once and passed to SDK clients.
  Credentials are redacted and zeroized.
- `RequestContext` (from [`vercel-headers`](https://docs.rs/vercel-headers)):
  the current request's headers, scoped to a future, for code that cannot
  receive them as an argument.

```rust
use vercel_context::{Env, RequestContext};

async fn handle(headers: http::HeaderMap) {
    let env = Env::from_env();
    if let Some(project) = env.project_id() {
        println!("running as {project}");
    }

    RequestContext::new(headers)
        .scope(async {
            // SDK calls in here can see the request's headers.
        })
        .await;
}
```
