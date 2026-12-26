# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0-alpha.3](https://github.com/vercel/vercel-rs/compare/vercel-blob-v0.1.0-alpha.2...vercel-blob-v0.1.0-alpha.3) - 2026-12-26

### Documentation

- Explain that turning off default features also turns off TLS ([#66](https://github.com/vercel/vercel-rs/pull/66))

## [0.1.0-alpha.2](https://github.com/vercel/vercel-rs/compare/vercel-blob-v0.1.0-alpha.1...vercel-blob-v0.1.0-alpha.2) - 2026-12-17

### Added

- Remove the blocking API; document calling the SDK from sync code ([#38](https://github.com/vercel/vercel-rs/pull/38)) (**breaking**)
  `vercel_blob::blocking` and the `blocking` feature are removed. From synchronous code, run the async API on a tokio runtime, as shown in [skills/vercel-rs-blocking](https://github.com/vercel/vercel-rs/blob/main/skills/vercel-rs-blocking/SKILL.md).
- Authenticate with Vercel OIDC through credentials providers ([#21](https://github.com/vercel/vercel-rs/pull/21)) (**breaking**)
  without credentials, `BlobClient::new` / `build` no longer fail; the first request fails with missing credentials instead, as in the other SDKs.

## [0.1.0-alpha.1](https://github.com/vercel/vercel-rs/releases/tag/vercel-blob-v0.1.0-alpha.1) - 2026-10-19

Initial release.
