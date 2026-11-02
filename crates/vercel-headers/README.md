# vercel-headers

The Vercel request headers of the request being handled.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

`RequestContext` makes the current request's headers available, scoped to a
future, to code that cannot receive them as an argument, such as an SDK
client's token provider.

```rust
use vercel_headers::RequestContext;

async fn handle(headers: http::HeaderMap) {
    RequestContext::new(headers)
        .scope(async {
            // SDK calls in here can see the request's headers.
        })
        .await;
}
```
