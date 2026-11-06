# Build Speed

Fast compiles are a product requirement so we and SDK users can iterate and ship quickly; every structural and dependency choice is weighed against compile time.

## Dependency Policy

Dependencies are declared once in the root `[workspace.dependencies]` with `default-features = false`, and each crate opts into only what it uses.

Before adding a crate, check that it is pure Rust (or at least links nothing dynamically), builds for `*-linux-musl` without system packages, isn't on the [[portability#Rust-Native Dependencies]] ban list, and has an acceptable compile-time cost.

- reqwest without default features: no HTTP/2 (drops `h2`), cookies or charset handling unless explicitly enabled.
- Response compression (gzip, deflate, brotli) is a default `compression` feature: it costs about 0.3 s of cold build but halves or better compressible downloads, which the Blob CDN brotli-encodes. No `zstd`: its only backend is C.
- Avoid proc-macro-heavy crates and umbrella crates: no `async-trait` (use boxed futures), no `futures` umbrella.
- `serde` derive is allowed in service crates for typed responses (vercel-core stays derive-free). Public streams use `futures-core`; implementation combinators use `futures-util` with only `alloc`, already enabled by reqwest. No executor or proc-macro features.
- File sources use `tokio-util::io::ReaderStream`, already built by default response compression. Minimal builds also enable `io` so file uploads never depend on the compression feature.
- vercel-blob uses `time` with `parsing` for RFC 3339 and the dependency-free `httpdate` for HTTP dates. Date crates stay out of public signatures; calendar parsing is maintained upstream rather than in the SDK.
- Temporary downloads use `tempfile` without its optional `getrandom` feature (its fastrand naming matches the existing strategy). Its Rust-only OS wrappers preserve static musl builds; shared file ownership and persistence avoid platform-specific cleanup logic in the SDK.
- Mock HTTP parsing and normal replies use `hyper`/`hyper-util`/`http-body-util`, already in reqwest's graph, with `hyper/server` enabled only for tests. Raw socket replies remain for transport fault injection.
- Prefer small crates (`backon`, `secrecy`, `fastrand`-class) over large frameworks; e.g. `reqwest-retry` was rejected for pulling `anyhow`, `async-trait` and `futures`.
- Vercel Flags adds only small pure-Rust crates: `regress` (JavaScript regex, needed for parity), `arc-swap` and `crossbeam-queue` (lock-free shared state, as [[api-design#Rust Idioms]] forbids locks) and `xxhash-rust` (`xxh32` only); about 1.5 s cold. The `derive` feature's `syn`/`quote` are already built for `serde_derive`.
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

CI (`.github/workflows/ci.yml`) splits fast checks from slow ones and caches dependencies; opt-in release automation keeps shipping cheap through reviewed release PRs.

- Jobs:
  - `lint`: fmt, clippy over a feature matrix, rustdoc with `-D warnings`
  - `test`: Linux, macOS and Windows; default and bundled-roots-only features
  - `msrv`: `cargo check` on `rust-version`
  - `musl`: runs `scripts/ci-musl.sh`
  - `lat`: `lat check`
  - `zizmor`: workflow security audit ([[standards#CI Supply Chain]])
  - `pr-policy-tests`: Node tests of the actual inline body check ([[pr-policy-tests]])
  - `release-policy`: action-semantic-pull-request titles, migration notes and release acknowledgment
  - `api-compatibility`: cargo-semver-checks enforces stable release PR version bumps against a prior SDK tag
- Caching: `Swatinem/rust-cache` caches dependencies, saved only from `main` so PRs don't evict it. The musl job caches its registry and target directory keyed on `Cargo.lock` and the toolchain pin.
- Builds use the `ci` profile, with no incremental state and no debuginfo.
- `.github/workflows/release.yml` uses the pinned official release-plz action for version/changelog PRs and dependency-ordered publication. Cargo is the version source; [[releases]] explains opt-in setup, frozen promotion edits and tool-native cancellation/retry without a custom state machine.
