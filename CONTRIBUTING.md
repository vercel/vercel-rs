# Contributing

Thanks for helping build the Vercel Rust SDKs. Project knowledge (design, conventions, test specs) lives in the [`lat.md/`](lat.md/) knowledge graph; [`lat.md/dev-process.md`](lat.md/dev-process.md) covers the workflow, the checks to run and the coding conventions.

## Setup

- [rustup](https://rustup.rs). The pinned toolchain in `rust-toolchain.toml` installs itself.
- Docker, for the musl/static-binary gate.
- [lat](https://www.npmjs.com/package/lat.md): `npm i -g lat.md`.

No system libraries (OpenSSL etc.) are needed, and none may be added.

## Pull requests

1. Branch from `main` (`feature/…`, `fix/…`, `docs/…`, …).
2. Make focused changes with tests, update `lat.md/`, and run the checks in [`dev-process.md#Commands`](lat.md/dev-process.md#commands).
3. Use [Conventional Commits](https://www.conventionalcommits.org) (`feat(blob): …`, `fix(core): …`; `!` for breaking changes).
4. Open a PR; CI must be green.
