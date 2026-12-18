# Flags

The `vercel-flags-core` crate: the Vercel Flags wire protocol, the engine that decides flags locally, and the client and driver that load the definitions.

Status: the client loads and refreshes definitions and reports usage; the update stream is not implemented. [[tests#vercel-flags-core]] pins what is.

## Scope

Vercel Flags has no per-flag evaluation endpoint: an SDK downloads a project's definitions (a datafile) and evaluates locally. This crate is a Rust `@vercel/flags-core`: that evaluation, and a client that keeps the datafile current.

Not here yet: the update stream (`/v1/stream`) and a typed Flags SDK on top.

## Reference SDKs

The behaviour reference, with the revision read, so later upstream changes can be compared.

- `github.com/vercel/flags` at `65df9b7`: `packages/vercel-flags-core` (`@vercel/flags-core` 1.10.3), `evaluate.ts` and its tests. The client's requests were checked against `0a7440a` (`controller/fetch-datafile.ts`, `controller/auth.ts`, `controller/header-source.ts`, `utils/ingest.ts`, `utils/usage/`, `utils/scheduler.ts`).
- Docs: <https://vercel.com/docs/flags/vercel-flags/sdks/core>.

The engine port was written by George (vercel/vercel-rs#12). Its client was not carried over: the one here is built on [[architecture#Crates#vercel-core#Context]] and a driver task ([[flags#Client#Driver]]).

## Wire Protocol

JSON over HTTPS against `https://flags.vercel.com`. The server derives the project and environment from the credential.

- **Credential**: a bearer SDK key (`vf_server_…`, `vf_client_…`, or a connection string `flags:…&sdkKey=vf_…` from which the key is taken; anything else is `Error::InvalidSdkKey`), read from `FLAGS`; otherwise the Vercel OIDC token of [[architecture#Crates#vercel-core#Context#OIDC Token Chain]]. A `token_provider` on the builder replaces both with any vercel-core `TokenProvider`, asked before every attempt.
- **Datafile**: `GET /v1/datafile` returns the full definitions.
- **Headers**: `Authorization: Bearer`, a `User-Agent` (`vercel-flags/<v>`), `X-Vercel-Env: $VERCEL_ENV` when set, and `X-Vercel-Flags-Project-Id` to read another project's flags.
- **Usage**: `POST /v1/ingest` takes a JSON array of at most 2000 events ([[flags#Wire Protocol#Usage Ingest]]).
- **Config versions**: on Vercel each incoming request carries `x-vercel-flags-config-versions: flags_<projectId>=<configUpdatedAt>;…` (or `flags-config-versions`), the version the platform expects that project's definitions to be at.

### Usage Ingest

`/v1/ingest` takes two kinds of event, each `{ type, ts, payload }`: config reads, which are what Vercel Flags bills, and evaluation counts for the dashboard's charts and `vercel flags evaluations`.

- `FLAGS_CONFIG_READ`: one per incoming request that read the definitions, identified by `vercelRequestId` (the request's `x-vercel-id`), with `invocationHost`, `deploymentId`, `region`, `environment` (`VERCEL_ENV`, else `NODE_ENV`), the served `configUpdatedAt` and `revision`, `configOrigin` (`in-memory` when fetched, `embedded` when given to the builder), `cacheStatus` (`HIT`/`MISS`), `cacheIsBlocking`, `cacheIsFirstRead`, `cacheAction`, `duration` and `mode`.
- `FLAG_EVALUATION`: `evaluationCount` per `flagKey`, `variant` (id), `reason`, `revision` and minute (`periodStartedAt`), with an optional `clientName`.
- Requests add `Content-Type: application/json`, `X-Vercel-Flags-Flush-Reason` (`idle_timeout`, `max_timeout` or `shutdown`) and, when authenticating with an SDK key, the deployment's OIDC token as `X-Vercel-Flags-OIDC-Token` if one is available.
- No entities and no flag values are sent.

Metering is self-reported: nothing else tells the server that a cached datafile was read, so under-reporting is under-billing. The Rust client has no stream or streaming mode, so it reports `cacheAction` `REFRESHING` (or `NONE` without a driver) and `mode` `vercel` or `poll`.

## Datafile

A datafile is the packed definitions for one project and environment, as served by `GET /v1/datafile` and printed by `vercel flags datafile --json`.

- Top level: `projectId`, `environment`, `definitions` (key → flag), optional `segments` (id → segment), `configUpdatedAt` (number or numeric string), `revision`.
- Flag: `variants` (JSON values), optional `variantIds`, `seed`, `experiment`, and `environments` (name → config).
- Environment config: a variant index (paused), `{ reuse: "<env>" }`, or `{ targets?, rules?, fallthrough }`. Targets are one target list per variant index: `kind → attribute → [values]`.
- Rule: `conditions` (all must match) and an `outcome`: a variant index, `split`, `rollout` or `experiment`.
- Condition: `[lhs, comparator, rhs, options?]` where `lhs` is an entity path such as `["user", "id"]` or `"segment"`; `options` is `"i"` or `{ i: true }` for case-insensitive comparators.
- Segment: `include`/`exclude` target lists and rules whose outcome is `1` (everyone) or `{ type: "split", base, passPromille }`.

[[crates/vercel-flags-core/src/datafile.rs#Datafile]] parses it, also accepting the CLI's `{ "datafile": … }` wrapper. Only a malformed envelope (no project, environment or definitions) is an error.

Decoding is tolerant: unknown fields are ignored, `null` reads as absent, and each flag, environment, rule and segment decodes separately, so a malformed one fails only the evaluations that reach it.

## Evaluation Engine

Evaluation is a pure function of definition, environment, segments, entities and the current time; it must be bit-for-bit compatible so a user lands in the same bucket from every SDK.

Order: a paused environment returns its variant (`paused`); `reuse` follows another environment (cycles are an error); the first matching target list wins (`target_match`); then the first matching rule (`rule_match`); else the fallthrough (`fallthrough`).

- **Hashing**: xxHash32 of the entity value's UTF-8 bytes, seeded with the flag's `seed` (default 0); only strings are bucketed, anything else gets the default variant.
- **Bucket boundaries** in the 2³² hash space: `floor(numerator / denominator × 2³²)` in f64. Splits use cumulative weights; rollouts and segment splits use a 100 000 scale.
- **Rollouts** walk `[promille, durationMs]` slots from `startTimestamp`, then serve `finalPromille` (default everyone).
- **Experiments**: enrol by hashing with `enrollmentSeed` (default 0) against `rampPercentage` out of 100, then pick a weighted variant with the flag seed.
- **Comparators**: `eq`/`!eq` (strict), `oneOf`/`!oneOf`, `containsAllOf`/`AnyOf`/`NoneOf`, `startsWith`, `endsWith`, `contains` and negations, `ex`/`!ex`, `gt`/`gte`/`lt`/`lte`, `regex`/`!regex` (inputs over 10 000 UTF-16 units never match), `before`/`after`. Unknown comparators never match.
- **Segments** referencing segments are followed 32 deep; deeper or cyclic references fail the evaluation.

### JavaScript Semantics

Datafiles are written for a JavaScript engine, so its semantics are emulated, not approximated (`engine/js.rs`).

- `regex` patterns and flags are ECMAScript (via `regress`), with `g`/`y` stripped before the remaining flags are checked. Without `u`, patterns and inputs are both UTF-16 code units.
- Matching backtracks, as V8 does, so a pattern with nested quantifiers on an attribute end users control can burn CPU on crafted input below the 10 000 cap; TypeScript has the same exposure. Parity is kept and the risk is documented in the crate docs.
- `gt`/`lt` use JS relational comparison: numbers numerically, two strings by UTF-16 code units, mixed types through `ToNumber`.
- `before`/`after` parse ISO 8601 like `new Date(string)`: days up to 31 roll over and times beyond ±8.64e15 ms are invalid. A missing offset is UTC, where JavaScript uses the machine's time zone (UTC on Vercel Functions).
- Entity paths walk objects and arrays; `ignoreCase` lower-cases strings and string arrays on both sides.

## Client

[[crates/vercel-flags-core/src/client.rs#FlagsClient]] evaluates against definitions that its driver loads; the two are built together and the application spawns the driver.

```rust
let ctx = Context::from_env()?;
let (flags, driver) = FlagsClient::new(&ctx)?;      // no I/O
tokio::spawn(driver);

let flags = flags.with_context(&ctx.with_headers(&headers));   // per request, on Vercel
let sale = flags.evaluate("summer-sale", false).entities(&user).await;   // Evaluation<bool>
let snapshot = flags.snapshot().await;              // one revision for several flags
let sale = snapshot.evaluate("summer-sale", false, &entities);          // synchronous
flags.ready().await?;                               // optional: fail fast at startup
flags.shutdown().await;                             // stops the driver
```

The client does no network work. It reads the definitions the driver last published, so evaluating is a lookup, and it never returns an error: without definitions the default is served with `EvaluationError::Unavailable`.

### Driver

[[crates/vercel-flags-core/src/driver.rs#Driver]] is a future that does all of a client's network work in one task: the first fetch, later refreshes and usage reports. It ends after `shutdown()` or when every client clone is dropped.

- **Why a pair**: the library spawns nothing ([[runtime#Runtime Compatibility Rules]]), so the work needs a task the application owns. Returning the driver with the client, `#[must_use]`, makes it hard to forget, where a separate method to call would be silent when skipped.
- **One owner**: only the driver fetches, so there is no shared-fetch coordination between readers: they ask it over a channel and wait on the state it publishes (a `tokio::sync::watch`). What clients tell it (the latest request's context, whether version headers are in use, the usage counted so far) sits behind one `std::sync::Mutex` held for a few instructions ([[api-design#Rust Idioms]]).
- **Not running**: a dropped driver is seen at once; one that is kept but never polled, after the client's timeout. Either way flags serve defaults and one warning is logged.

#### Fetching

The driver fetches at startup, then when a reader asks or on its poll interval; each fetch goes through vercel-core's `RetryPolicy`.

- Retried: transport failures, `408`, `5xx`, failed credential lookups, and `429` after its `Retry-After`. Not retried: `401`, other `4xx` and missing credentials. Two retries by default, each attempt bounded by the client's timeout.
- Definitions only move forward: a response with an older `configUpdatedAt` than the one held is ignored.
- A failure keeps the definitions already loaded and records the error, which the next success clears.
- Polling (30 s by default) stops once a request has named this project's config version: the platform then says when definitions change. The driver sleeps exactly until the next poll or usage flush is due, or indefinitely when neither is; it has no periodic tick.
- For one second after a fetch its answer stands, for the driver and for readers, so a version the server does not have yet costs one fetch, not one per request.

#### Reporting

Evaluations and config reads are counted under the shared lock as they happen, already aggregated; the driver takes the batch and posts it ([[flags#Wire Protocol#Usage Ingest]]).

- **Counting**: a snapshot taken with a request's context that has an `x-vercel-id` records one config read, once per request id within a batch. Each `Snapshot::evaluate` adds to its flag's count unless `evaluation_metrics(false)`. Reads outside a request are not billed, as in TypeScript.
- **Schedule**: a batch is sent five seconds after its last event or a minute after its first, as `@vercel/flags-core`'s scheduler does, and on `flush()`, `shutdown()` and when the last client is dropped. The first event of a batch wakes the driver so it can schedule the flush.
- **Sending**: in chunks of 2000 through the retry policy. A batch that still fails is dropped with a `tracing` warning; reporting never fails or delays an evaluation.
- **Bound**: at most 100 000 distinct pending events; beyond that new ones are dropped with one warning, so an app that never runs the driver does not grow without limit.

### Flushing

[[crates/vercel-flags-core/src/client.rs#FlagsClient#flush]] asks the driver to send the pending batch and waits for it; `shutdown()` does the same and then stops the driver.

Both return at once, with the not-running warning, when the driver was dropped or has not been polled by the client's timeout. A server that keeps running needs only `shutdown()` before exit, for example on `SIGTERM`; where the process is frozen between requests ([[flags#Client#Hosting]]), awaiting `flush()` before responding is the only way to be sure a batch is sent.

### Reading Definitions

[[crates/vercel-flags-core/src/client.rs#FlagsClient#snapshot]] returns the published definitions, first waiting for the driver when they are missing, or when the request's headers expect a newer version and the held one is not recent.

- **Stale while revalidate**: when a request's version header is newer than the held definitions, they are still served, and the driver asked to fetch, if they were current within the window (10 s by default, as in `@vercel/flags-core`): a request named their version, or the driver fetched them. Older than that there is no telling how far behind they are (an instance thawed after a long freeze), so the read waits.
- A request naming exactly the held version renews that window; an older one does not.
- A wait is bounded by the client's timeout (10 s by default), after which what is held is served.
- With definitions to serve, a read does not wait after a failed fetch: an outage delays no one. Without any, each read waits for one fetch attempt.
- A request's context that carries an OIDC token is kept for the driver, which works outside requests and on Vercel has no other token. The startup fetch there fails with missing credentials, and the first request's read triggers the fetch that succeeds.
- A `Snapshot` evaluates synchronously against one revision; `evaluate()` is a snapshot and one evaluation.

### Configuration

`FlagsClient::new(&ctx)` covers the common case; the builder has the rest.

| Setting | Builder | Default |
|---|---|---|
| credential | `sdk_key`, `token_provider` | `FLAGS`, else the context's OIDC token |
| source project | `project` | the credential's project |
| bootstrap | `datafile` | none: the first read waits for the first fetch |
| endpoint | `api_url` | `https://flags.vercel.com` |
| timeout | `timeout` | 10 s, per request attempt and per wait for definitions |
| retries | `retry` | two |
| polling | `poll_interval` | 30 s |
| freshness | `stale_while_revalidate` | 10 s; zero always waits for a newer version |
| reporting | `evaluation_metrics`, `client_name` | evaluation counts on; no name |

### Hosting

Where the driver makes progress depends on how the platform runs the process, measured on 2026-12-17 and 2026-12-18 with probes whose background tasks record their own pauses.

- **Functions on the Lambda backend** (where a standalone `@vercel/rust` server ran): the instance is reused across requests but frozen between them, within about 100 ms of each response. The driver runs only while a request is in flight. Polling and a long-lived stream cannot be relied on, so freshness there comes from version headers, and a usage batch waits for the next request unless the handler awaits `flush()`.
- **Functions on Hive** (measured with a Python function; Rust not tested there): the process keeps running while idle and receives `SIGTERM` about 36 s after its last request, so `shutdown()` on `SIGTERM` sends the last batch.
- **Container runtime** (`@vercel/container`, the output buildpack Rust apps use): the process keeps running while idle and receives `SIGTERM` about five minutes after its last request. The driver works as on any server, and `shutdown()` on `SIGTERM` sends the last batch.
- **Elsewhere**: a long-running server; the driver polls.

## Crate

Evaluation itself is [[crates/vercel-flags-core/src/datafile.rs#Datafile]], usable without a client, and its result [[crates/vercel-flags-core/src/evaluation.rs#Evaluation]]. The crate has `publish = false`.

```rust
let datafile = Datafile::from_json(bytes)?;                          // or from_value
let sale = datafile.evaluate("summer-sale", false, &entities);      // Evaluation<bool>
let at = datafile.evaluate_at("summer-sale", false, &entities, t);  // rollouts at a given time
```

- The default is required and evaluation never returns `Err`: a missing flag, a malformed definition or a value that is not a `T` serves the default with `Reason::Error` and an `EvaluationError` (`FlagNotFound`, `TypeMismatch`, `InvalidDefinition`, and from the client `Unavailable` and `InvalidEntities`). TypeScript throws without a default.
- `T` is any `DeserializeOwned`; entities are a `serde_json::Value` (`EvaluateRequest::entities` takes any `Serialize`), and `null` evaluates like `{}`.
- `Evaluation<T>` carries `value`, `reason` (`Paused`, `TargetMatch`, `RuleMatch`, `Fallthrough`, `Error`) and `variant_id` when the datafile names variants.
- The environment evaluated is the datafile's own `environment`, which the server chose from the credential.

### Dependencies

Beyond vercel-core and what it already builds, both pure Rust and subject to [[build-speed]] and [[portability]]: `regress` (ECMAScript regex; `regex` lacks lookarounds and backreferences) and `xxhash-rust` (`xxh32` only).
