# vercel-rs

Rust SDKs for [Vercel](https://vercel.com) services. They behave like Vercel's
other SDKs on the wire, with idiomatic Rust interfaces, and build into
portable static binaries.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

| Crate | |
|---|---|
| [`vercel`](crates/vercel) | One dependency with each service behind a cargo feature |
| [`vercel-blob`](crates/vercel-blob) | [Vercel Blob](https://vercel.com/docs/vercel-blob) object storage |
| [`vercel-context`](crates/vercel-context) | Deployment configuration and request context in one crate |
| [`vercel-env`](crates/vercel-env) | Deployment configuration (`VERCEL_*` env) as a value |
| [`vercel-headers`](crates/vercel-headers) | The current request's Vercel headers, scoped to a future |
| [`vercel-oidc`](crates/vercel-oidc) | [Vercel OIDC](https://vercel.com/docs/oidc) tokens: resolve, exchange and verify |
| [`vercel-core`](crates/vercel-core) | Shared HTTP, TLS, retry, credential and error plumbing |

Start with [`vercel-blob`](crates/vercel-blob/README.md) and its
[examples](crates/vercel-blob/examples).

## Development

Design notes, decisions and test specifications live in [`lat.md/`](lat.md);
the checks CI runs are listed in [`lat.md/dev-process.md`](lat.md/dev-process.md).
See [Contributing](CONTRIBUTING.md) for PR conventions: **breaking changes need
`!` in the PR title and a migration note**. The [release guide](CONTRIBUTING.md#releases)
covers automated alpha releases, explicit stable promotion and the repository
setup required to enable publishing.

Licensed under the [Apache License, Version 2.0](LICENSE).
