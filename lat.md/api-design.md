# API Design

vercel-rs interfaces are designed to be idiomatic Rust. Vercel SDKs in other languages are references for behaviour, never templates for interface shape.

## Behaviour Parity, Not Interface Parity

Match what other Vercel SDKs *do* on the wire. Do not copy how they *look* to their users.

Must match: endpoints, headers, request and response formats, retry rules, defaults, environment variables, and error semantics. Users and Vercel support expect the same behaviour from every SDK.

Free to differ: names, module layout, call shapes, types, and how options, errors, sync/async and pagination are expressed. When another language's idiom has no natural Rust equivalent, design the Rust way and record it in [[api-design#Deviation Log]]; never "fix" a logged deviation back toward another language's shape.

## Rust Idioms

Follow the Rust API Guidelines and the conventions of popular Rust SDKs: google-cloud-rust, the AWS SDK, octocrab, async-stripe.

- **Construction**: `BlobClient::builder(&ctx)...build()?` and `BlobClient::new(&ctx)?`, from a required [[architecture#Crates#vercel-core#Context]]; `Context::from_env()` is the one place the process environment is read. Client types carry a `Client` suffix (`BlobClient`), so a bare noun like `Blob` never means a client. No constructors with long positional or optional argument lists.
- **Sharing**: clients are `Clone + Send + Sync` (an `Arc` inside), so they fit in `axum::extract::State`.
- **Operations**: request builders with chained setters, finished by `.send().await`. Required inputs are method arguments; optional inputs are setters.
  - `.send()` is the convention of reqwest, the AWS SDK, octocrab and google-cloud-storage (checked on docs.rs). Builders also implement `IntoFuture` (as twilight-http does), so `.send()` may be omitted in async code.
  - The `IntoFuture` future is boxed (`BoxFuture<'static, _>`) so it is nameable and `Send + 'static`; one allocation per call.
- **Types over strings**: enums for closed sets (e.g. `Access::Public`), newtypes for secrets ([[crates/vercel-core/src/token.rs#Token]]), typed structs for responses, [[crates/vercel-blob/src/blob_ref.rs#BlobRef]] for "URL or pathname" (results convert into it). Derive what the input already says (access from a blob URL's host) instead of making callers repeat it. No untyped maps in public results. A raw-JSON escape hatch is allowed only alongside the typed API.
- **Errors**: one `#[non_exhaustive]` enum per crate (`thiserror`, `Send + Sync + 'static`, with a `Result<T>` alias), with predicates like `is_not_found()`. No exception-style hierarchies or stringly error codes.
- **Ownership**: accept `impl Into<String>`, `impl Into<Bytes>`, `AsRef<Path>`; return owned data or zero-copy `Bytes`; clients are cheap `Arc` clones.
- **Async**: returned futures are `Send + 'static` (given `'static` inputs) and never borrow `self` (e.g. [[crates/vercel-core/src/retry.rs#RetryPolicy#run]], `TokenProvider::token`), so they can be spawned and held freely.
  - A `&self` method snapshots what it needs (cheap clones, `Arc`) and returns `impl Future<Output = ..> + use<..>` listing only the generic parameters; edition 2024 otherwise captures `&self`'s lifetime.
  - Add a test that `tokio::spawn`s the future after the receiver is dropped.
- **Sync**: one async implementation and no blocking variants; synchronous callers run it on their own tokio runtime. Never `_async`/`_sync` suffixes or parallel `aio` modules; see [[runtime#Synchronous Callers]].
- **Public types**: `bytes::Bytes`, `http` 1.x, `futures_core::Stream`; keep tokio types out of public signatures. Secrets use redacting types ([[standards#Secrets Handling]]).
- **Pagination and streaming**: async streams or explicit page iterators, not callbacks.
- **Avoid locks where practical, but never reimplement one**: prefer designs that need no shared mutable state, and when one is needed, use a real lock rather than atomics, `Notify` or copy-on-write swaps arranged into one. A `std::sync::Mutex` guards small plain state for a few instructions (the OIDC token file's cache, local refresh's minted tokens and failures); a `tokio::sync::Mutex` serializes an operation across `.await` (local refresh runs one CLI mint at a time; vercel-sandbox one resume at a time, [[sandbox#Rust Design#Lifecycle]]). Otherwise share immutable state with `Arc`, move owned values between tasks, satisfy `Sync` bounds through exclusive access, e.g. `sync_wrapper::SyncWrapper` for streaming request bodies (reqwest requires `Sync`; `poll_frame` already has `&mut`), and hand values between tasks with lock-free channels (a `tokio::sync::oneshot` carries upload-source errors past reqwest).
- **Context**: pass values explicitly (e.g. `&http::HeaderMap`). Use `tokio::task_local!` only when explicit passing is impossible.
- **Evolution**: public structs that may grow are `#[non_exhaustive]` with constructors or setters. All public types implement `Debug`, plus `Clone`/`PartialEq` where meaningful.
  - Entity results use explicit construction rather than invented required metadata; meaningful collection/configuration defaults remain allowed. See [[api-design#Response Construction]] for the distinction. Live response wrappers use `http::Response` constructors (`GetBlob::from_response`).
  - Every result that names a blob, downloads included, converts into `BlobRef`, so it can be passed to the next operation.
- **Exports**: the crate root holds every type users name (clients, builders of clients, inputs, results, streams, errors); `ops` holds only request builders. Constants are associated consts on the client (`BlobClient::DEFAULT_TIMEOUT`), not loose crate-level items.
- **Naming**: Rust conventions (`snake_case`, `into_`/`as_`/`to_` prefixes, no `get_` prefixes on getters). Use Vercel's domain terms (blob, pathname, store) rather than another SDK's spelling.

## Response Construction

Entity results require explicit identity and metadata, while neutral collections and documented configuration can retain meaningful defaults. Construction and response decoding are separate contracts.

- [[crates/vercel-blob/src/types.rs#PutBlob#new]] requires URL, download URL, pathname, content type and content disposition. Its optional ETag starts as `None`; size and upload time are not invented or added to this response shape.
- [[crates/vercel-blob/src/types.rs#HeadBlob#new]] and [[crates/vercel-blob/src/types.rs#ListBlob#new]] require their actual identity, size and upload time. [[crates/vercel-blob/src/types.rs#HeadBlobHeaders]] groups head-only content properties without coercing another response type into head metadata.
- [[crates/vercel-blob/src/types.rs#Folder#new]] requires pathname and URL. [[crates/vercel-blob/src/types.rs#Part#new]] requires the recorded part number and ETag; there is no default nonexistent part zero.
- These five entity types do not implement `Default`. Explicit inputs replace placeholder construction, not the JSON wire format. Constructors store the supplied values; they do not add URL, pathname or part-number validation.
- `ListPage::default()` remains an empty final collection: no blobs or folders, no cursor, and `has_more = false`. `Body::default()` remains an empty input body. Builder, access/list-mode, retry and TLS defaults remain documented policy choices, not fabricated resource facts.
- Optional ETags remain absent when unknown. Download metadata getters retain `Option` for unavailable headers. Existing serde missing-field rules, pagination behavior and I/O handling are unchanged by the constructor audit.

[[tests#vercel-blob#Result types are constructible for test doubles]] covers explicit field preservation and the retained empty-page default. Compile-fail doctests guard against reintroducing entity `Default` implementations; [[tests#vercel-blob#Metadata responses reject missing required fields]] covers strict head/list decoding.

## Connection Pools And Timeouts

The SDK owns no global state. Consumers decide pool sharing and can override timeouts per client and per pool, including on a shared pool.

- **Pools**: the `reqwest::Client` (a connection pool) belongs to the [[architecture#Crates#vercel-core#Context]] the clients are built from, so every client built from one context shares it. The context builds it with the SDK defaults (and its `tls`) when first needed, unless one is injected with `Context::builder().http_client(..)`. A pool is bound to the runtime that drives it. [[crates/vercel-core/src/http.rs#builder]] makes building a pool with SDK defaults one line.
- **Timeouts**, most specific wins:
  1. per operation, e.g. `client.put(..).timeout(d)`, only where operations of one client take very different times (Blob's uploads and downloads against its metadata calls);
  2. per SDK client, `BlobClient::builder(&ctx).timeout(d)`;
  3. the pool's own default ([[crates/vercel-core/src/http.rs#DEFAULT_TIMEOUT]], or whatever the consumer configured).

  These bound one HTTP attempt, so a stuck attempt can be retried. A deadline on a whole operation (credential lookup, retries and backoff included) is the caller's: wrap its future in `tokio::time::timeout`, which also cancels the request when it fires. A timed-out mutation may still have been applied.

  The OIDC exchange is the exception to level 2: a fixed 10 s, which a caller needing less wraps in `tokio::time::timeout`.

  Levels 1 and 2 are applied with reqwest's per-request timeout, which replaces the pool default in both directions. That is why overrides work on injected and shared pools ([[tests#vercel-core#Per-request timeout overrides pool timeout]]).
- reqwest cannot unset a pool timeout, only replace it. Blob's requests with a body and its downloads replace it with a year-long ceiling and are bounded by inactivity instead ([[blob#Client Configuration#Timeouts]]); its bodiless requests keep a total timeout. Services whose bodies are small JSON (Drives, the OIDC exchange) keep a total timeout throughout.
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
| Separate sync and async APIs (`*_async`, `aio` modules) | One async API, run on a tokio runtime by synchronous callers | One implementation ([[runtime#Synchronous Callers]]) |
| Keyword or option-object arguments | Builders ending in `.send().await` | Discoverable and type-checked; AWS/GCP style |
| Exception or error-class hierarchies | One `#[non_exhaustive]` error enum per crate | Exhaustive `match`, cheap `?` |
| Untyped dict/JSON results | Typed structs | Compile-time guarantees |
| Test doubles made by inventing required response fields | Explicit entity-result constructors; optional ETag starts absent | Unknown facts are not zero/epoch, empty identities or part zero; neutral collections and configuration retain useful defaults |
| Retry policy objects with callbacks | `RetryPolicy::run(operation, classify)`: a generic loop (`backon` inside) plus a per-service classifier returning `RetryDecision` | Zero-cost generics, no boxed closures; per-service rules stay local |
| Async token callables | [[crates/vercel-core/src/token.rs#TokenProvider]] trait plus `token::from_fn` | Object-safe, no `async-trait` |
| Process-wide default session | No global state: the app's context owns the pool its clients share; consumers can inject a `reqwest::Client` into it | No hidden globals, no cross-runtime pool hazards, consumer controls lifetime |
| Agent detection reading an environ mapping | `detect_agent_name()` plus `detect_agent_name_from(get)` | Testable without mutating the process env |
| Implicit platform TLS defaults | Explicit [[crates/vercel-core/src/tls.rs#TlsConfig]], host store first | Enterprise proxies, static binaries ([[portability#TLS]]) |
| Module functions (`put()`, `head()`) with per-call tokens | A `BlobClient` value; one token per client | Shared pool and config, fits axum `State` |
| `urlOrPathname: string` | `impl Into<BlobRef>`: strings, `Url`, results | No string guessing at call sites; pass results straight back |
| `get` requires `access` | Inferred from the URL host, `Public` for pathnames, overridable | The URL already says it |
| Any pathname the service stores | Writes and targets refuse `.`/`..` segments; writes refuse control characters | Such blobs cannot be read, and dot segments make operations hit a different blob ([[blob#API Endpoint#Defaults]]) |
| Empty `multipart: true` body rejected | Sent as an ordinary put | The upload mode never changes what is accepted |
| vercel-py `upload_file` switches to multipart above 5 MiB | `put_file` is one streamed request unless `.multipart(true)` | Multipart is always opt-in, as in `@vercel/blob`; streaming keeps memory flat either way |
| Blob token looked up lazily on each call | `BlobClientBuilder::build` reads the env token once and fails early | Misconfiguration surfaces at startup, not mid-request |
| Blob error classes per code, transport errors as "unknown" | One variant per code carrying `ApiError`; transport stays `Error::Http` | Exhaustive `match` with full context |
| `datetime` fields | `std::time::SystemTime` | No pre-1.0 date crate in public signatures |
| `get` buffers the body into the result | `GetBlob` streams: `bytes()`, `chunk()`, `into_stream()` | No hidden buffering; plugs into axum |
| `iter_objects` generators | `ListRequest::pages()`: a `Stream` plus `next_page()` | Usable with or without stream combinators |
| `delete` returns a count | `delete(..).send()` returns `()` | The count was just the input length |
| API URL + `/delete` by string concatenation | suffix appended to the URL's path; a configured query is kept | Concatenation put the suffix into the query of a query-bearing API URL |
| `onUploadProgress` reports `total = loaded` for streams | `UploadProgress::total` is `Option<u64>`, `None` until a stream ends | The type says the size is unknown |
| Multipart progress throttled to 150 ms | Every 64 KiB frame reports; callers filter | No timer per upload; filtering is one line |
| `getDownloadUrl` accepts any URL | `download_url` refuses pathnames and non-Blob hosts | Mistakes fail loudly instead of producing a dead link |
| vercel-py Drive handles with `fork()`/`delete()` bound to a session | Plain `Drive` values; operations on `DriveClient` take names | Values are cheap to clone and compare; no hidden client in results |
| vercel-py `Drive.delete()` refreshes the handle and rejects a response for another name | `delete(name)` returns the deleted `Drive` | Nothing to refresh; compare `id` to detect a replacement |
| `(drive, created)` tuple from `get_or_create_drive` | `GetOrCreateDrive { drive, created }` | Named fields |
| TS `Drive.list()` awaits the first page and returns it with a paginator (`for await`, `.pages()`, `.toArray()`) | `list()` sends nothing until `.send()`, `.pages()` or `.drives()` is polled; collect with `TryStreamExt::try_collect` | Lazy streams, like every other Rust builder here |
| `DriveQueryBy*` classes for `query_drives` | `list().sort(SortBy, SortOrder).name_prefix(..)` | Builder setters; a prefix with another order fails as `InvalidInput` |
| vercel-py sandbox handles that refresh in place and expose every field as a property | `Sandbox`/`Session` handles with `info()` returning a `SandboxInfo`/`SessionInfo` snapshot | Plain values to read and compare; the handle only carries identity and the latest state |
| vercel-py `create_sandbox(...)` as an async context manager that stops and destroys on exit | No cleanup on drop; `stop()` and `delete()` are explicit | No async drop, and no hidden spawns ([[runtime#Runtime Compatibility Rules]]) |
| vercel-py `destroy()` | `delete()` | The name every other crate here uses |
| vercel-py `SandboxQueryBy*` classes for `query_sandboxes` | `list().sort(..).name_prefix(..).tag(..)` | Builder setters; combinations the classes cannot express fail as `InvalidInput` |
| vercel-py `network_id=None` and `mounts={}` sentinels on `update` | `clear_network_id()` and `clear_mounts()` | The call says what it does |
| vercel-py `Sandbox*` credential classes aliasing the shared ones | `vercel_core::credentials` types used directly | One set of names; nothing sandbox-specific about them |
| vercel-py `execution_time_limit` and TypeScript `timeout` | `execution_time_limit` | `timeout` on a builder here means an HTTP attempt |
| `get(.., { headers })` raw escape hatch | Not offered | Documented as rarely needed and able to override auth; typed setters instead |
| vercel-py `run_command(cmd, args, capture_output=, check=)` returning `CompletedCommand`, and `create_command` returning `Command` | `sbx.command(program).args(..).output()` / `.status()` / `.spawn()`, giving `Output`, `ExitStatus`, `Child` | The shape of `tokio::process`, which Rust users know; `check` is `status.success()` |
| vercel-py retries the detached command `POST` on transport errors and `5xx` | `spawn()` retries only connect failures and `429` | A lost response must not start a command twice ([[sandbox#Rust Design#Process API]]) |
| vercel-py `send_signal(int \| str \| Signals)`, `terminate()`, and `kill()` that only sends `SIGKILL` | `signal(Signal)`, `start_kill()`, and `kill()` that also waits | tokio's names; a typed enum of Linux numbers, whatever the client's platform |
| vercel-py signalling an exited command raises the API's `404` | `Ok(())`, and nothing sent once the exit is known | `std::process::Child::kill` semantics; the command is already gone |
| `std::process::ExitStatus::code() -> Option<i32>` | `ExitStatus::code() -> i32` | The API always reports a code: 128 + n after a signal |
| vercel-py `get_command(id)` and `query_commands()` | `child(id)` and `children()` | They return `Child` handles, named as tokio names them |
| vercel-py `create_command(stdout=PIPE, ..)` readers with `read`, `readline`, `receive` | `child.stdout` / `child.stderr`: `AsyncRead + AsyncBufRead`, `chunk()`, `into_stream()` | tokio's `ChildStdout`; `lines()` and `read_to_end` come from `tokio::io` ([[sandbox#Rust Design#Process API#Output readers]]) |
| vercel-py `stderr=STDOUT` merging both outputs into one reader | Not offered | Two pipes, as `tokio::process` has; a merged stream can be added if asked for |
| vercel-py reconnects a logs stream twice at 200 ms × 2ⁿ | The client's `RetryPolicy` decides the count and delays | One setting governs every retry; `RetryPolicy::none()` turns reconnects off |
| vercel-py `create_command(stdin=PIPE)` with an anyio `ByteSendStream`, `send` and `aclose` | `.stdin(Stdio::piped())` and `child.stdin`: `AsyncWrite`, closed by `shutdown()` | tokio's `ChildStdin`; each write returns once delivered, as a pipe write does ([[sandbox#Rust Design#Process API#Stdin]]) |
| vercel-py `run_command(.., input=b"..")` | `spawn()`, write `child.stdin`, `wait_with_output()` | tokio's `output()` takes no input; the spawned form costs a logs request and a waiting GET |
| vercel-py retries stdin writes five times at 400 ms × 2ⁿ | The client's `RetryPolicy` | One setting governs every retry |
| vercel-py `SandboxFilesystem` (`read_bytes`, `write_text`, `mkdir`, `open(mode)`) | `sbx.fs()` with `read`, `read_to_string`, `write`, `create_dir(_all)`, `open`, plus `write_from` | The names and shapes of `tokio::fs` ([[sandbox#Rust Design#File API]]) |
| vercel-py `open("w")` spooling unsized writes to a local temporary file | `write_from(path, len, reader)`: the size is required | No hidden local disk use; `write` takes the bytes when the size is unknown |
| vercel-py per-call `cwd=` | `fs.with_current_dir(dir)` | One handle per directory instead of an argument on every call |
| vercel-py `NetworkPolicy`/`NetworkPolicyRule` models checked for "exactly one of" at runtime | `NetworkPolicy` enum, `CustomNetworkPolicy` builder, `NetworkRule::{inject_headers, transform, forward, respond}`, `ProxyResponse::body(content_type, body)`, `RequestMatch` setters per key/value | Combinations the API refuses cannot be written; the remaining checks are `InvalidInput` at send |
| vercel-py `NetworkPolicyReadback` with a `mode` string | `NetworkPolicyInfo` enum (`AllowAll`, `DenyAll`, `Custom`) | Match on the mode; nothing in it can be sent back by mistake |
| vercel-py failing a whole response on a policy it cannot read | `NetworkPolicyInfo::Unknown` and `MatchDimension::Unknown` | One sandbox with a newer policy must not break `get`, `list` or `update` |
| vercel-py deprecated `Sandbox.update_network_policy` (live, resumes) | Not offered: `Session::update_network_policy` or `Sandbox::update().network_policy(..)` | One live call, on the handle that never resumes; the API saves its policy for later sessions either way |
| vercel-py `update(network_policy=)` failing when the live session has ended | The live post is skipped on `410` or `422 sandbox_stopping` and the policy is still saved | The saved policy is for later sessions, which an ending one does not affect; the time-limit extension already works this way |
| `getCache()` returning a cache that logs errors and returns `undefined`/`None` | `RuntimeCacheClient` whose `get` returns `Result<Option<T>>` and other operations `Result<()>` | A miss is `None`; an outage is an error the caller sees ([[runtime-cache]]) |
| `getCache` falls back to an in-memory cache when unconfigured | `build()` fails | A per-instance fallback silently never shares entries |
| `get` returns untyped JSON | `get::<T>()` decodes into any `DeserializeOwned` type (`serde_json::Value` for untyped) | Typed results |
| `set` options `{ ttl, tags, name }` with `ttl` in seconds | `.ttl(Duration)`, `.tag(..)`/`.tags(..)`, `.name(..)` | Builder setters; `Duration` rounded up to whole seconds |
| `expireTag(tag \| tag[])` | `expire_tags(tags)` | One method taking any iterator of tags |
| `@vercel/functions` sends the key as the display name by default | No display name unless `.name(..)` is set (as vercel-go) | The key may be private; only its hash leaves the process |
| `registerOTel()` / `register_otel()` install the global tracer provider and propagator | `tracer_provider(&ctx, report_spans)...build()` returns an `SdkTracerProvider` and `propagator()` a propagator; the app installs them | The SDK owns no global state; apps also compose them with `tracing-opentelemetry` ([[otel#Setup]]) |
| The runtime gives the SDK its request through ambient state (`AsyncLocalStorage`, `ContextVar`) | The request ID travels in the OpenTelemetry `Context`, from the header, and the app passes `vercel_runtime::report_spans` once | Nothing is ambient; spans in spawned tasks keep their request ([[otel#Request Routing]]) |
| `@vercel/otel` batches spans and flushes them in `waitUntil` within `flushTimeoutMillis` | Each sampled span is sent when it ends; no flush or timeout | Nothing is buffered and no task is hidden, as in the Python port ([[otel#Timing]]) |
| `registerOTel()` options `propagators`, `traceExporter`, `instrumentations`, `attributesFromHeaders`, automatic OTLP export | Not offered; `span_processor(..)` takes any processor, `VercelRuntimePropagator` composes with any propagator | The Python port's scope |
| vercel-py's second `register_otel()` reuses the first provider | Each `build()` makes a new provider | There is no global to guard |
| vercel-py keeps some empty `VERCEL_*` values as attributes | Empty variables are unset | `Env` treats empty values as unset everywhere |
| House `Type::builder(&ctx)` constructor | Free function `tracer_provider(&ctx, report_spans)` returning `vercel_otel::Builder` | The built product is the foreign `SdkTracerProvider`, so no local type owns the constructor ([[otel#Setup]]) |
| `@vercel/otel` uses an `always_on` default sampler | Default sampler is `ParentBased(AlwaysOn)` (as the Python port) | OpenTelemetry SDK default; an unsampled client `traceparent` without platform headers is not sampled unless overridden ([[otel#Setup]]) |
| House rule: only `Context::from_env()` reads the process environment | `SdkTracerProvider::builder()` reads `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` and the span limit variables from the process environment | OpenTelemetry Rust SDK behaviour, matching `@vercel/otel` and Python; resource attributes still come from `Context` ([[otel#Setup]]) |
