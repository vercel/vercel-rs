# vercel-rs

Rust SDKs for [Vercel](https://vercel.com) services. They behave like Vercel's
other SDKs on the wire, with idiomatic Rust interfaces, and build into
portable static binaries.

| Crate | |
|---|---|
| [`vercel`](crates/vercel) | One dependency with each service behind a cargo feature |
| [`vercel-blob`](crates/vercel-blob) | [Vercel Blob](https://vercel.com/docs/vercel-blob) object storage |
| [`vercel-core`](crates/vercel-core) | Shared HTTP, TLS, retry, credential and error plumbing |

Start with [`vercel-blob`](crates/vercel-blob/README.md) and its
[examples](crates/vercel-blob/examples).

## Development

Design notes, decisions and test specifications live in [`lat.md/`](lat.md);
the checks CI runs are listed in [`lat.md/dev-process.md`](lat.md/dev-process.md).

Licensed under MIT.
