# vercel-core

Shared plumbing for the [Vercel Rust SDKs](https://github.com/vercel/vercel-rs):
connection pools with portable TLS defaults, retries with backoff, zeroizing
credentials and error types.

Most applications use a service crate such as
[`vercel-blob-rs`](https://crates.io/crates/vercel-blob-rs) (or the
[`vercel`](https://crates.io/crates/vercel) facade) and never depend on this
crate directly. See the [API documentation](https://docs.rs/vercel-core) for
its features (TLS providers, root stores, compression, HTTP/2, DNS, proxies).

Minimum supported Rust version: 1.88. Licensed under MIT.
