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
| [`vercel-headers`](crates/vercel-headers) | The current request's headers, shared by the SDKs |
| [`vercel-flags`](crates/vercel-flags) | [Vercel Flags](https://vercel.com/docs/flags/vercel-flags): typed feature flags |
| [`vercel-flags-core`](crates/vercel-flags-core) | The Vercel Flags evaluation engine, keyed by strings |
| [`vercel-flags-derive`](crates/vercel-flags-derive) | `#[derive(FlagSet)]` for `vercel-flags` |
| [`vercel-oidc`](crates/vercel-oidc) | Vercel OIDC token lookup for the SDKs |
| [`vercel-core`](crates/vercel-core) | Shared HTTP, TLS, retry, credential and error plumbing |

Start with [`vercel-blob`](crates/vercel-blob/README.md) or
[`vercel-flags`](crates/vercel-flags/README.md) and their examples
([blob](crates/vercel-blob/examples), [flags](crates/vercel-flags/examples)).

## Development

Design notes, decisions and test specifications live in [`lat.md/`](lat.md);
the checks CI runs are listed in [`lat.md/dev-process.md`](lat.md/dev-process.md).
See [Contributing](CONTRIBUTING.md) for PR conventions: **breaking changes need
`!` in the PR title and a migration note**. The [release guide](CONTRIBUTING.md#releases)
covers automated alpha releases, explicit stable promotion and the repository
setup required to enable publishing.

Licensed under the [Apache License, Version 2.0](LICENSE).
