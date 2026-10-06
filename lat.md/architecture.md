# Architecture

vercel-rs is a Cargo workspace of small, focused SDK crates for Vercel services. It matches the behaviour of Vercel's other SDKs but is structured like popular Rust SDKs.

## Scope

The first milestone ships only Vercel Blob: [[architecture#Crates#vercel-core]], [[architecture#Crates#vercel-blob]] and the [[architecture#Crates#vercel facade]].

Other Vercel services offered by other-language SDKs (headers, oidc, cache, functions, projects/deployments API, sandbox, queue, workflow, connect) are deferred. Blob authenticates with `BLOB_READ_WRITE_TOKEN` only, so headers and oidc are not blob dependencies.

## Workspace Layout

All crates live under `crates/`, share one version via `[workspace.package]`, and declare third-party deps once in `[workspace.dependencies]`.

```
vercel-rs/
├── Cargo.toml            # workspace: deps, lints, profiles
├── LICENSE               # MIT, verbatim from vercel-py (copied into each crate)
├── AGENTS.md             # agent rules (scope, portability, runtime, deps)
├── lat.md/               # this knowledge graph
└── crates/
    ├── vercel-core/      # shared plumbing
    ├── vercel-blob/      # Blob SDK (async + `blocking` feature)
    │   ├── tests/        # wiremock-based integration tests
    │   └── examples/     # axum proxy, sync script, multipart
    └── vercel/           # facade, re-exports behind features
```

This mirrors google-cloud-rust (shared `gax` core + per-service crates) and async-stripe (crates split to cut compile time). Splitting keeps users' builds small: they compile only the services they enable. See [[build-speed]].

## Crates

Each crate has a single responsibility; the dependency graph is `vercel` → `vercel-blob` → `vercel-core`.

### vercel-core

Shared plumbing: HTTP client construction, TLS selection, retry/backoff, redacted tokens, base errors and the `User-Agent`.

It owns the [[portability#TLS]] decisions so every service crate inherits the same portable defaults. It must stay small: no service-specific logic, no serde derive, and only tokio's timer (for retry sleeps).

- `http`: [[crates/vercel-core/src/http.rs#builder]] and [[crates/vercel-core/src/http.rs#build_client]] create connection pools with SDK defaults (TLS, 60 s total request timeout, 10 s connect timeout); see [[api-design#Connection Pools And Timeouts]]. `user_agent` appends the detected coding agent.
- `tls`: [[crates/vercel-core/src/tls.rs#TlsConfig]] (host roots, extra roots, fallback).
- `retry`: [[crates/vercel-core/src/retry.rs#RetryPolicy#run]] drives retries with capped exponential backoff and 0–100% jitter. It is built on `backon`, which stays out of the public API. Services pass only a classifier returning a [[crates/vercel-core/src/retry.rs#RetryDecision]] (stop / retry / retry after a server delay). reqwest's built-in protocol-level retries stay enabled underneath.
- `token`: [[crates/vercel-core/src/token.rs#Token]] (zeroized on drop, redacted `Debug`; see [[standards#Secrets Handling]]) and [[crates/vercel-core/src/token.rs#TokenProvider]], resolved before every attempt.
- `error`: [[crates/vercel-core/src/error.rs#Error]] and [[crates/vercel-core/src/error.rs#ApiError]], parsed from Vercel's `{"error": {"code", "message"}}` bodies.
- `env`: [[crates/vercel-core/src/env.rs#token]] and [[crates/vercel-core/src/env.rs#is_set]] read the environment without leaving secret copies.
- `agent`: [[crates/vercel-core/src/agent.rs#detect_agent_name]] mirrors `@vercel/detect-agent`, reading values only of non-secret variables.

vercel-core holds no global state: there is no process-wide pool. A component with its own runtime (the blocking facade) builds its own pool so pooled connections never outlive their runtime.

### vercel-blob

The Vercel Blob SDK. Async-first on tokio with an opt-in `blocking` wrapper; behaviour follows [[blob]].

Planned modules: `client` (client + builder), `body` (upload bodies), `ops/` (put, get, head, list, delete, copy, create_folder, upload_file, download_file), `multipart`, `types`, `error`, `blocking`.

### vercel facade

The `vercel` crate re-exports service crates behind cargo features (`blob` today), so users can depend on one crate and pick services.

It contains no logic of its own.

## Interface Shape

Behaviour follows Vercel's other SDKs; interface shape follows Rust conventions. See [[api-design]] for the rules and the deviation log.
