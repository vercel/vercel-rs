# vercel-oidc

Rust SDK for [Vercel OIDC](https://vercel.com/docs/oidc) tokens: resolve your
deployment's token, exchange it for a custom audience, and verify tokens other
deployments present to you.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

- Tokens from the request header, `VERCEL_OIDC_TOKEN_FILE` or
  `VERCEL_OIDC_TOKEN`; refreshed automatically in local development after
  `vercel link` and `vercel login`.
- Verification that fails closed: RS256 only, keys by `kid` from Vercel's key
  set, pinned issuer, expected project and environment.
- Portable: rustls TLS, no system libraries, static musl builds.

```rust,no_run
use vercel_oidc::{OidcClient, bearer_token};

async fn handle(headers: http::HeaderMap) -> vercel_oidc::Result<()> {
    let oidc = OidcClient::from_env()?;

    // Authenticate a request from another deployment of this project.
    let claims = oidc.verify(bearer_token(&headers)?).send().await?;
    println!("called by {}", claims.sub);

    // Call an API that trusts Vercel's issuer for this audience.
    let token = oidc.token().audience("https://api.example.com").send().await?;
    let _ = token.expose();
    Ok(())
}
```
