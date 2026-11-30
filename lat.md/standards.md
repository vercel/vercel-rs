# Standards

Code-quality and security rules enforced by lints and CI, and the reasons behind them. Day-to-day conventions live in [[dev-process]].

## Lints

Workspace lints turn whole bug classes into compile errors; every crate opts in with `[lints] workspace = true`.

- `unwrap_used`, `expect_used`, `string_slice`: **deny**. A panic inside an SDK takes down the user's server, so failures must surface as errors. Tests may unwrap (`clippy.toml`).
- `unsafe_code`: **forbid**. Nothing here needs it.
- `missing_docs`, `missing_debug_implementations`, `unreachable_pub`, `clippy::all`, `dbg_macro`, `todo`: warn, and CI fails on them (`-D warnings`).

The toolchain is pinned in `rust-toolchain.toml` so every machine gets identical lint and format results. Users only need `rust-version` (the MSRV), which CI checks separately.

## Secrets Handling

Credentials must never leak through logs, errors or debug output, and our own copies are wiped from memory when no longer needed.

### Storage

Every secret (API and OIDC tokens, client secrets, signing keys, passwords) lives in [[crates/vercel-core/src/token.rs#Token]] or a type wrapping `secrecy::SecretBox`, never a plain `String` or `Vec<u8>`.

- `secrecy` (RustCrypto, built on `zeroize`) wipes the bytes with volatile writes on drop. It is pure Rust and `forbid(unsafe_code)`; `zeroize`'s internal `unsafe` sits outside our crates.
- `Token` is an `Arc<SecretString>`, so clones share one allocation and there is exactly one copy to wipe, when the last clone drops.
- Ingesting a `String` copies it into an exact-size secret and zeroizes the source, spare capacity included. A direct conversion could reallocate and free an unwiped buffer.
- Redacting `Debug`; no `Display`, `PartialEq`, `Hash` or `Serialize`, to avoid accidental exposure and timing leaks.
- Environment variables that may hold secrets go through [[crates/vercel-core/src/env.rs#token]] or [[crates/vercel-core/src/env.rs#is_set]]. `std::env::var` would copy the value into a plain `String`, and on invalid UTF-8 return the raw bytes inside its error, both freed unwiped.
- Never `.to_string()` an exposed secret; call `Token::expose()` only where the auth header is built and never store the result. Transient buffers we own that hold secrets are `zeroize::Zeroizing<_>`. If comparison is ever needed, use constant-time equality (`subtle`).
- `secrecy` stays an implementation detail: it is pre-1.0, and keeping it out of public signatures protects users from its breaking releases.
- Every new secret type gets tests proving it is redacted and `ZeroizeOnDrop` ([[tests#vercel-core#Token memory is zeroized on drop]]).

### Residual Copies

Zeroization protects the long-lived copy a client holds (core dumps, swap, heap disclosure). It cannot clean copies outside our control.

- **Process environment**: tokens read from env vars stay there for the life of the process.
- **In-flight requests**: reqwest formats the `Authorization` header into its own buffer, and hyper and rustls copy it into write buffers. These are freed, not wiped.
- **Rejected**: page locking (`mlock`), which needs libc and per-OS limits; see [[portability#Rust-Native Dependencies]].

### Leak Prevention

Logs and errors routinely flow to third-party observability tools, so secrets must never reach them.

Credentials go out only over HTTPS for data-derived URLs (a private blob download refuses `http://`; only an explicitly configured API URL may be plain HTTP), and only via `bearer_auth` or a `HeaderValue` marked `set_sensitive(true)`: reqwest redacts them in `Debug` and strips them on cross-host redirects, which must never be re-attached. Secrets never appear in URLs, error messages, `tracing` fields or panics; log the `x-vercel-id` request id instead. Types holding credentials hand-write `Debug`.

## Input Validation

Everything from users or the network is untrusted until validated, so malformed input becomes an error instead of a malformed request.

Validate pathnames and options before sending. Build URLs with `url`/percent-encoding, create headers with `HeaderValue::try_from` (rejects CR/LF header injection), decode responses into typed structs, and bound how much of an untrusted body is buffered.

## CI Supply Chain

CI runs third-party code with access to our repository, so workflows are hardened against tampered actions and token leaks, and audited on every change.

- Actions are pinned to full commit SHAs with the release as a comment (`actions/checkout@<sha> # v7.0.1`). Tags are mutable: during review, `actions/checkout@v4` and `Swatinem/rust-cache@v2` resolved to different commits than a scan a short while earlier. Resolve SHAs from release tags (dereference annotated tags) and read the release notes before bumping.
- Checkouts use `persist-credentials: false`, so the job token never lands in `.git/config` where later steps or artifacts could read it.
- Least-privilege `permissions: contents: read`, widened per job only where a write is needed ([[releases#Repository Setup#Workflow Token]]); untrusted `${{ ... }}` values (PR titles, branch names) reach `run:` only through `env:`. Container images run by workflows are pinned by digest.
- The privileged release workflow uses successful main CI events or explicit retries; it validates main ancestry and CI success before running on a selected commit. It consumes no upstream artifacts or untrusted PR code. The one workflow_run audit suppression documents this boundary ([[releases#Repository Setup]]).
- The `zizmor` job runs zizmor's online audits (impostor commits, known-vulnerable actions, stale pins) and fails on any finding; the workflow is clean even under the `pedantic` persona.
- Dependency scanning: Socket and the Vercel security review run on every PR; osv-scanner over `Cargo.lock` reported no known vulnerabilities.

## Documentation

Every public item is documented and non-trivial APIs carry compiling examples, so docs.rs is the primary reference for users.

`missing_docs` plus `RUSTDOCFLAGS="-D warnings"` in CI keep docs complete and intra-doc links valid. Examples that need the network are `no_run`, so they still compile.

Each published crate has a README for crates.io; those with code are compiled as doctests (`#[doc = include_str!("../README.md")]` under `cfg(doctest)`), so they cannot go stale. docs.rs builds with `--cfg docsrs` and `doc_cfg`, labelling feature-gated items such as `blocking`. Crate docs link examples on GitHub, since repository paths mean nothing on docs.rs.

While releases are alphas, READMEs and crate docs open with the [[releases#Experimental Notice]].

### Crate Index

Each crate's top-level docs carry a hand-written index: a table that groups the items at the crate root by role, each one linked.

rustdoc lists a module's items by kind and then alphabetically, with no way to group or reorder them, so a root that holds every type users name ([[api-design#Rust Idioms]]) puts clients, handles, results and streams in one flat list. The index sits after the opening example, uses rows such as client, handles, snapshots of state, inputs, results, streams, errors and request builders, and is updated whenever an item is added to the root. vercel-sandbox has one; vercel-blob, vercel-drives and vercel-core still need theirs.

## Commits And Branches

Conventional Commits (`feat(blob): …`, `fix(core)!: …`) make history scannable and drive generated changelogs and semver bumps at release time.

Types follow action-semantic-pull-request's Conventional Commit defaults: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `chore`, `ci`, `revert`. The scope is the crate without its `vercel-` prefix; `!` marks breaking changes. Changelogs rely on this: a scoped commit appears only in that crate's changelog, an unscoped one in every crate's ([[releases#Changelogs]]).

Use Conventional Commit PR titles and squash ordinary code PRs with that title; individual working commits need not be conventional. Release PRs are squash-merged too ([[releases#Developer Flow]]). Breaking changes require `!` before the colon in the PR title and final squash title, plus a migration note describing affected APIs/behavior, old/new usage and required user changes (or no direct replacement).

The PR template and `CONTRIBUTING.md` advertise this rule. Preserve migration notes in the squash commit's `BREAKING CHANGE:` footer for git-cliff's changelog; reviewers correct missing notes. Release-plz PRs require acknowledgment of compatibility/migrations, and stable bumps must satisfy the API check. See [[releases#Breaking Changes]] for policy and CI enforcement.

Branch prefixes (`feature/`, `fix/`, …) mirror the commit types.
