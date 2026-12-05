# Dev Process

How to work in this repository: principles every change must respect, the checks to run, and the coding and testing conventions. Design rationale lives in the linked sections.

## Principles

Non-negotiable properties of every crate; a change that breaks one is wrong even if tests pass.

1. **Portable, static binaries**: builds and runs on `x86_64`/`aarch64-unknown-linux-musl` and in `FROM scratch` images ([[portability]]).
2. **Rust-native over C/system libraries**: never link a system dynamic library; statically built C only for crypto ([[portability#Rust-Native Dependencies]]).
3. **Tokio only**, async-first, with a blocking facade over the same implementation ([[runtime]]).
4. **Rusty interfaces, behaviour parity**: match other Vercel SDKs on the wire, never their interface shape ([[api-design]]).
5. **Secure by default**: secrets zeroized and redacted, host trust store first, hardened CI ([[standards]]).
6. **Build speed is a feature**: every dependency justifies its compile-time cost ([[build-speed]]).

## Workflow

Every change follows the same loop, so the knowledge graph and the code never drift apart.

1. Find the relevant design sections with `lat search` / `lat section` before writing code.
2. When touching existing code, review it against [[api-design]] and [[standards]] and fix violations you find, not just the change at hand.
3. Update `lat.md/` for any change in behaviour, design or tests, and record intentional interface differences in [[api-design#Deviation Log]].
4. Run [[dev-process#Commands]] before handing work back.
5. Use a Conventional Commit PR title; breaking changes require `!` and a migration note ([[standards#Commits And Branches]]). Follow [[releases]] for release review, explicit breaking-change acknowledgment and stable promotion; production publishing requires the setup in [[releases#Repository Setup]].

## Commands

The toolchain is pinned in `rust-toolchain.toml` and installs automatically; these are the checks CI runs.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
./scripts/ci-musl.sh          # Docker: musl tests, static-link check, scratch run
lat check                     # knowledge graph links + test specs
```

Workflow changes also need the zizmor audit ([[standards#CI Supply Chain]]):

```bash
GH_TOKEN=$(gh auth token) docker run --rm -v "$PWD:/repo:ro" -w /repo -e GH_TOKEN \
  ghcr.io/zizmorcore/zizmor:<pinned in ci.yml> --no-progress .github
```

CI additionally lints and tests feature combinations on Linux, macOS and Windows and checks the MSRV; see [[build-speed#CI And Release]].

## Coding Conventions

Library code never panics, never slices strings by byte index, and follows rustfmt and clippy with zero warnings.

### Errors

Failures surface as `Result`s, because a panic inside an SDK takes down the user's server ([[standards#Lints]]).

- `unwrap()`/`expect()` are denied outside tests. Also avoid `panic!` and panicking indexing (`v[i]`); use `.get()`.
- Library crates use `thiserror` enums only; `anyhow` is for examples (application code), never crates.
- Use `?`, `match`, `if let` / `let ... else`. Error messages say what failed and how to fix it.

### UTF-8 Strings

`&s[..n]` panics when `n` is not a char boundary, so byte-index slicing is denied (`string_slice`).

```rust
let short: String = s.chars().take(80).collect();

let mut end = max_bytes.min(s.len());
while !s.is_char_boundary(end) { end -= 1; }
let short = s.get(..end).unwrap_or_default();
```

Indices from `find`/`rfind` on the same string are boundaries; still use `str::get` to stay lint-clean.

### Style

rustfmt formatting and zero clippy warnings (`-D warnings` in CI), plus a few idioms clippy does not enforce.

- Prefer method paths to closures (`.map(Token::from)`), collapse nested `if` / `if let` into let-chains, return early with `let ... else`, use `std::mem::take` to move out of `&mut`.
- Import types with `use` instead of repeating long `crate::...` paths.

## Testing

Tests prove behaviour on every supported platform and feature combination; key behaviours are specified in [[tests]].

- Unit tests live in `#[cfg(test)] mod tests` at the bottom of the file; integration tests in `crates/<crate>/tests/`.
- Async tests use `#[tokio::test]`; its default `current_thread` flavour keeps us honest about [[runtime#Runtime Compatibility Rules]].
- Factor setup into helpers and encode invariants in assertion helpers.
- Key behaviours get a spec in [[tests]] and exactly one `// @lat:` comment at the covering test.
- Network tests are `#[ignore = "requires network"]`.
- Feature-dependent assertions pick the expected value with `cfg!(feature = "...")`; every feature combination CI lints is also tested.
- Tests guarding against hangs wrap the call in `tokio::time::timeout`, so a regression fails fast instead of blocking CI.
- Timing tests use the paused clock (`#[tokio::test(start_paused = true)]`) with inclusive bounds, since tokio rounds sleeps up to whole milliseconds. Stress-run new timing tests hundreds of times; a flaky test is a failing test.
- Never mutate the process environment (`set_var` is `unsafe`, which is forbidden): spawn the test binary as a child with the variables set, as `honours_ssl_cert_file` does.
- Prefer socket-free tests where possible (e.g. `reqwest::Body::wrap`), so they also run in sandboxes that forbid listening sockets.

## Lat Preview

Every PR gets a rendered Lat UI of its `lat.md/` changes against the merge-base, plus the workspace's rustdoc with its changes marked, linked from a PR comment so reviewers can read both.

`.github/workflows/lat-preview.yml` builds the site with `lat ui build static --git-diff` from a pinned lat.md release. It force-updates a one-commit orphan branch `lat-preview-pr/<PR#>` holding the site as a tarball that the preview project's build unpacks, creating the commit through the REST Git API so GitHub signs it (the enterprise ruleset requires signed commits), waits for Vercel's GitHub Deployment of that commit, and upserts the comment. The branch is deleted when the PR closes. It needs only `GITHUB_TOKEN`; Vercel deployment protection gates access.

The same site carries rustdoc under `/rustdoc/`, built as docs.rs would: nightly, one `cargo doc --no-deps` per crate with its `[package.metadata.docs.rs]` features and rustdoc-args, `-Zrustdoc-map` for docs.rs links to dependencies, and `--enable-index-page`. The comment links directly to each crate whose directory the PR's diff (against the merge-base) touches; crates affected only through a dependency aren't listed. A rustdoc failure (e.g. a nightly regression) is non-fatal: the Lat preview still deploys and the comment links the failed run.

The rustdoc is a diff against the merge-base. `.github/scripts/build-rustdoc.sh` documents both commits (the merge-base in a worktree, sharing the target directory so dependencies compile once), and `.github/scripts/rustdoc_diff` writes a copy of the head docs with added, removed and modified items marked in place, removed items and pages carried over from the base, and `rdd-index.html` listing every change. The comment leads with that index and its change count. Each page has a control that steps through its changes (`n`/`p`) and can hide the markup to show the plain docs. Pages match by path and items by rustdoc anchor id, comparing text only, so both sides must come from the same toolchain. Auto-trait impls (`Freeze`, `Send`, ...) are compared without the bounds nightly rustdoc derives from a type's private fields (`*const ArcInner<Inner> is !null: Freeze`); only bounds on the impl's own type parameters and their associated types count, so a private field change isn't reported as an API change. The tool needs `lxml`, installed from a hash-pinned `requirements.txt`. If the merge-base docs or the diff fail, the preview falls back to the plain head docs and the comment says so.

The Vercel project is `vercel-rs-lat-preview` in `vercel-internal-playground`, with Root Directory `lat.md` and GitHub Deployments (`gitProviderOptions.createDeployments`) enabled. That setting is how the workflow learns the URL. Pull Request Comments (`gitComments.onPullRequest`) are off, so the Vercel bot doesn't report the skipped build on every PR. The committed [`lat.md/vercel.toml`](vercel.toml) (`ignoreCommand = "exit 0"`) makes the project skip normal branches; the artifact branch carries the real build config. Fork PRs get a read-only token and are not supported.

## License

Apache-2.0: `license = "Apache-2.0"` in `[workspace.package]`, for its explicit patent grant and Vercel's precedent in the AI SDK.

The root `LICENSE` is the full license text, verbatim from <https://www.apache.org/licenses/LICENSE-2.0.txt> (SHA-256 `cfc7749b…3d30`), so GitHub and license scanners identify it; never edit or regenerate it. There is no `NOTICE` file. Every crate directory holds an identical copy (`cp LICENSE crates/<crate>/LICENSE`), because crates.io packages only include files from the crate directory.
