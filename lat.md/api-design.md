# API Design

vercel-rs interfaces are designed to be idiomatic Rust. Vercel SDKs in other languages are references for behaviour, never templates for interface shape.

## Behaviour Parity, Not Interface Parity

Match what other Vercel SDKs *do* on the wire. Do not copy how they *look* to their users.

Must match: endpoints, headers, request and response formats, retry rules, defaults, environment variables, and error semantics. Users and Vercel support expect the same behaviour from every SDK.

Free to differ: names, module layout, call shapes, types, and how options, errors, sync/async and pagination are expressed. When another language's idiom has no natural Rust equivalent, design the Rust way and record it in [[api-design#Deviation Log]]; never "fix" a logged deviation back toward another language's shape.

## Rust Idioms

Follow the Rust API Guidelines and the conventions of popular Rust SDKs: google-cloud-rust, the AWS SDK, octocrab, async-stripe.

- **Construction**: `Client::builder()...build()?` and `Client::from_env()?`. No constructors with long positional or optional argument lists.
- **Sharing**: clients are `Clone + Send + Sync` (an `Arc` inside), so they fit in `axum::extract::State`.
- **Operations**: request builders with chained setters, finished by `.send().await`. Required inputs are method arguments; optional inputs are setters.
- **Types over strings**: enums for closed sets (e.g. `Access::Public`), newtypes for secrets ([[crates/vercel-core/src/token.rs#Token]]), typed structs for responses. No untyped maps in public results. A raw-JSON escape hatch is allowed only alongside the typed API.
- **Errors**: one `#[non_exhaustive]` enum per crate (`thiserror`, `Send + Sync + 'static`, with a `Result<T>` alias), with predicates like `is_not_found()`. No exception-style hierarchies or stringly error codes.
- **Ownership**: accept `impl Into<String>`, `impl Into<Bytes>`, `AsRef<Path>`; return owned data or zero-copy `Bytes`; clients are cheap `Arc` clones.
- **Async**: returned futures are `Send + 'static` (given `'static` inputs) and never borrow `self` (e.g. [[crates/vercel-core/src/retry.rs#RetryPolicy#run]], `TokenProvider::token`), so they can be spawned and held freely.
  - A `&self` method snapshots what it needs (cheap clones, `Arc`) and returns `impl Future<Output = ..> + use<..>` listing only the generic parameters; edition 2024 otherwise captures `&self`'s lifetime.
  - Add a test that `tokio::spawn`s the future after the receiver is dropped.
- **Sync**: one async implementation. Blocking variants live in a `blocking` module with the same names. Never `_async`/`_sync` suffixes or parallel `aio` modules; see [[runtime#Blocking API]].
- **Public types**: `bytes::Bytes`, `http` 1.x, `futures_core::Stream`; keep tokio types out of public signatures. Secrets use redacting types ([[standards#Secrets Handling]]).
- **Pagination and streaming**: async streams or explicit page iterators, not callbacks.
- **Context**: pass values explicitly (e.g. `&http::HeaderMap`). Use `tokio::task_local!` only when explicit passing is impossible.
- **Evolution**: public structs that may grow are `#[non_exhaustive]` with constructors or setters. All public types implement `Debug`, plus `Clone`/`PartialEq` where meaningful.
- **Naming**: Rust conventions (`snake_case`, `into_`/`as_`/`to_` prefixes, no `get_` prefixes on getters). Use Vercel's domain terms (blob, pathname, store) rather than another SDK's spelling.

## Connection Pools And Timeouts

The SDK owns no global state. Consumers decide pool sharing and can override timeouts at every level, including on a shared pool.

- **Pools**: each SDK client builds its own `reqwest::Client` (a connection pool) at construction unless one is injected via `.http_client(..)`. Sharing a pool, or an app-wide singleton, is the consumer's choice. [[crates/vercel-core/src/http.rs#builder]] makes building a pool with SDK defaults one line.
- **Timeouts**, most specific wins:
  1. per operation, e.g. `blob.put(..).timeout(d)`;
  2. per SDK client, `Blob::builder().timeout(d)`;
  3. the pool's own default ([[crates/vercel-core/src/http.rs#DEFAULT_TIMEOUT]], or whatever the consumer configured).

  Levels 1 and 2 are applied with reqwest's per-request timeout, which replaces the pool default in both directions. That is why overrides work on injected and shared pools ([[tests#vercel-core#Per-request timeout overrides pool timeout]]).
- reqwest cannot unset a pool timeout, only replace it. Long streaming transfers therefore use generous per-request timeouts or idle-based `read_timeout`, decided per operation.
- SDK code applies timeouts per request with `RequestBuilder::timeout`, never by rebuilding the pool, and never adds process-wide clients, pools, caches or `static` mutable state.

## Retries

All retries go through [[crates/vercel-core/src/retry.rs#RetryPolicy#run]]; a service supplies only a classifier, never its own loop or sleeps.

- The classifier returns a [[crates/vercel-core/src/retry.rs#RetryDecision]]: stop, retry with backoff, or retry after a server delay such as `Retry-After`.
- Classify reqwest errors with [[crates/vercel-core/src/retry.rs#is_transient]], never `is_body()`/`is_decode()` alone. A connection lost mid-body surfaces as a *decode* error, and only the root cause separates it from corrupt data ([[tests#vercel-core#Interrupted response bodies are transient]]).
- The operation rebuilds the request each attempt (fresh token, attempt header). reqwest's built-in protocol-level retries stay enabled underneath; `backon` stays out of public signatures.

## Deviation Log

Intentional interface differences from other-language Vercel SDKs, so future work does not "fix" them back.

| Other SDKs | vercel-rs | Why |
|---|---|---|
| Separate sync and async APIs (`*_async`, `aio` modules) | One async API plus a `blocking` module | One implementation; Rust convention (reqwest) |
| Keyword or option-object arguments | Builders ending in `.send().await` | Discoverable and type-checked; AWS/GCP style |
| Exception or error-class hierarchies | One `#[non_exhaustive]` error enum per crate | Exhaustive `match`, cheap `?` |
| Untyped dict/JSON results | Typed structs | Compile-time guarantees |
| Retry policy objects with callbacks | `RetryPolicy::run(operation, classify)`: a generic loop (`backon` inside) plus a per-service classifier returning `RetryDecision` | Zero-cost generics, no boxed closures; per-service rules stay local |
| Async token callables | [[crates/vercel-core/src/token.rs#TokenProvider]] trait plus `token::from_fn` | Object-safe, no `async-trait` |
| Process-wide default session | No global state: each SDK client owns a pool; consumers share one by injecting a `reqwest::Client` | No hidden globals, no cross-runtime pool hazards, consumer controls lifetime |
| Agent detection reading an environ mapping | `detect_agent_name()` plus `detect_agent_name_from(get)` | Testable without mutating the process env |
| Implicit platform TLS defaults | Explicit [[crates/vercel-core/src/tls.rs#TlsConfig]], host store first | Enterprise proxies, static binaries ([[portability#TLS]]) |
