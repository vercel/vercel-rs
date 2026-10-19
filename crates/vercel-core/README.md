# vercel-core

Shared plumbing for the [Vercel Rust SDKs](https://github.com/vercel/vercel-rs):
connection pools with portable TLS defaults, retries with backoff, zeroizing
credentials and error types.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

Most applications use a service crate such as
[`vercel-blob-rs`](https://crates.io/crates/vercel-blob-rs) (or the
[`vercel`](https://crates.io/crates/vercel) facade) and never depend on this
crate directly. See the [API documentation](https://docs.rs/vercel-core) for
its features (TLS providers, root stores, compression, HTTP/2, DNS, proxies).

Minimum supported Rust version: 1.88. Licensed under the [Apache License, Version 2.0](LICENSE).
