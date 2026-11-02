# vercel-env

A Vercel deployment's configuration from the environment, as a value.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

`Env` is a snapshot of the deployment's `VERCEL_*` configuration, read once and
passed to SDK clients. Credentials are redacted and zeroized.

```rust
use vercel_env::Env;

let env = Env::from_env();
if let Some(project) = env.project_id() {
    println!("running as {project}");
}
```
