# vercel-oidc

Rust SDK for [Vercel OIDC](https://vercel.com/docs/oidc): exchanges the deployment's OIDC token for one with another audience, for services that accept only their own (AWS STS, for example).

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

The token exchanged is the one `vercel_core::Context` finds: the request's
`x-vercel-oidc-token` in a request's context, else `VERCEL_OIDC_TOKEN_FILE` or
`VERCEL_OIDC_TOKEN`.

```rust,no_run
use vercel_oidc::OidcClient;
use vercel_oidc::vercel_core::Context;

async fn handle(ctx: &Context, oidc: &OidcClient, headers: &http::HeaderMap) -> vercel_oidc::Result<()> {
    // Exchange this request's token for one AWS STS accepts.
    let oidc = oidc.with_context(&ctx.with_headers(headers));
    let token = oidc.exchange("https://sts.amazonaws.com").await?;
    println!("exchanged a token ({} bytes)", token.expose().len());
    Ok(())
}
```

Exchanged tokens expire when the original does, and are not cached: every
call exchanges again.

With feature `verify`, services that receive Vercel OIDC tokens verify them
against Vercel's published keys (`oidc.verify(token)`, by default for this
deployment's team, project and environment) and derive stable identities
(`oidc.identity(token)`).
