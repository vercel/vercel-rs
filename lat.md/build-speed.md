# Build Speed

Fast compiles are a product requirement so we and SDK users can iterate and ship quickly; every structural and dependency choice is weighed against compile time.

## Dependency Policy

Dependencies are declared once in the root `[workspace.dependencies]` with `default-features = false`, and each crate opts into only what it uses.

Before adding a crate, check that it is pure Rust (or at least links nothing dynamically), builds for `*-linux-musl` without system packages, isn't on the [[portability#Rust-Native Dependencies]] ban list, and has an acceptable compile-time cost.

- reqwest without default features: no HTTP/2 (drops `h2`), cookies or charset handling unless explicitly enabled.
- Response compression (gzip, deflate, brotli) is a default `compression` feature: it costs about 0.3 s of cold build but halves or better compressible downloads ([[performance#Findings#Compressed Downloads]]). No `zstd`: its only backend is C.
- Avoid proc-macro-heavy crates and umbrella crates: no `async-trait` (use boxed futures), no `futures` umbrella.
- `serde` derive is allowed in service crates for typed responses (vercel-core stays derive-free). Streams use `futures-core` and hand-written `Stream` impls, not `futures-util`.
- vercel-blob adds no crate to the graph (`sync_wrapper` included): everything it uses (`serde`, `fastrand`, `futures-core`, `http-body`) was already built for vercel-core, and timestamps are parsed in-crate rather than via a date crate.
- Prefer small crates (`backon`, `secrecy`, `fastrand`-class) over large frameworks; e.g. `reqwest-retry` was rejected for pulling `anyhow`, `async-trait` and `futures`.
- TLS: aws-lc-rs was chosen over the faster-building `ring` for security and zero-setup, a deliberate trade of about 6 s per cold build; see [[portability#TLS#Crypto Provider]].

## Crate Splitting

Services are separate crates so they compile in parallel and users only build what they enable, as async-stripe does.

Examples live in each crate's `examples/` directory. `cargo build` skips them, but `cargo test` builds them to prove they compile, so examples use only dependencies the tests already need; heavyweight demo dependencies (e.g. axum) stay out.

## Profiles

Cargo profiles are tuned for iteration rather than debugger fidelity.

- `dev`: `debug = "line-tables-only"`; dependencies get `debug = false`.
- `ci`: inherits `dev`, `incremental = false`, `debug = false` (CI is cold and never reuses incremental state; same idea as google-cloud-rust).
- `release`: thin LTO.

## CI And Release

CI (`.github/workflows/ci.yml`) splits fast checks from slow ones and caches dependencies; releases are automated so shipping is cheap.

- Jobs:
  - `lint`: fmt, clippy over a feature matrix, rustdoc with `-D warnings`
  - `test`: Linux, macOS and Windows; default and bundled-roots-only features
  - `msrv`: `cargo check` on `rust-version`
  - `musl`: runs `scripts/ci-musl.sh`
  - `lat`: `lat check`
  - `zizmor`: workflow security audit ([[standards#CI Supply Chain]])
- Caching: `Swatinem/rust-cache` caches dependencies, saved only from `main` so PRs don't evict it. The musl job caches its registry and target directory keyed on `Cargo.lock` and the toolchain pin.
- Builds use the `ci` profile, with no incremental state and no debuginfo.
- Planned: release-plz (release PRs from conventional commits) and `cargo-semver-checks`.
