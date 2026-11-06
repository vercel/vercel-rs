---
lat:
  require-code-mention: true
---
# Tests

Key behavioural test specifications. Each leaf section must be referenced by exactly one `// @lat:` comment next to the test that covers it.

## vercel-core

Core behaviour that users depend on: secret redaction, plus TLS that enterprise and static-binary users depend on, exercised against a local HTTPS server signed by a freshly generated private CA.

### Token Debug is redacted

Formatting a `Token` with `{:?}` prints `Token("***")`, never the secret, so credentials cannot leak through logs or error reports ([[standards#Secrets Handling]]).

### Token memory is zeroized on drop

`Token` storage implements `ZeroizeOnDrop` (checked at compile time) and clones share a single allocation, so the one copy of the secret is wiped when the last clone drops.

### Enforces request timeout on stalled servers

A server that accepts the connection but never responds fails the request with a timeout instead of hanging, because the SDK builder sets a total request timeout (reqwest has none by default).

### Per-request timeout overrides pool timeout

A request-level timeout replaces the pool default in both directions (longer and shorter), so SDK and consumer timeouts work on shared or injected pools.

### Retries with capped exponential backoff

`RetryPolicy::run` retries until success, a `Stop` decision, or `max_retries`, returning the last error. Waits double from the base, are capped (a base above the cap is clamped), and carry 0–100% jitter.

### Honours server retry delays

A `RetryAfter` decision replaces the backoff delay, is capped at `MAX_RETRY_AFTER`, and never extends the retry budget.

### Interrupted response bodies are transient

A connection lost mid-body (which reqwest reports as a decode error) is classified as transient, so it is retried; malformed or corrupt data is not. Checked on real truncated responses and on synthetic causes.

### Retry futures are Send and 'static

The future from `RetryPolicy::run` owns its configuration, so it outlives the policy and can be passed to `tokio::spawn`; required for axum handlers and background tasks.

### Agent detection never reads credential values

Agent detection reads values only for non-secret variables; credential-bearing ones such as `COPILOT_GITHUB_TOKEN` are checked for presence and wiped, never copied into a plain `String`.

### Plain reqwest clients need no provider setup

With default features, `reqwest::Client::new()` anywhere in the application works without installing a crypto provider, because reqwest gets aws-lc-rs built in.

### Negotiates post-quantum key exchange

The default client prefers, and against a capable server negotiates, the X25519MLKEM768 hybrid post-quantum key exchange.

### Rejects untrusted private CA

With default settings, a server certificate chaining to a CA absent from the host store fails the handshake with a certificate error — verification is never weakened.

### Trusts extra corporate root

Adding the private CA via `TlsConfig` (PEM bundle or DER) makes the same server trusted, as needed behind TLS-terminating proxies.

### Honours SSL_CERT_FILE

With `SSL_CERT_FILE` pointing at the private CA, the default client trusts it: replacing the bundle on Linux, adding to the OS store on macOS/Windows.

### Verifies public TLS with default roots

A default client completes a verified handshake with vercel.com. CI runs it in a `scratch` image with no CA files, proving the bundled-roots fallback.

## vercel-blob

Wire-level behaviour of the Blob client against a scripted local server, so parity with the other Blob SDKs is checked on the actual requests.

The server answers the API over HTTP and the blob hosts over HTTPS with a throwaway CA, which clients trust through `TlsConfig` like a corporate root.

### Put sends the Blob wire format

A put is `PUT <api>?pathname=` with the body, bearer token, `x-api-version: 12`, `x-vercel-blob-store-id`, a `<storeId>:...` request id, attempt `0` and every `x-*` option header, and decodes the typed result.

### Retries transient failures with one request id

`internal_server_error`, code-less 5xx, dropped connections and `service_unavailable` are retried; every attempt resends the body with the same request id and an incrementing attempt header.

### Does not retry client errors

`forbidden`, `rate_limited` (exposing `Retry-After`) and unrecognised codes are returned after a single request, mapped to their error variants.

### List pages follow the cursor

`pages()` sends the prefix, limit and mode on every request, passes each page's cursor to the next, and ends after the page whose `hasMore` is false.

### Get streams private blobs with the token

A get by private URL sends the bearer token (inferred from the host, no setter) and `cache=0`, exposes header metadata (content type, size, ETag, `Last-Modified`) and streams the full body.

### Decodes compressed responses

With `compression`, requests advertise gzip, deflate and br, and gzip-encoded API and download responses decode transparently; a download's `size()` is then `None`.

### Pathnames that cannot be read back are rejected

Write validation refuses `.`/`..` segments and control characters (C0, DEL, C1) and accepts names that read back live: dots inside names, escaped `%2e`, zero-width and BOM characters, trailing `/`.

### Targets never resolve to a different blob

`BlobRef` refuses dot segments in pathnames and raw URL strings before parsing, which would otherwise rewrite `dir/../file.txt` to another blob.

Covered forms: `%2e`, backslashes (also right after the host), and dots split by tabs or newlines. A property test checks that no accepted URL loses a segment when parsed.

### Unreadable pathnames are rejected before any write

Put (both modes), copy targets, folders and multipart creation refuse dot segments and control characters, and `head`/`delete` refuse dot-segment targets, all without sending a request.

### Empty bodies upload the same in both modes

`.multipart(true)` with an empty body sends one ordinary `PUT` and starts no session; an empty manual part is refused locally.

### Resumed uploads send the persisted ids and options

A handle rebuilt with `resume_multipart_upload` sends the stored upload id, encoded key and put options with each part and the completion, and accepts parts recorded earlier.

### Pathnames map to URLs literally

Blob URLs escape each pathname segment like `encodeURIComponent`, so literal `%`, `\`, `?`, `#`, `+` and non-ASCII round-trip through `pathname_of`, nothing leaks into the query or fragment, and dot segments are rejected.

### Downloads report decoded pathnames

A download by URL (or `GetBlob::from_response`) reports the percent-decoded pathname while requesting the encoded path.

### Downloads resolve tokens when they are used

With a rotating provider and no store id, a get by pathname sends the token resolved after its `head` lookup, not the one from before it; public URL downloads never resolve a token.

### Get timeouts cover the metadata lookup

When the token has no store id, `get(..).timeout(..)` also bounds the `head` lookup it needs, instead of the client's default timeout.

### Get infers access from the URL

A `*.private.blob.vercel-storage.com` URL is fetched with the token and a public one without; an explicit `access` overrides the URL.

### BlobRef targets results, URLs and pathnames

Results (`&PutBlob`), URL strings and `BlobRef::pathname` all target the right blob in `head` and `delete`; malformed URLs fail before any request.

### Builders can be awaited directly

Request builders implement `IntoFuture`, so `.send()` is optional, and the awaited future stays `Send + 'static`.

### Result types are constructible for test doubles

External callers construct PutBlob, HeadBlob, ListBlob, Folder and Part with explicit fields. Constructors preserve supplied metadata, optional ETags and BlobRef targets; ListPage retains a valid empty default.

The integration test checks all upload fields, head/list size and timestamp, head-only content properties, folder identity, part ETag and result-to-BlobRef conversions. It also verifies empty page contents, folders, pagination state and next cursor. Compile-fail doctests reject `Default` construction for the five entity types; this does not change response deserialization.

### Metadata responses reject missing required fields

Head and list JSON must supply URL, download URL, pathname, size and upload time. Head additionally requires its content headers; list omits them. A supplied zero size is valid, but absent data never becomes zero or the epoch.

### Multipart uploads split, retry and order parts

`put(..).multipart(true)` creates an upload, sends 8 MiB slices with the multipart headers (URI-encoded key), retries only a failed part, and completes with parts sorted by number.

### Multipart concurrency is bounded without spawning

The driver bounds parts in flight, numbers from 1, polls source and parts together, and stops at either error even while the source is pending. Zero concurrency means one; part 10,001 is refused before starting.

### Blocking client mirrors the async API

The blocking client runs put, head, get (as `io::Read`), paginated list, multipart and delete with the same builders and a synchronous `send()`.

### Empty reads return without waiting

`read(&mut [])` on a blocking download returns `Ok(0)` without network I/O, even while the body is stalled, and leaves the body intact for later reads.

### Files upload in one replayable request by default

`put_file` sends one `PUT` with the file's exact `Content-Length`, and a retry resends the whole file; with `.multipart(true)` it reads the file into parts. A missing file is `Error::Body`.

### Streams upload in one request unless multipart

`put_stream` sends one chunked `PUT` that is not retried; with `.multipart(true)` chunks are regrouped into 8 MiB parts, only a failed part is retried, and an empty stream is an ordinary put.

### Downloads save to disk atomically

`save_to` writes the whole download to the target; a download that fails midway leaves an existing file intact and no temporary file behind.

### Buffered blocking saves share atomic persistence

A blocking test double replaces a complete target with its existing permissions; failed persistence preserves directories and neighboring files with no temporary file leaked. No runtime is needed.

### Saved downloads preserve destination permissions

On Unix, new downloads are owner-only and replacement keeps an existing regular file's permission bits, including restrictive or shared modes. Replacing a symlink leaves its referent intact and uses owner-only permissions.

### Partial downloads stay owner-only

On Unix, bytes written during a stalled download remain owner-only even when replacing a shared destination. Cancelling removes the partial file and preserves the original contents and permissions.

### Blocking saves preserve destination permissions

On Unix, both streamed blocking downloads and buffered test doubles create owner-only new files and preserve existing restrictive or shared destination permissions.

### RFC3339 parsing preserves accepted forms

Replacing the date parser retains lowercase and space separators, offsets including negative zero hours, pre-epoch fractions, nanosecond truncation and leap-second carry, without exposing a date crate publicly.

### HTTP metadata accepts all date formats

Last-Modified timestamps accept IMF-fixdate, RFC850 and asctime plus the existing RFC 3339 fallback, so valid HTTP metadata is not silently lost.

### Mock requests use standard HTTP framing

The hyper-backed mock decodes chunk extensions and trailers into the exact request body and retains the request method, target and headers used by wire-level assertions.

### Concurrent saves never corrupt the target

Two `save_to` calls to one target, interleaved so one renames while the other is still writing, each produce a complete file: the target ends as the last finished download, with no temporary files left.

### Saves accept long destination names

`save_to` a 240-byte file name succeeds and leaves only the target: the temporary name derived from it still fits a 255-byte name limit. On Windows the name is shorter, keeping the whole path within `MAX_PATH`.

### API URLs keep their query

With an API URL like `.../api/blob/?tenant=t`, put, delete and multipart create go to `/api/blob`, `/api/blob/delete` and `/api/blob/mpu`, each keeping `tenant=t`.

### Not modified saves keep the target

`save_to` on a `304` answer to `if_none_match` returns `0` and leaves the existing file's bytes as they were, with no temporary file.

### Files that change size fail without retries

A `put_file` whose file grows or shrinks between attempts, including growing from exactly one read chunk, fails with `Error::Body` naming the size change, instead of sending other bytes under the declared length or retrying until the budget runs out.

### Timeouts bound inactivity in streamed transfers

A stream upload and downloads (`bytes`, `save_to`) that pause less than the timeout but take longer than it in total succeed; a stalled stream still fails promptly with a timeout.

### Uploads allow time for storing large bodies

Once a 16 MiB stream or file body is sent, the wait for the response may exceed the timeout by the size allowance (the service stores bodies before answering), with no retry; a small body against a server that never answers still times out promptly.

### Resolved URLs must be blob hosts

A get by pathname whose `head` answer names a host outside Vercel Blob fails with `InvalidInput` before any download, private or public, so the token never reaches it.

### Responses end the storage allowance

After a 16 MiB upload, a response whose body stalls fails after about the timeout, not the timeout plus the 2 s allowance. The case with headers delayed 800 ms checks that the active timer is shortened after the response arrives.

### Multipart parts are bounded by inactivity

An 8 MiB part answered 1.2 s after its body, with a 500 ms timeout, succeeds without a retry, like single-request uploads.

### Stalled multipart sources time out

A multipart stream source that stalls before its first part, or after one, fails promptly with a timeout instead of waiting forever.

### Multipart files check the part limit first

A sparse file needing 10,001 parts is refused with the part-limit error before any request (Unix only, where sparse files cost no disk).

### Bodies go out in small frames

`StreamBody` hands a large chunk to the connection in 64 KiB frames, so progress follows the network rather than the source's chunks.

### Known lengths hold the last frame until the end

A known-length body keeps its final frame until the source ends, releases it then, and fails with the size-change error if the source yields more.

### Blocking reads stay failed after a failed call

A blocking download whose runtime call panics fails later reads too, rather than returning `Ok(0)` as if the blob had ended.

### Upload progress follows the body

In-memory, file and stream uploads report `{0, total}`, one event per 64 KiB frame, nothing at 100% before the response, then `{total, total}`; a retry counts again from the start, and a stream's total is `None` until it ends.

### Multipart progress sums its parts

Parallel parts, one retried after sending its whole body, report from `{0, total}` to a single final `{total, total}` without ever exceeding the total.

### Download URLs come from blob URLs

`download_url` adds `download=1` keeping other parameters, is idempotent, matches a result's `download_url`, and refuses pathnames, foreign hosts and invalid URLs; a download URL works as a `get` and `head` target.

### Blocking uploads report progress

A blocking `put_reader` reports from `{0, None}` to `{len, Some(len)}`.

### Blocking callbacks cannot reenter the runtime

A blocking progress callback that calls a clone of the same client receives an immediate configuration error. The nested request sends nothing, and the outer upload still completes instead of deadlocking.

### URL schemes are case-insensitive

`HTTPS://…` is a URL, not a pathname: `get` fetches the blob it names.

### Blocking reads stay failed after an error

After a blocking download's read fails mid-body, a later `read` and `chunk` fail too, rather than returning `Ok(0)` as if the blob had ended.

### Blocking not modified saves keep the target

The blocking `save_to` on a `304` returns `0` and leaves the existing file untouched.

### Credentials never travel over plain HTTP

A private download from an `http://` blob URL, whether given by the caller (access inferred or explicit) or resolved by `head`, fails before any request carries the token.

### Cancelled saves leave no temporary file

A `save_to` dropped midway by an outer timeout removes its temporary file: nothing is left in the target directory.

### Upload source failures are not retried

A stream that fails mid-request yields `Error::Body` with the source's message, not a retryable transport error, and the request is not retried.

### Large chunks become parts without copying

A chunk larger than a part is cut into zero-copy parts (they point into the chunk's memory); only a part topped up from a smaller chunk is assembled by copying.

### Blocking file and reader uploads

The blocking client uploads files and any `io::Read` in one request or in parts (reads on the blocking pool), and saves downloads to disk.

### Blocking calls work from any thread without panicking

Blocking calls complete from a plain thread, from inside a `current_thread` runtime and from `spawn_blocking`, and dropping the client inside a runtime does not panic.

### Operation futures are Send and 'static

A `send()` future can be passed to `tokio::spawn` after the client that created it is dropped, as axum handlers and background tasks need.

### Reads configuration from the environment

`BlobClient::from_env` picks up the token, API URL, retry count, API version override and `x-content-length` switch from the environment, and fails with a clear error when no token is set.

### Public store round trip

Against the live service: put (duplicate rejected, overwrite, random suffix), head by URL and pathname, get with ETag and `304`, copy, folders, paginated and folded list, then delete until head and get report not found.

### Private store requires the token

Against the live service: a private upload is readable with the store token and refused without it.

### Invalid token is rejected without retries

Against the live service: a token with the right store id but a wrong secret fails fast with the forbidden error and is not retried.

### Multipart upload round trip

Against the live service: an automatic two-part upload of incompressible data reads back byte for byte, and manual parts completed out of order assemble correctly.

### Blocking round trip

Against the live service: the blocking client uploads, reads (via `io::Read`), lists and deletes a private blob.

### Literal pathnames round trip

Against the live service, unusual pathnames read back by pathname and by URL, with the service's exact URL and the original pathname.

Names: `a%20b.txt`, `a b.txt`, `back\slash.txt`, `q?x=1#frag.txt`, `plus+sign.txt`, `trailing.`, `space .txt`, non-ASCII names, and an empty body.

### Empty multipart uploads preserve put semantics

Against the live service: an empty body uploaded with `.multipart(true)` succeeds like an ordinary put, reads back empty and is deleted.

### Sync replaces edits that preserve file size

Two live private sync runs change `hello` to `jello` without changing the file size. The second run must succeed and store the new bytes; the probe cleans up the remote object and local directory before checking results.

### File and stream uploads round trip

Against the live service: a file and a stream, each in one request and in parts, read back byte for byte through `save_to`.

## vercel-oidc

OIDC token lookup and local refresh ([[oidc]]).

### Request tokens stay with their request

A request's header token wins for that request and is never stored: later lookups use the environment, and inside a `RequestContext` scope (also through `TokenProvider`) only that request's token is seen.

### The token file beats the environment

A valid token file wins over `VERCEL_OIDC_TOKEN`; a missing or expired file falls through to it, and with no fresher source an environment token near expiry is still served.

### Expiration buffers skip short-lived tokens

A token that would expire within the requested `expiration_buffer` is skipped, whether it came from the environment or the request, so the lookup fails instead of handing out a token about to lapse.

### Token files are re-read as they rotate

A missing file is tried again after the retry delay; within 60 s of expiry a rotated file is read, earlier rotations wait until the file is due, and a failed re-read keeps the last valid token.

### Token files near expiry are read at most every 30 s

Inside a token's final 60 s an unrotated file is not re-read on every lookup: the next read waits for the 30 s retry window, and a rotation is picked up once it has passed.

### Refresh failures stay retryable through vercel-core

Converted to vercel-core's error (what `TokenProvider` callers see), a failed refresh becomes retryable `CredentialsUnavailable` with the original error as its source; missing credentials stay `MissingCredentials`.

### Mints for the linked project and caches it

The mint posts to `/v1/projects/<id>/token` with the CLI login as bearer and the team as `teamId`, writes the shared cache, and serves later lookups from memory or the cache without minting again.

### Explicit projects beat the link

Builder `project`/`team` mint without reading `.vercel/project.json`, a request can name another project, a project alone is enough when nothing is linked, and with no project the lookup reports missing credentials.

### Mint failures retry, back off and fall back

`503` and `429` are retried, a rejected login (401) or one without access to the project (403) is not and says what to check, and when minting keeps failing a still-valid cached token is served and minting pauses for 30 s.

### Failed mints throttle every lookup

After a failed mint, lookups within 30 s fail at once without a request even when no cached token exists; a rejected login (401) stays a missing-credentials error while throttled.

### A refused target throttles only itself

A 403 or 404 for one project and team throttles only that target, with its own error; other targets, including the same project in another team, still mint, while a rejected login (401) throttles every target.

### Team overrides never share tokens

The same project slug for two teams mints two tokens; each is reused from memory for its own target only, and neither is written to the shared disk cache.

### Expiring environment tokens yield to a local refresh

An environment token with more than 15 minutes left is used without minting; with less, a linked project gets a freshly minted token instead.

### Concurrent lookups share one mint

Ten concurrent lookups in a linked project make one mint request and all get its token.

### CLI logins are read where the CLI keeps them

An expired OAuth login fails without a request, a `--token` login without `expiresAt` works, keyring storage suggests `vercel project token`, and the CLI directory and token cache follow `XDG_DATA_HOME`.

### Deployments never look for a linked project

With `VERCEL` set, local refresh is skipped: no project walk, no CLI login and no request.

### Verifies signature, issuer, time and claims

A token signed by a published key verifies with the deployment's project and environment, narrows by owner, audience and accepted values, rejects Passport tokens signed with the same key, and all of it costs one key fetch.

### Rejects forged, stale and confused tokens

Expired, not-yet-valid, future-issued, lookalike-issuer, `exp`-less and tampered tokens are rejected; a missing `kid`, a `crit` header, a non-RS256 `alg` or a non-JWT fail before any key is fetched.

### Verification fails closed without expectations

Without a known project or environment, verification fails before any request; `Expect::Any` for the project needs an expected owner or audience.

### Key rotations are fetched, unknown keys throttled

A token naming a newly published key triggers one refetch and verifies; a key that is never published costs one fetch per throttle interval; concurrent misses share one fetch.

### Unavailable keys are not invalid tokens

A key set that fails to fetch (503) or is unreadable is `KeysUnavailable` and transient, also during the throttle after it without a request; a key Vercel does not publish stays a `Verification` failure.

### Identities match the other SDKs

`identity` returns the digest the reference implementation computes, including sorted audiences and escaped non-ASCII claims, and still rejects expired or tampered tokens.

### Exchanges for an audience and caches until expiry

The exchange posts the deployment's token, audience and `jti` to `/~token`, reuses the result for the same inputs until its `expiry`, exchanges again for other inputs or with `skip_cache`, and never caches results without `expiry`.

### Exchanged tokens honour the expiration buffer

A cached exchanged token that would expire within the requested buffer is not served: the exchange runs again, a fresh token that is still too short is refused as missing credentials, and callers needing less keep the cached one.

### Exchange failures keep their status

A `503` is retried; a `400` is not and keeps its status; `jti` without an audience fails before any request.

### Credentials come from values, OIDC, then VERCEL_TOKEN

Explicit values are used as given; an OIDC token (environment or request) takes both ids from the environment when it has both, else both from its claims; otherwise `VERCEL_TOKEN` needs both ids. `Debug` hides the token.

### Cached tokens are private from creation

A minted token is written to a new `0600` file in a `0700` directory and renamed over the cache entry, so another local user never gets a window to open it and no temporary files remain.

## vercel-headers

The shared request scope ([[architecture#Crates#vercel-headers]]).

### Contexts stay with their scope

`RequestContext::current()` sees the innermost scope across `.await`s and nothing outside it; a spawned task sees no context unless wrapped in the scope again; synchronous code, also on the blocking pool, enters it with `sync_scope`.

## vercel-flags-core

Engine parity with `@vercel/flags-core` (expected values are those its own tests state), and the client's wire behaviour against a scripted local server ([[flags#Crates#Core Crate]]).

### Buckets match the TypeScript engine

xxHash32 reference vectors pass, and splits assign exactly as upstream states: 10 000 ids over four equal weights with seed 9 give 2477/2602/2458/2463, and single ids land on the variants upstream names.

### Segment splits match the TypeScript engine

Segment `passPromille` splits pass exactly the counts upstream states for 10 000 names: 5023 at 50 %, 118 at 1 % and 9903 at 99 %.

### Rollouts follow their slots and equal splits

Before its start a rollout serves the old variant, after its slots everyone gets the new one, and at any promille it assigns every id exactly like the equivalent split, in both variant orders.

### Comparators follow JavaScript semantics

Each comparator matches, misses and handles unset values as in JavaScript; unknown comparators never match.

Covered: strict equality, case folding, `containsAllOf`'s unique-string fast path, relational coercion, ECMAScript regex with the 10 000-unit cap and ISO dates.

### Evaluation order follows the TypeScript engine

Targets win over rules, rules over the fallthrough; paused environments and `reuse` serve their variant; variant ids come back with the value.

### Failed evaluations serve the default

Every evaluation failure serves the default with `Reason::Error` and the matching error, without failing other flags or panicking.

Covered: a missing flag, a value of the wrong type, a missing environment, circular reuse, an out-of-range variant, an unknown outcome and a malformed definition.

### Fetches the datafile with the SDK key

The client fetches `/v1/datafile` with the bearer SDK key, its user agent and the source-project header, then serves later reads from the cache.

### Retries transient failures like vercel-blob

`503` and `429` (after `Retry-After`) are retried through vercel-core's policy; `401` is not, serves defaults with `Unavailable`, and `initialize` reports it as unauthorized.

### Offline clients use only the embedded datafile

An offline client evaluates its embedded datafile without any request or report; without a datafile it fails `initialize` and serves defaults.

### Version headers decide freshness on Vercel

A version header equal to the embedded datafile needs no fetch; a newer one is served stale within the window and refreshed by `flush()`; past the window the read waits for the fetch.

### Concurrent reads share one fetch

Twenty concurrent reads of an empty cache make one datafile request.

### Stale-if-error bounds cached fallback

When refreshes fail, an expired cache is still served inside the stale-if-error window, later reads serve it without waiting for another fetch, and defaults are served after the window.

### The stream keeps definitions current

`sync()` opens the stream with the cached revision and attempt headers, applies `primed`, `datafile` and `ping` messages without fetching over HTTP, and ends on `shutdown()`.

### Usage reports batch config reads and evaluations

One flush sends one config read per request id and aggregated evaluation counts (with reason, client name and revision); concurrent flushes share it; `evaluation_metrics(false)` keeps only config reads.

### Futures are Send and static

`evaluate`, `snapshot` and `flush` futures run on `tokio::spawn` after the client that created them is dropped.

### Blocking client mirrors the async API

The blocking client evaluates, bulk-evaluates, snapshots and fetches with the same names and `.send()`, also from `spawn_blocking` inside a runtime.

### Embedded datafiles of unknown age refresh first

A datafile given to the builder without `fetchedAt` has unknown age, so the first read fetches (serving it if the fetch fails); with a recent `fetchedAt` it is fresh.

### Request OIDC tokens authenticate later reports

On Vercel, an OIDC token from a request header is kept even when the read is served from the cache, so the usage report sent later without a request authenticates with it.

Off Vercel (`VERCEL` unset) the header is ignored, even with version headers turned on. Reads outside Vercel requests (no `x-vercel-id`) record no config read.

### Request scopes supply headers

An evaluation given no headers inside a `RequestContext` scope reads the scope's: its config read carries the scoped request id, and the later report authenticates with the scoped OIDC token.

### Transient credential failures are retried

A token provider failing once with `CredentialsUnavailable` does not fail the read: the fetch is retried and the flag evaluates from the fetched datafile.

### Older requests never renew a failing cache

After a newer version header finds the cache behind and the refresh fails, requests still expecting the old version are served without confirming it, so stale-if-error still runs out.

### Error predicates see through wrappers

`status`, `api_error`, `is_unauthorized`, `is_missing_credentials` and `is_timeout` answer the same for an error seen directly, through its OIDC cause, or shared by concurrent readers.

### Datafiles only move forward

The cache keeps the newer of two datafiles by `configUpdatedAt`, takes the incoming one when either has no version (as TypeScript does), and confirming renews age without replacing the datafile.

## vercel-flags

The typed Flags SDK over offline Vercel sources and test evaluators ([[flags#Crates#Flags SDK]]).

### Const flags read typed values

`const` flags read typed values (including enums) singly, as tuples and with reasons; values of the wrong type and missing flags serve the declared default; definitions keep description, default and options.

### Sources are typed

A flag of a custom source reads from that source's evaluator; reading it from another source's evaluator is a compile error (a `compile_fail` doctest on `Readable`).

### Local flags decide in code

`decide` runs on the evaluator's entities converted to the flag's context, from any source's evaluator; entities of another shape serve the default with `Reason::Error`.

### Test evaluators serve fixed values

`Evaluator::builder` serves fixed values (overriding even `decide`) and defaults for unset flags, with no source or network.

### Evaluator futures are Send and static

Evaluator requests, reads and flushes run on `tokio::spawn` after their source or evaluator is dropped.

### Derived flag sets load together

`#[derive(FlagSet)]` loads declared, inline and local fields in one call, implements `Default` from the declared defaults, lists keys and definitions, can be fixed in tests and honours `#[flag_set(source = …)]`.

### Blocking SDK mirrors the async API

The blocking source and evaluator read flags, reasons and tuples synchronously with the same names.

## Release notices

Guards that keep what users see on crates.io and docs.rs consistent with the release channel.

### Prerelease docs carry the experimental notice

While the shared workspace version is a prerelease, every README, crate-root doc and Cargo `description` says "experimental alpha"; on a stable version none of them may, so promotion must remove it ([[releases#Experimental Notice]]).
