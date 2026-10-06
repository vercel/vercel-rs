# vercel-rs — agent instructions

Rust SDKs for Vercel, designed the Rust way. Design rationale lives in `lat.md/`: read `lat.md/api-design.md`, `lat.md/architecture.md`, `lat.md/runtime.md`, `lat.md/portability.md` and `lat.md/build-speed.md` before changing interfaces, structure or dependencies.

## Scope

- Current scope is **Vercel Blob only**: `vercel-core`, `vercel-blob`, and the `vercel` facade crate. Do not add other services (headers, oidc, api, cache, sandbox, queue, ...) unless asked.
- Vercel SDKs in other languages are behavioural references only; see "Rusty interfaces" below.

## Rusty interfaces, not ports (applies to all existing and future code)

- **Behaviour parity, not interface parity.** Match other Vercel SDKs on the wire: endpoints, headers, payloads, retry rules, defaults, env vars, error semantics. Do **not** copy their names, module layout, call shapes or idioms.
- Design every public API as an experienced Rust developer would expect, following the Rust API Guidelines and popular Rust SDKs (google-cloud-rust, AWS SDK, octocrab, async-stripe): builders plus `.send().await`, `from_env()`, typed structs and enums instead of maps and strings, one `#[non_exhaustive]` error enum per crate, a `blocking` module instead of `_async`/`_sync` twins, explicit context passing.
- When another SDK's idiom has no natural Rust equivalent, choose the Rust design and **record it in the Deviation Log** in `lat.md/api-design.md`. Never "fix" a logged deviation back toward another language's shape.
- Review existing code against `lat.md/api-design.md` whenever you touch it.

## License

MIT, matching vercel-py: `license = "MIT"` in `[workspace.package]`. The root `LICENSE` is copied verbatim from vercel-py; never edit or regenerate it. Every crate directory contains an identical copy (`cp LICENSE crates/<crate>/LICENSE`), because crates.io packages only include files from the crate directory.

## Non-negotiables

1. **Portable, static binaries.** Every crate must build and run on `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` and produce fully static binaries that run in a `FROM scratch` container.
2. **Rust-native over C/system libraries.** Never add a dependency that links a system dynamic library (OpenSSL, libz, libcurl, ...). Prefer pure-Rust crates. Statically compiled C/asm is tolerated only where no production-ready Rust alternative exists (today: crypto, `aws-lc-rs` by default and `ring` opt-in, both built with just a C compiler).
3. **Tokio only.** Async is the primary API and runs on tokio. Do not add runtime abstraction layers or support for other runtimes.
4. **One implementation, two faces.** The blocking API (`blocking` feature) is a thin wrapper over the async implementation; never duplicate logic.
5. **Build speed is a feature.** Every new dependency must justify its compile-time cost.

## Dependency checklist (before adding any crate)

- Declared once in root `[workspace.dependencies]` with `default-features = false`; crates enable only the features they use.
- Pure Rust? If not, does it link anything dynamically? (Must not.)
- Builds for `*-linux-musl` without a system package?
- Compile-time cost acceptable? Avoid proc-macro-heavy and "kitchen sink" crates; no `async-trait`, no `futures` umbrella crate (use `futures-core`/`futures-util` minimal features), no `openssl`, `native-tls`, `libz-sys`, `zstd-sys`, `curl`.
- Banned in the default dependency graph: `openssl-sys`, `openssl`, `native-tls`, `libz-sys`, `zstd-sys`, `curl`. Check with `cargo tree -i <crate>`. `aws-lc-sys` is allowed only as the TLS crypto provider and must stay buildable without cmake (pre-generated bindings).

## Required defaults

- HTTP: `reqwest` with `default-features = false`; HTTP/1.1 only by default (`http2` is opt-in).
- TLS: rustls + **aws-lc-rs** by default (post-quantum key exchange preferred, FIPS-capable), also enabled as reqwest's built-in provider so the app's own `reqwest::Client::new()` never panics. Users never have to install a crypto provider. `ring` is opt-in for unsupported targets. SDK clients get a preconfigured `ClientConfig` and we never install a global `CryptoProvider`. Trust the **host certificate store first** (`native-roots`) so enterprise TLS-terminating proxies work; bundled `webpki-roots` only as a fallback when the host store is empty. Never weaken verification. See `lat.md/portability.md#TLS`.
- Proxies: `HTTP(S)_PROXY`/`NO_PROXY` must keep working (reqwest default); never call `.no_proxy()` in SDK code.
- DNS: system resolver by default; pure-Rust `hickory-dns` is an opt-in feature.
- Compression (if ever added): pure-Rust backends only (`miniz_oxide`, `brotli`); never `zstd`/`libz`.
- Secrets: `secrecy` (built on `zeroize`) for storage; see "Secret storage standard" below.
- Retries: always via `vercel_core::RetryPolicy::run` (built on `backon`, kept out of public signatures). A service supplies only a classifier returning `RetryDecision` (stop / retry / retry after a server delay such as `Retry-After`). Classify reqwest errors with `vercel_core::retry::is_transient`, never with `is_body()`/`is_decode()` alone: a connection lost while reading a body surfaces as a *decode* error, and only the root cause tells it apart from corrupt data. Never hand-roll retry loops or sleeps. Rebuild requests per attempt (fresh token, attempt header). Keep reqwest's default protocol-level retries enabled.
- Never set a `#[global_allocator]` in a library crate.

## API conventions

- Clients are `Clone + Send + Sync` (an `Arc` inside) so they fit in `axum::extract::State`.
- All returned futures are `Send + 'static` (given `'static` inputs); they must work on a `current_thread` runtime (no `block_in_place`, no hidden `tokio::spawn`).
  - A future returned from a `&self` method must not borrow `self`: snapshot what it needs (cheap clones, `Arc`), return `impl Future<Output = ..> + use<..>` listing only the generic params (edition 2024 otherwise captures `&self`'s lifetime), and add a test that `tokio::spawn`s it after the receiver is dropped.
- Public types: `bytes::Bytes`, `http` 1.x, `futures_core::Stream`. Avoid tokio types in public signatures.
- Builders with chained options ending in `.send().await`; `Client::from_env()` and `Client::builder()`.
- Per-crate `Error` enum (`thiserror`, `#[non_exhaustive]`), `Send + Sync + 'static`; `Result<T>` alias.
- Secrets are wrapped in a type whose `Debug` is redacted.
- **No global state**: no process-wide clients, pools, caches or `static` mutable state. Each SDK client builds its own pool unless one is injected (`.http_client(reqwest::Client)`); sharing or singletons are the consumer's choice.
- **Timeouts are overridable at every level**, including on injected or shared pools: per operation > per SDK client > pool default. Apply SDK-level timeouts with `RequestBuilder::timeout` per request, never by rebuilding the pool.

## Coding standards

Rationale lives in `lat.md/standards.md`.

### Errors: never panic in library code

- `unwrap()`, `expect()` and byte-index string slicing are **denied** by workspace lints (tests may unwrap/expect via `clippy.toml`). Also avoid `panic!` and panicking indexing (`v[i]`); use `.get()`.
- Library crates use `thiserror` enums only. `anyhow` is allowed in examples (application code), never in crates.
- Use `?`, `match`, `if let` / `let ... else`. Error messages say what failed and how to fix it.

### UTF-8: never slice strings by byte index

`&s[..n]` panics if `n` is not a char boundary. Truncate by chars, or move to a boundary first:

```rust
let short: String = s.chars().take(80).collect();

let mut end = max_bytes.min(s.len());
while !s.is_char_boundary(end) { end -= 1; }
let short = s.get(..end).unwrap_or_default();
```

Indices returned by `find`/`rfind` on the same string are safe; use `str::get` to stay lint-clean.

### Tests

- Unit tests live in `#[cfg(test)] mod tests` at the bottom of the file; integration tests in `crates/<crate>/tests/`.
- Async tests use `#[tokio::test]`. Its default `current_thread` flavour keeps us honest about runtime compatibility.
- Factor setup into helpers, and encode invariants in assertion helpers.
- Key behaviours get a spec in `lat.md/tests.md` and exactly one `// @lat:` comment at the covering test.
- Network tests are `#[ignore = "requires network"]`.
- Assertions that depend on cargo features select the expected value with `cfg!(feature = "...")`. Every feature combination CI lints is also tested.
- Tests guarding against hangs wrap the call in `tokio::time::timeout`, so a regression fails fast instead of blocking CI.
- Timing tests use tokio's paused clock (`#[tokio::test(start_paused = true)]`) where possible, with inclusive bounds: tokio rounds sleeps up to whole milliseconds. Stress-run any new timing test (hundreds of iterations) before handing it back; a flaky test is a failing test.
- Never mutate the process environment (`set_var` is `unsafe`, which is forbidden). Spawn the test binary as a child process with the variables set; see `honours_ssl_cert_file`.

### Style

- `cargo fmt`; zero clippy warnings (CI uses `-D warnings`).
- Prefer method paths to closures (`.map(Token::from)`), collapse nested `if` / `if let` (let-chains), use `std::mem::take` to move out of `&mut`, return early with `let ... else`.
- Import types with `use` instead of repeating long `crate::...` paths.

### Security: secrets and untrusted input

**Secret storage standard (mandatory for every secret, now and in future additions):** API tokens, OIDC tokens, client secrets, webhook signing keys, passwords, private keys.

- Store secrets only in `vercel_core::Token`, or, for non-bearer secrets, a type wrapping `secrecy::SecretBox` / `SecretString`. **Never** in a plain `String`, `Vec<u8>` or `&'static str` field.
- Secret types: hand-written redacting `Debug`; **no** `Display`, `PartialEq`/`Eq`/`Hash` (comparisons invite timing leaks; use `subtle`'s constant-time eq if ever needed), `Serialize` or `Clone`-into-plain-types. Cheap clones share one allocation (`Arc`) so there is a single copy to wipe.
- Read secret-bearing environment variables with `vercel_core::env::token`, and check presence of any variable that may hold a secret with `vercel_core::env::is_set`. Never use `std::env::var` for them: it copies into a plain `String`, and its invalid-UTF-8 error carries the raw bytes.
- Take ownership when ingesting (`Token::from(String)` zeroizes the source buffer). Do not `.to_string()` / `.to_owned()` an exposed secret. Any transient buffer *we* own that contains a secret (signing input, encoded credentials) is `zeroize::Zeroizing<_>`.
- Expose only at the point of use (`Token::expose()` when building the auth header), and never store the exposed `&str`.
- Keep `secrecy`/`zeroize` types out of public signatures (public API uses our own types) unless explicitly approved.
- Document residual copies honestly: environment variables and reqwest/hyper/rustls request buffers are outside our control. Zeroization is defence-in-depth, not a guarantee.
- Every new secret type gets a test proving it is redacted and `ZeroizeOnDrop` (see `vercel_core::token` tests and `lat.md/tests.md`).

**Leak prevention:**

- Send credentials only via `RequestBuilder::bearer_auth` or a `HeaderValue` marked `set_sensitive(true)`, so they are redacted in `Debug` output.
- Never put secrets in URLs, query strings, error messages, `tracing` fields or panic messages. Log the `x-vercel-id` request id, not headers or bodies.
- Never re-attach credentials on cross-host redirects (reqwest strips sensitive headers; keep it that way).

**Untrusted input:**

- Validate external input before use:
  - validate pathnames (length limits, forbidden sequences);
  - build URLs with `url` / percent-encoding, never by concatenating untrusted strings;
  - create headers with `HeaderValue::try_from`, which rejects CR/LF injection;
  - decode responses into typed structs;
  - bound how much of an untrusted body you buffer.
- Never weaken TLS verification (no `danger_accept_invalid_certs`).

### CI security (GitHub Actions)

- Pin every action to a **full commit SHA** with the exact release as a comment: `uses: actions/checkout@<40-char sha> # v7.0.1`. Never a tag or branch: tags can be moved to point at different code.
- Resolve SHAs from the release tag (dereference annotated tags), prefer the latest release, and read its release notes for breaking changes.
- Every `actions/checkout` sets `persist-credentials: false`; no job needs the token in `.git/config`.
- Workflows declare least-privilege `permissions` (default `contents: read`); never interpolate untrusted `${{ ... }}` (PR titles, branch names) into `run:`; pass values through `env:`.
- Container images run in CI are pinned by digest (`image:tag@sha256:...`).
- The `zizmor` CI job must pass (online audits). Run it locally before pushing workflow changes:
  `GH_TOKEN=$(gh auth token) docker run --rm -v "$PWD:/repo:ro" -w /repo -e GH_TOKEN ghcr.io/zizmorcore/zizmor:<pinned> --no-progress .github`

### Docs

- Every public item has a doc comment (`missing_docs` lint). Non-trivial public APIs get an example; examples must compile (`no_run` when they need network).
- `cargo doc` must pass with `RUSTDOCFLAGS="-D warnings"`.

### Commits and branches

- Conventional commits: `<type>(<scope>): <subject>`, with type one of `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `chore`, `ci`. Scope is the crate without its prefix (`core`, `blob`); add `!` for breaking changes. Changelogs are generated from these.
- Branches: `feature/`, `fix/`, `docs/`, `refactor/`, `test/`, `perf/`, `chore/`.

## Commands

The toolchain is pinned in `rust-toolchain.toml` and installs automatically. Run before handing work back (this is what CI runs):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
./scripts/ci-musl.sh          # needs Docker: musl tests, static-link check, scratch run
lat check                     # knowledge graph links + test specs
```

CI (`.github/workflows/ci.yml`) also lints and tests feature combinations (default, bundled roots only, optional features) on Linux/macOS/Windows, and runs an MSRV check against `rust-version`.

%% lat:begin %%
# Before starting work

- Run `lat search` to find sections relevant to your task. Read them to understand the design intent before writing code.
- Run `lat expand` on user prompts to expand any `[[refs]]` — this resolves section names to file locations and provides context.

# Post-task checklist (REQUIRED — do not skip)

After EVERY task, before responding to the user:

- [ ] Update `lat.md/` if you added or changed any functionality, architecture, tests, or behavior
- [ ] Run `lat check` — all wiki links and code refs must pass
- [ ] Do not skip these steps. Do not consider your task done until both are complete.

---

# What is lat.md?

This project uses [lat.md](https://www.npmjs.com/package/lat.md) to maintain a structured knowledge graph of its architecture, design decisions, and test specs in the `lat.md/` directory. It is a set of cross-linked markdown files that describe **what** this project does and **why** — the domain concepts, key design decisions, business logic, and test specifications. Use it to ground your work in the actual architecture rather than guessing.

# Commands

```bash
lat locate "Section Name"      # find a section by name (exact, fuzzy)
lat refs "file#Section"        # find what references a section
lat search "natural language"  # semantic search across all sections
lat expand "user prompt text"  # expand [[refs]] to resolved locations
lat check                      # validate all links and code refs
```

Run `lat --help` when in doubt about available commands or options.

If `lat search` fails because no API key is configured, explain to the user that semantic search requires a key provided via `LAT_LLM_KEY` (direct value), `LAT_LLM_KEY_FILE` (path to key file), or `LAT_LLM_KEY_HELPER` (command that prints the key). Supported key prefixes: `sk-...` (OpenAI) or `vck_...` (Vercel). If the user doesn't want to set it up, use `lat locate` for direct lookups instead.

# Syntax primer

- **Section ids**: `lat.md/path/to/file#Heading#SubHeading` — full form uses project-root-relative path (e.g. `lat.md/tests/search#RAG Replay Tests`). Short form uses bare file name when unique (e.g. `search#RAG Replay Tests`, `cli#search#Indexing`).
- **Wiki links**: `[[target]]` or `[[target|alias]]` — cross-references between sections. Can also reference source code: `[[src/foo.ts#myFunction]]`.
- **Source code links**: Wiki links in `lat.md/` files can reference functions, classes, constants, and methods in TypeScript/JavaScript/Python/Rust/Go/C files. Use the full path: `[[src/config.ts#getConfigDir]]`, `[[src/server.ts#App#listen]]` (class method), `[[lib/utils.py#parse_args]]`, `[[src/lib.rs#Greeter#greet]]` (Rust impl method), `[[src/app.go#Greeter#Greet]]` (Go method), `[[src/app.h#Greeter]]` (C struct). `lat check` validates these exist.
- **Code refs**: `// @lat: [[section-id]]` (JS/TS/Rust/Go/C) or `# @lat: [[section-id]]` (Python) — ties source code to concepts

# Test specs

Key tests can be described as sections in `lat.md/` files (e.g. `tests.md`). Add frontmatter to require that every leaf section is referenced by a `// @lat:` or `# @lat:` comment in test code:

```markdown
---
lat:
  require-code-mention: true
---
# Tests

Authentication and authorization test specifications.

## User login

Verify credential validation and error handling for the login endpoint.

### Rejects expired tokens
Tokens past their expiry timestamp are rejected with 401, even if otherwise valid.

### Handles missing password
Login request without a password field returns 400 with a descriptive error.
```

Every section MUST have a description — at least one sentence explaining what the test verifies and why. Empty sections with just a heading are not acceptable. (This is a specific case of the general leading paragraph rule below.)

Each test in code should reference its spec with exactly one comment placed next to the relevant test — not at the top of the file:

```python
# @lat: [[tests#User login#Rejects expired tokens]]
def test_rejects_expired_tokens():
    ...

# @lat: [[tests#User login#Handles missing password]]
def test_handles_missing_password():
    ...
```

Do not duplicate refs. One `@lat:` comment per spec section, placed at the test that covers it. `lat check` will flag any spec section not covered by a code reference, and any code reference pointing to a nonexistent section.

# Section structure

Every section in `lat.md/` **must** have a leading paragraph — at least one sentence immediately after the heading, before any child headings or other block content. The first paragraph must be ≤250 characters (excluding `[[wiki link]]` content). This paragraph serves as the section's overview and is used in search results, command output, and RAG context — keeping it concise guarantees the section's essence is always captured.

```markdown
# Good Section

Brief overview of what this section documents and why it matters.

More detail can go in subsequent paragraphs, code blocks, or lists.

## Child heading

Details about this child topic.
```

```markdown
# Bad Section

## Child heading

Details about this child topic.
```

The second example is invalid because `Bad Section` has no leading paragraph. `lat check` validates this rule and reports errors for missing or overly long leading paragraphs.
%% lat:end %%
