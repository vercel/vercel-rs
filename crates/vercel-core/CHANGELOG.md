# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0-alpha.3](https://github.com/vercel/vercel-rs/compare/vercel-core-v0.1.0-alpha.2...vercel-core-v0.1.0-alpha.3) - 2026-12-26

### Fixed

- Survive a lost keepalive probe on silent responses ([#72](https://github.com/vercel/vercel-rs/pull/72))

### Documentation

- Explain that turning off default features also turns off TLS ([#66](https://github.com/vercel/vercel-rs/pull/66))

## [0.1.0-alpha.2](https://github.com/vercel/vercel-rs/compare/vercel-core-v0.1.0-alpha.1...vercel-core-v0.1.0-alpha.2) - 2026-12-17

### Added

- Move OIDC token exchange into vercel-core ([#63](https://github.com/vercel/vercel-rs/pull/63))
- Remove the blocking API; document calling the SDK from sync code ([#38](https://github.com/vercel/vercel-rs/pull/38)) (**breaking**)
  `vercel_core::blocking` and the `blocking` feature are removed. From synchronous code, run the async API on a tokio runtime, as shown in [skills/vercel-rs-blocking](https://github.com/vercel/vercel-rs/blob/main/skills/vercel-rs-blocking/SKILL.md).
- Mint OIDC tokens by invoking CLI (feature local-refresh) ([#23](https://github.com/vercel/vercel-rs/pull/23))
- Drop `OidcTokenRequest::expiration_buffer`; re-read the token file every 5 minutes ([#28](https://github.com/vercel/vercel-rs/pull/28)) (**breaking**)
  `OidcTokenRequest::expiration_buffer` is removed. Check
the token's expiry yourself if a job needs it to last.
- OIDC token lookup through the shared Context ([#20](https://github.com/vercel/vercel-rs/pull/20))
- Also have a shared Context for blocking ([#18](https://github.com/vercel/vercel-rs/pull/18)) (**breaking**)
- Make all clients use a centralized `Context` for credentials and pooling ([#17](https://github.com/vercel/vercel-rs/pull/17)) (**breaking**)

### Fixed

- Identify Rust in SDK user agents ([#60](https://github.com/vercel/vercel-rs/pull/60))

## [0.1.0-alpha.1](https://github.com/vercel/vercel-rs/releases/tag/vercel-core-v0.1.0-alpha.1) - 2026-10-19

Initial release.
