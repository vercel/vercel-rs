# Flags

The `vercel-flags-core` and `vercel-flags` crates: Vercel Flags wire behaviour, the evaluation engine, and the Rust API on top of them.

Status: implemented for the first alpha, with [[oidc]]. [[tests#vercel-flags-core]] and [[tests#vercel-flags]] pin the behaviour.

## Scope

The first alpha ships the engine (`vercel-flags-core`, a port of `@vercel/flags-core`) and a Flags SDK on top of it (`vercel-flags`). Vercel Flags is the only provider.

The engine is imperative and knows nothing about flag declarations, so other interfaces (OpenFeature, other providers) can sit on it later ([[flags#Crates#Layering]]).

Not in the first alpha: OpenFeature, third-party providers, Flags Explorer (toolbar overrides and discovery), precompute, React/HTML helpers, experiment exposure reporting and `reportValue`.

## Reference SDKs

The behaviour reference, with the revisions read, so later upstream changes can be compared.

- `github.com/vercel/flags` at `65df9b7`: `packages/vercel-flags-core` (`@vercel/flags-core` 1.10.3) for the client and engine, `packages/flags` for the Flags SDK concepts.
- `github.com/vercel/vercel` at `84878e5`: `packages/oidc` and the CLI's `flags` commands.
- Docs: <https://flags-sdk.dev> and <https://vercel.com/docs/flags/vercel-flags/sdks/core>.

## Wire Protocol

JSON over HTTPS against `https://flags.vercel.com`. The client downloads the whole project's definitions (a datafile) and evaluates flags locally; there is no per-flag evaluation endpoint.

### Authentication

A bearer credential is either an SDK key or the deployment's Vercel OIDC token; the server derives project and environment from it. OIDC lookup is the shared chain in [[oidc#Token Chain]].

- SDK key: `vf_server_…` or `vf_client_…`, or a connection string `flags:…&sdkKey=vf_…` from which the key is extracted; anything else is a configuration error. Read from `FLAGS` by default.
- A missing OIDC token is not retried; its error suggests setting `FLAGS`. Other credential failures (a failed refresh, vercel-core's `CredentialsUnavailable` from a provider) are retried like transport errors.
- `FlagsClientBuilder::oidc` takes the app's shared `OidcClient`; otherwise one is built from the client's `Env` (never minting from a CLI login when an SDK key is set).
- `X-Vercel-Flags-Project-Id` names another project to read with this OIDC token.

### Endpoints

All requests send `Authorization: Bearer`, a `User-Agent` (`vercel-rs-flags/<v>`) and, when set, `X-Vercel-Env: $VERCEL_ENV`.

| Operation | Method and path | Notes |
|---|---|---|
| Datafile | `GET /v1/datafile` | full definitions for the credential's project and environment |
| Stream | `GET /v1/stream` | NDJSON; `X-Retry-Attempt: <n>`, `X-Revision: <cached revision>` |
| Usage | `POST /v1/ingest` | JSON array of usage events, ≤2000 per request |

### Datafile

A datafile is the packed definitions for one project and environment, plus version metadata used for cache decisions.

- Top level: `projectId`, `environment`, `definitions` (key → flag), optional `segments` (id → segment), `configUpdatedAt` (number or numeric string), `revision`, `digest`; clients add `fetchedAt`.
- Flag: `variants` (JSON values), optional `variantIds`, `seed`, `experiment`, and `environments` (name → config).
- Environment config: a variant index (paused), `{ reuse: "<env>" }`, or `{ targets?, rules?, fallthrough }`. Targets are one target list per variant index: `kind → attribute → [values]`.
- Rule: `conditions` (all must match) and an `outcome`: a variant index, `split`, `rollout` or `experiment`.
- Condition: `[lhs, comparator, rhs, options?]` where `lhs` is an entity path such as `["user", "id"]` or `"segment"`; `options` is `"i"` or `{ i: true }` for case-insensitive comparators.
- Segment: `include`/`exclude` target lists and rules whose outcome is `1` (everyone) or `{ type: "split", base, passPromille }`.
- Newer versions win by `configUpdatedAt` (stream confirmations by `revision`); older or equal responses keep the stored definitions, and a datafile without a version is always replaced.
- `vercel flags datafile --json` prints `{ "datafile": … }` for the linked project, which a build can embed as a fallback.

### Stream

`/v1/stream` is long-lived NDJSON: `{type:"datafile", data}`, `{type:"primed", revision, projectId, environment}` (the cached revision is current) or `{type:"ping"}`.

- Pings every 30 s; a 90 s watchdog reconnects when no valid message arrives. Datafile and primed messages reset the retry count, pings only after initial data.
- Reconnect: immediately, then 1 s × 2ⁿ⁻² capped at 60 s plus 0–1 s jitter, at least 1 s apart; gives up after 15 consecutive failures, then polls every 30 s. A 401 or missing token stops for good.
- Rust bounds connecting (token and response headers) by the request timeout, drops a connection whose unfinished line exceeds the 128 MiB datafile limit, and sends reports beside the reader so a slow ingest never delays updates.

### Retries And Timeouts

`flags-core` makes 3 attempts (network errors, 408, 429, 5xx; never 401, other 4xx or a missing OIDC token) under one 10 s deadline. The Rust policy is in [[flags#Crates#Core Crate#Retries]].

### Freshness And Modes

The client picks a mode at start-up and applies stale-while-revalidate (default 10 s) and stale-if-error (default unlimited) to cached definitions.

- **Vercel mode** (`VERCEL=1`): no background connection. Each request's `x-vercel-flags-config-versions: flags_<projectId>=<configUpdatedAt>;…` header (or `flags-config-versions`) says whether the cache is current: equal or older is fresh; newer is refreshed in the background within the SWR window, else fetched blocking.
- **Streaming**: reads serve the cache and never block.
- **Polling**: data is fresh for 40 s (interval plus fetch deadline), stale for the SWR window, then reads block on a shared fetch.
- **Offline**: only the provided datafile; no network.
- After a refresh failure, cached data is served until the stale-if-error window expires, then evaluations return the caller's default with reason `error`. The window bounds every serve, even reads that look fresh.
- Only a version header at least as new as the highest seen confirms the cache, so an older request cannot undo a newer one's invalidation.
- A fetch that fails after another source delivered or confirmed data while it ran changes nothing.

### Usage Ingest

`/v1/ingest` takes config reads (billing) and evaluation counts (dashboard charts and `vercel flags evaluations`). Only evaluation counts can be turned off.

- `FLAGS_CONFIG_READ`: at most once per request, and only inside a Vercel request; deployment id, region, `x-vercel-id`, host, cache status and mode.
- `FLAG_EVALUATION`: aggregated per minute by flag key, variant id, reason, client name and revision, with an `evaluationCount`.
- Flushed after 5 s idle (±20 % jitter), at most every 60 s, and on shutdown. Headers add `X-Vercel-Flags-Flush-Reason` and, with an SDK key, `X-Vercel-Flags-OIDC-Token` when available.
- Nothing is reported while the credential is rejected or missing, until a source delivers data again.

## Evaluation Engine

Evaluation is a pure function of definition, environment, segments, entities and the current time; it must be bit-for-bit compatible so a user lands in the same bucket from every SDK.

Order: a paused environment returns its variant (`paused`); `reuse` follows another environment (cycles are an error); the first matching target list wins (`target_match`); then the first matching rule (`rule_match`); else the fallthrough (`fallthrough`). A missing flag or environment returns the default with reason `error`.

- **Hashing**: xxHash32 of the entity value's UTF-8 bytes, seeded with the flag's `seed` (default 0); only strings are bucketed, anything else gets the default variant.
- **Bucket boundaries** in the 2³² hash space: `floor(numerator / denominator × 2³²)` in f64. Splits use cumulative weights; rollouts and segment splits use a 100 000 scale.
- **Rollouts** walk `[promille, durationMs]` slots from `startTimestamp`, then serve `finalPromille` (default everyone).
- **Experiments**: enrol by hashing with `enrollmentSeed` (default 0) against `rampPercentage` out of 100, then pick a weighted variant with the flag seed.
- **Comparators**: `eq`/`!eq` (strict), `oneOf`/`!oneOf`, `containsAllOf`/`AnyOf`/`NoneOf`, `startsWith`, `endsWith`, `contains` and negations, `ex`/`!ex`, `gt`/`gte`/`lt`/`lte`, `regex`/`!regex` (inputs over 10 000 UTF-16 units never match), `before`/`after`. Unknown comparators never match.

JavaScript semantics leak into the engine and are emulated, not approximated:

- `regex` patterns and flags are ECMAScript (via `regress`), with `g`/`y` stripped before the remaining flags are checked. Without `u`, patterns and inputs are both UTF-16 code units.
- Matching backtracks, as V8 does, so a pattern with nested quantifiers on an attribute end users control can burn CPU on crafted input below the 10 000 cap; TypeScript has the same exposure. Parity is kept and the risk is documented in the crate docs.
- `gt`/`lt` use JS relational comparison: numbers numerically, two strings by UTF-16 code units, mixed types through `ToNumber`.
- `before`/`after` parse ISO 8601 like `new Date(string)`: a missing offset is UTC (as on Vercel functions), days up to 31 roll over and times beyond ±8.64e15 ms are invalid.
- Entity paths walk objects and arrays; `ignoreCase` lower-cases strings and string arrays on both sides.
- Datafiles decode tolerantly: unknown fields are ignored, `null` reads as absent, and each environment and rule decodes separately, so a malformed one fails only the evaluations that reach it.

## Crates

Three crates ship in the first alpha, depending on vercel-core and [[oidc]] and following [[api-design]] and [[runtime]]: the engine, the Flags SDK and its derive macro.

### Layering

Each layer is built only on the public API of the one below; anything an interface needs is a public core API first.

```
                              ┌→ vercel-flags (Flags SDK, Vercel adapter) → app
vercel-flags-core (engine) ───┤
  imperative, string keys     └→ vercel-flags-openfeature (later)         → app
```

| Crate | Role |
|---|---|
| `vercel-flags-core` | load, refresh and evaluate datafiles; usage reporting |
| `vercel-flags` | typed flags and sources, local flags, per-request `Evaluator` |
| `vercel-flags-derive` | `#[derive(FlagSet)]`, re-exported by `vercel-flags` behind `derive` |

The core never sees `Flag<T, S>` or `Source`; third-party providers will plug into the Flags SDK's provider seam, not the core ([[flags#Crates#Flags SDK#Provider Seam]]).

### Core Crate

`vercel-flags-core` is a Rust `@vercel/flags-core`: an imperative client that loads the datafile, keeps it current and evaluates flags by key.

#### Imperative API

[[crates/vercel-flags-core/src/client.rs#FlagsClient]] follows `flagsClient.evaluate(key, default, entities)` as a request builder: key and default are arguments, everything optional is a setter, and awaiting returns an `Evaluation<T>`.

```rust
let client = FlagsClient::from_env()?;            // FLAGS, else Vercel OIDC; no I/O yet
client.initialize().await?;                       // optional: load now, fail fast

let result = client
    .evaluate("summer-sale", false)               // key + default (any T: DeserializeOwned)
    .entities(&json!({ "user": { "id": "u1" } })) // any impl Serialize
    .headers(&headers)                            // version header, OIDC token, request id
    .await;                                       // Evaluation<bool>, never an Err

let results = client.bulk_evaluate([("summer-sale", json!(false))]).entities(&user).await;
let snapshot = client.snapshot().headers(&headers).await;      // one revision for many flags
let r = snapshot.evaluate("checkout", "classic", &entities);   // synchronous
```

- `Evaluation<T>`: `value`, `reason` (`Paused`, `TargetMatch`, `RuleMatch`, `Fallthrough`, `Error`), `variant_id` and `error` (`FlagNotFound`, `TypeMismatch`, `Unavailable`, `InvalidDefinition`).
- `headers` supplies what Node reads from the ambient request context, copied so futures stay `Send + 'static`. Without it, a read takes the headers of the enclosing `RequestContext` scope ([[architecture#Crates#vercel-headers]]), when the future first runs; the blocking API has no scope and needs `headers`.
- On Vercel (`VERCEL` set) the Flags client keeps the last request's OIDC token (even on cache hits), so later work without a request (reports, a spawned `sync()`) authenticates with it; it stays in that client, never in the shared `OidcClient` ([[oidc#Request Scope]]). Elsewhere any client could send that header, so it is ignored, whatever the freshness mode: trust follows the platform, not `version_headers`.
- `Error` follows the repo's error conventions ([[api-design#Rust Idioms]]): a `#[non_exhaustive]` enum with `status`, `api_error`, `is_unauthorized`, `is_missing_credentials` and `is_timeout`, which also look through `Shared` (one fetch failure seen by several readers). `vercel_flags::Error` forwards the same predicates.
- `Snapshot` is the seam for higher layers: one datafile revision, evaluated without awaiting, each evaluation counted. `evaluate_with` takes the caller's value conversion, so the counted outcome is the one served.

#### Hosting Modes

Background work runs only in futures the app drives ([[runtime#Runtime Compatibility Rules]]).

- **On Vercel**: bootstrap from an embedded datafile; each request's version header decides freshness ([[flags#Wire Protocol#Freshness And Modes]]). A stale entry within the SWR window is served and refreshed by the next `flush()` (handed to `wait_until`); older entries block on a shared fetch. Without a usable header, the age-based rules apply.
- **Elsewhere**: `tokio::spawn(client.sync())` keeps the stream open, sending the cached revision as `X-Revision` so the server answers `primed` ([[flags#Wire Protocol#Stream]]). Without `sync()`, reads refresh over HTTP on polling ages.
- [[crates/vercel-flags-core/src/cache.rs#Inner#read]] decides per read; concurrent refreshes share one fetch through [[crates/vercel-flags-core/src/cache.rs#Inner#refresh]]. The cache is an `ArcSwap`: lock-free reads.

#### Usage And Evaluation Reporting

Config reads are always reported; evaluation counts unless `evaluation_metrics(false)` ([[flags#Wire Protocol#Usage Ingest]]).

1. **Count**: a snapshot taken with a Vercel request's headers (with `x-vercel-id`) records one config read, deduplicated by that id within a batch. Each evaluation pushes onto a lock-free queue (`crossbeam-queue`) bounded at 100 000 events.
2. **Batch**: a flush drains the events queued so far, aggregates evaluation counts per (flag, variant, reason, revision, minute) and chunks to ≤2000 per request ([[crates/vercel-flags-core/src/report.rs#Reports]]).
3. **Send**: through the retry policy; a batch that keeps failing is dropped with a `tracing` warning.

| Deployment | Flusher | Code |
|---|---|---|
| Long-running server | the `sync()` task | `tokio::spawn(client.sync())` |
| Vercel Functions | the request's `wait_until` | `state.wait_until(client.flush())` |
| CLI, batch job, tests | explicit | `client.shutdown().await` before exit |

`flush()` returns a `'static` future. The first caller waits until the batch is due and sends it; later callers return at once and their events ride along. A pending background refresh starts in any `flush()` call. The batch is released before its POST, so later events get a new owner, and `shutdown()` waits for POSTs in flight. Offline clients report nothing.

#### Client Configuration

`FlagsClient::from_env()` covers the common case; the builder exposes the TypeScript options under Rust names.

| Setting | Builder | Environment | Default |
|---|---|---|---|
| environment | `env` | one vercel-core `Env` snapshot, also passed to the OIDC client ([[architecture#Crates#vercel-core#Environment Snapshot]]) | taken from the process at `build()` |
| credential | `sdk_key`, `token_provider`, `oidc` | `FLAGS`, then [[oidc#Token Chain]] | OIDC; a missing token fails the first fetch |
| source project | `project` | — | the credential's project |
| bootstrap | `datafile` | — | none |
| mode | `offline`, `version_headers` | `VERCEL=1` selects header mode | stream with `sync()`, else on-read |
| freshness | `stale_while_revalidate`, `stale_if_error` | — | 10 s, unlimited |
| retries | `retry`, `timeout` | — | [[flags#Crates#Core Crate#Retries]] |
| reporting | `evaluation_metrics`, `client_name`, `metric_environment` | `VERCEL_ENV` | on |

- A provided datafile is as old as its `fetchedAt`; without one its age is unknown, so outside header mode the first read refreshes it and serves it only if that fails.
- `Datafile::from_json` accepts the CLI's `{ "datafile": … }` wrapper.

#### Retries

Retries reuse vercel-core as vercel-blob does ([[blob#Retries]]): [[crates/vercel-core/src/retry.rs#RetryPolicy#run]] with a flags classifier.

- Retry transport errors ([[crates/vercel-core/src/retry.rs#is_transient]]), 408, 5xx and credential failures other than missing credentials; 429 waits for `Retry-After` when sent. Stop on 401, other 4xx and missing credentials.
- `RetryPolicy::new(2)` (three attempts, as `flags-core`) with jitter. One 10 s deadline per attempt covers resolving the credential, the request and its body.

### Flags SDK

`vercel-flags` declares flags once as typed constants and evaluates them per request on top of the core. Its concepts are `Flag`, `Source`, `Evaluator` and `FlagSet`.

#### Sources

A `Source<S>` is where flags come from: a value built once and kept in application state. A flag's second type parameter names its source, so reading it from another source is a compile error.

```rust
pub struct Marketing;
impl SourceMarker for Marketing {}

pub const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);            // default source
pub const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);

let shop: Source = Source::from_env()?;
let marketing: Source<Marketing> = Source::vercel().project("prj_marketing").build()?;

let flags = shop.evaluator().headers(&headers).entities(&user).await;
flags.get(&SUMMER_SALE).await;
flags.get(&HERO_BANNER).await;   // error: `Flag<bool, Marketing>` is not a flag of this source
```

- Most apps never write a marker: `Flag<T>` and `Source` default to `DefaultSource`. The wrong-source error uses `#[diagnostic::on_unimplemented]`.
- `Source::vercel()` builds the Vercel adapter (`project`, `sdk_key`, `datafile`, `offline`, or an existing client with `Source::from_client`). Building does no I/O; a source is `Clone + Send + Sync`.
- Evaluation context is data passed per evaluator (`.entities(&user)`), not a registered callback.

#### Local Flags

A local flag has source `Local<C>`: no provider, decided in code by `decide` over a typed context `C`. There is no separate local flag type.

```rust
pub const NEW_NAV: Flag<bool, Local<User>> = Flag::builder("new-nav")
    .decide(|user: &User| user.email.ends_with("@example.com"))
    .default_value(false);
```

- `decide` exists only for `Local<C>`, so a provider flag cannot get one; it is a `fn(&C) -> T`, keeping the flag `const`.
- Any evaluator reads local flags, converting its entities into `C`; entities that do not convert serve the default with `Reason::Error`. Results report `Reason::Decided` and are not sent to usage reports.
- Moving a flag to a provider changes only its declaration.

#### Declaring Flags

`const` items declare single flags; `#[derive(FlagSet)]` groups flags for one batched load and is built on the same public API.

```rust
pub const MAX_ITEMS: Flag<u32> = Flag::new("max-items", 10);
pub const CHECKOUT: Flag<Checkout> = Flag::builder("checkout")
    .description("Checkout flow")
    .options(&[(Checkout::Classic, "Classic"), (Checkout::OnePage, "One page")])
    .default_value(Checkout::Classic);
```

- The builder holds no `T` until `default_value`, so the chain is `const` for any `T`. Defaults that cannot be `const` (a `String`) use a function or `LazyLock`.
- `Flag<T, S = DefaultSource>` is plain data: key, default, description, options and, for local flags, a `decide` pointer.

##### Derived Flag Sets

`#[derive(FlagSet)]` on a struct declares the flags a page or handler reads; `Evaluator::load` evaluates them all from one snapshot and returns the struct.

```rust
#[derive(FlagSet, Debug)]
pub struct PageFlags {
    #[flag(SUMMER_SALE)]                                    // a declared flag; types must match
    pub summer_sale: bool,
    #[flag(default = 10, description = "Items per page")]   // inline: key "max-items"
    pub max_items: u32,
    #[flag(key = "theme", default = "light".to_owned())]    // any expression
    pub theme: String,
}

let page: PageFlags = flags.load().await;
let test = PageFlags { summer_sale: true, ..PageFlags::default() };
```

- The derive implements the public `FlagSet<S>` trait (`definitions`, `from_decisions`, `values`) and `Default` from the declared defaults.
- `#[flag(EXPR)]` takes any expression for a declared flag: a `const`, a function call or a `LazyLock`. Inline fields take `default` (required), `key` (default: the field name in kebab-case), `description`, `options` and `decide`. `#[flag_set(source = S)]` sets the source; a field of another source is a compile error.

#### Evaluating Flags

One `Source` per project, one `Evaluator` per request and source. `get` is async so remote providers fit later; for Vercel Flags the future is already complete.

- `evaluator()` is a request builder with `IntoFuture`; `headers` keeps only the headers Flags reads (not cookies or `Authorization`).
- Each evaluator takes one core `Snapshot`, so all its flags see the same revision.
- `get` and `get_all` (tuples up to 12) never fail: errors serve the default. `evaluate` returns the `Evaluation<T>`; `Evaluator::error()` says why definitions are unavailable.
- `Source::sync()` drives the client on long-running servers; `Evaluator::flush()` is for `wait_until`.
- Tests build an `Evaluator::builder()` with fixed values (`value`, `set` for a derived set); unset flags serve their defaults.

#### Provider Seam

Vercel Flags is the only provider, so there is no provider trait yet: a [[crates/vercel-flags/src/source.rs#Source]] wraps a core `FlagsClient`, and each evaluator holds one core `Snapshot` (or fixed values in tests). A public provider trait can be added later without breaking the API.

### Blocking API

Both crates have a `blocking` feature mirroring the async API with the same names, as vercel-blob does ([[runtime#Blocking API]]): a per-client runtime thread and synchronous calls.

`sync()` returns a guard that runs the driver on the client's runtime until dropped. The blocking `evaluate` needs `T: Clone` so the default can be served even if the runtime thread cannot run the call.

### Dependencies

All pure Rust, each subject to [[build-speed]] and [[portability]].

- Core: `regress` (ECMAScript regex; `regex` lacks lookarounds and backreferences), `arc-swap`, `crossbeam-queue`, `xxhash-rust` (`xxh32` only).
- `derive`: `vercel-flags-derive` (`syn`, `quote`, `proc-macro2`, already built for `serde_derive`).

### Tests

The crates have their own Rust tests; specs are [[tests#vercel-flags-core]] and [[tests#vercel-flags]].

- Engine tests use the counts and variants `@vercel/flags-core`'s own tests state, so buckets match bit for bit.
- Wire tests run against a scripted local server (`crates/vercel-flags-core/tests/support`). Tests that wait for timers use real time: a paused tokio clock auto-advances past request timeouts.
- Compile-fail doctests pin wrong-source reads (`E0277`), `decide` on a provider flag (`E0599`) and wrong-source fields in derived sets.

### Deviations

Interface differences from the TypeScript SDKs are recorded (prefixed "Flags:") in [[api-design#Deviation Log]] so they are not "fixed" back.

### Features

TLS, compression and protocol features are forwarded to vercel-core as vercel-blob does.

| Crate | Feature | Default | Effect |
|---|---|---|---|
| both | `blocking` | | synchronous mirror on a per-client runtime thread |
| both | `local-refresh` | yes | forwarded to [[oidc]]: mint OIDC tokens from the CLI login |
| `vercel-flags` | `derive` | | `#[derive(FlagSet)]` |
