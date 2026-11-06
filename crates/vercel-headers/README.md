# vercel-headers

The current request's headers, shared by the [Vercel Rust SDKs](https://github.com/vercel/vercel-rs).

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

Scope a request's headers once, and every SDK crate called inside sees them:
the deployment's OIDC token, the request id, Flags' config versions.

```rust,no_run
# async fn handle(headers: http::HeaderMap) {
vercel_headers::RequestContext::new(headers)
    .scope(async {
        // SDK calls in here see this request's headers.
    })
    .await;
# }
```

`tokio::spawn` inside a scope does not inherit it; wrap the spawned future in
`RequestContext::current()`'s scope.

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
