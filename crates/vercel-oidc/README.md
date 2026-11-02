# vercel-oidc

Vercel OIDC token lookup for the [Vercel Rust SDKs](https://github.com/vercel/vercel-rs),
ported from vercel-py's `vercel-oidc`.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

Service crates such as [`vercel-flags-core`](https://crates.io/crates/vercel-flags-core)
use it to find the deployment's OIDC token, in this order: the request's
`x-vercel-oidc-token` header, the most recent valid token seen, `VERCEL_OIDC_TOKEN`,
the file named by `VERCEL_OIDC_TOKEN_FILE`, and (feature `local-refresh`) a token minted from the
Vercel CLI login next to a `vercel link`ed project.

```rust,no_run
# async fn run(headers: http::HeaderMap) -> vercel_oidc::Result<()> {
let token = vercel_oidc::OidcTokenProvider::from_env().token_for(&headers).await?;
let claims = vercel_oidc::Claims::decode(&token)?;
# drop(claims); Ok(()) }
```

See the [examples](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-oidc/examples)
for request handlers, configuration and errors.

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
