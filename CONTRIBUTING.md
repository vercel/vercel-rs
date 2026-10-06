# Contributing

Thanks for helping build the Vercel Rust SDKs. The detailed rules live in [AGENTS.md](AGENTS.md) (they apply to humans too), and design rationale lives in [`lat.md/`](lat.md/).

## Setup

- [rustup](https://rustup.rs). The pinned toolchain in `rust-toolchain.toml` installs itself.
- Docker, for the musl/static-binary gate.
- [lat](https://www.npmjs.com/package/lat.md): `npm i -g lat.md`.

No system libraries (OpenSSL etc.) are needed, and none may be added.

## Workflow

1. Branch from `main`: `feature/…`, `fix/…`, `docs/…`, `refactor/…`, `test/…`, `perf/…`, `chore/…`.
2. Make focused changes with tests. Update `lat.md/` when behaviour or design changes.
3. Run the checks:

   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
   cargo test --workspace --locked
   ./scripts/ci-musl.sh
   lat check
   ```

4. Commit with [Conventional Commits](https://www.conventionalcommits.org): `feat(blob): add multipart uploads`, `fix(core): …`; add `!` for breaking changes.
5. Open a PR. CI must be green.
