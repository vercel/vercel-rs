# Flags

The `vercel-flags-core` crate: the Vercel Flags datafile format and the evaluation engine that decides flags from it locally.

Status: the engine only. Fetching the datafile, keeping it current and reporting usage are not implemented; [[tests#vercel-flags-core]] pins what is.

## Scope

Vercel Flags has no per-flag evaluation endpoint: an SDK downloads a project's definitions (a datafile) and evaluates locally. This crate is that evaluation, a port of the engine in `@vercel/flags-core`.

Not here yet: a client (credentials, `GET /v1/datafile`, the update stream, freshness), usage reporting to `/v1/ingest`, and a typed Flags SDK on top. The engine does no I/O and does not depend on vercel-core.

## Reference SDKs

The behaviour reference, with the revision read, so later upstream changes can be compared.

- `github.com/vercel/flags` at `65df9b7`: `packages/vercel-flags-core` (`@vercel/flags-core` 1.10.3), `evaluate.ts` and its tests.
- Docs: <https://vercel.com/docs/flags/vercel-flags/sdks/core>.

The port was written by George (vercel/vercel-rs#12) and carried over without its client.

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

## Crate

`vercel-flags-core` has one public type to evaluate with, [[crates/vercel-flags-core/src/datafile.rs#Datafile]], and its result, [[crates/vercel-flags-core/src/evaluation.rs#Evaluation]]. It has `publish = false`.

```rust
let datafile = Datafile::from_json(bytes)?;                          // or from_value
let sale = datafile.evaluate("summer-sale", false, &entities);      // Evaluation<bool>
let at = datafile.evaluate_at("summer-sale", false, &entities, t);  // rollouts at a given time
```

- The default is required and evaluation never returns `Err`: a missing flag, a malformed definition or a value that is not a `T` serves the default with `Reason::Error` and an `EvaluationError` (`FlagNotFound`, `TypeMismatch`, `InvalidDefinition`). TypeScript throws without a default.
- `T` is any `DeserializeOwned`; entities are a `serde_json::Value`, and `null` evaluates like `{}`.
- `Evaluation<T>` carries `value`, `reason` (`Paused`, `TargetMatch`, `RuleMatch`, `Fallthrough`, `Error`) and `variant_id` when the datafile names variants.
- The environment evaluated is the datafile's own `environment`, which the server chose from the credential.

### Dependencies

Both pure Rust, subject to [[build-speed]] and [[portability]]: `regress` (ECMAScript regex; `regex` lacks lookarounds and backreferences) and `xxhash-rust` (`xxh32` only).
