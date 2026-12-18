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

### Capped body reads stop at the limit

`read_capped` appends a body that fits `limit` (exactly, or with room to spare) whole and reports it complete; a longer one is reported incomplete, keeping the whole chunk that crossed the limit. Bytes already in the buffer don't count.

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

### Context

The shared context and its OIDC token chain ([[architecture#Crates#vercel-core#Context]]).

#### Request tokens stay with their request

A request's header token wins in the context derived for that request and is never stored: the app's context and other requests' contexts use the environment, and an expired request token falls through to it.

#### The token file beats the environment

A valid token file wins over `VERCEL_OIDC_TOKEN`; a missing or expired file falls through to it, and with no fresher source an environment token near expiry is still served.

#### Contexts share one pool

A context builds its connection pool once, when first asked, and contexts derived per request share it; a pool given to the builder is used as is and none is built.

#### Token files are re-read as they rotate

A missing file is tried again after the retry delay; within 60 s of expiry a rotated file is read, earlier rotations wait until the file is due, and a failed re-read keeps the last valid token.

#### Token files are re-read every 5 minutes

Far from expiry, a rotated file is not looked at for 5 minutes after the last read, and is picked up once they have passed.

#### Token files near expiry are read at most every 30 s

Inside a token's final 60 s an unrotated file is not re-read on every lookup: the next read waits for the 30 s retry window, and a rotation is picked up once it has passed.

### Local Refresh

Minting OIDC tokens with the Vercel CLI, against a scripted fake `vercel` on the context's `PATH` ([[architecture#Crates#vercel-core#Context#Local Refresh]]). Unix only: the fake is a shell script.

#### Mints for the linked project and caches it

The CLI runs as `vercel project token <id> --format=json --scope <team>` for the linked project; its token is written to the shared cache and later lookups are served from memory or the cache without running it again.

#### Explicit projects beat the link

Builder `project`/`team` mint without reading `.vercel/project.json`, a request can specify another project, a project alone is enough (and passes no `--scope`) when nothing is linked, and with no project the lookup reports missing credentials.

#### Untrusted ids never reach the CLI

A linked project or team id that could be read as an option (`--api=…`, `-t`) is ignored, so the CLI is never run with it.

#### The CLI runs with the context's environment

The CLI sees exactly the context's environment snapshot; without `vercel` on its `PATH` the error says to install it, and `cli` runs an executable found nowhere on `PATH`.

#### Planted programs never run

With an empty and a `.` entry on the context's `PATH`, a `node` planted where they lead does not run when the CLI looks `node` up: the CLI sees only the absolute entries and runs in the home directory.

With only relative entries, or no `PATH`, even an explicit `LocalRefreshBuilder::cli` is not run: minting fails with missing credentials.

#### CLI failures say what to do

A `login_required` report is missing credentials telling the user to run `vercel login`; a text error keeps the CLI's message and is unavailable, as are success without a token and a CLI killed at its timeout.

#### Failed mints throttle and fall back

After a failed mint, lookups within 30 s fail at once without running the CLI again, and a still-valid cached token near expiry is served instead of the failure.

#### A refused target throttles only itself

A failure for one project and team throttles only that target, with its own error; other targets, including the same project in another team, still mint, while a missing login throttles every target.

#### Tokens due for replacement outlast a failed mint

A token minted for an explicit target, kept only in memory, is served after its re-mint fails in its final 15 minutes, and while minting is paused, as long as it is still valid.

#### Team overrides never share tokens

The same project slug for two teams mints two tokens; each is reused from memory for its own target only, and neither is written to the shared disk cache.

#### Expiring environment tokens yield to a local refresh

An environment token with more than 15 minutes left is used without minting; with less, a linked project gets a freshly minted token instead.

#### Concurrent lookups share one mint

Ten concurrent lookups in a linked project run the CLI once and all get its token.

#### Deployments never run the CLI

With `VERCEL` set, local refresh is skipped: no project walk and no CLI run.

#### Opting out never runs the CLI

`without_local_refresh()` on the context builder or on a lookup skips local refresh even with a linked project and a working CLI, so the lookup reports missing credentials.

#### Cached tokens are private from creation

A minted token is written to a new `0600` file in a `0700` directory and renamed over the cache entry, so another local user never gets a window to open it and no temporary files remain.

### Project Credentials

The credentials project-scoped services share ([[architecture#Crates#vercel-core#Project Credentials]]).

#### Default project credentials follow the OIDC token

The OIDC token comes with the team and project its claims name, or both environment ids when both are set; a request context's token wins; `VERCEL_TOKEN` with both ids is used only without an OIDC token.

#### Missing project credentials name the fix

No token, or `VERCEL_TOKEN` without both ids, is `MissingCredentials` naming `vercel env pull`; an OIDC token naming no project is `MissingCredentials` too, never a fallback to `VERCEL_TOKEN`.

### Bodies go out in small frames

Core's `RequestBody` hands a large chunk to the connection in 64 KiB frames, so progress follows the network rather than the source's chunks.

### Known lengths hold the last frame until the end

A known-length body keeps its final frame until the source ends, releases it then, and fails with the size-change error if the source yields more.

### OIDC Exchange

Token exchange (feature `oidc-exchange`) against a scripted OIDC issuer ([[oidc#Token Exchange]]).

#### Exchanges the context's token for an audience

The context's token, from the environment or a request's context, is posted to `/~token` with the audience and `jti`, and the issuer's token is returned; each call exchanges again, and an issuer URL with a path keeps it.

#### Contexts exchange without a client

`ctx.exchange_oidc_token(aud)` exchanges the context's or a request context's token at the issuer set with `ContextBuilder::oidc_url`, and an `OidcClient` without its own issuer uses the context's.

#### Exchange failures keep their status

A `503` is retried; a `400` is not, and keeps its status and message; failures that outlast the retries are `CredentialsUnavailable`.

#### A given token is exchanged without a lookup

A token given with `.token(t)` is exchanged even when the context has none; without one, a context with no token reports missing credentials and sends nothing.

#### Malformed responses are decode errors

A success response with no token, an empty token, invalid JSON or a body over 64 KiB is a `Decode` error and not retried; an oversized error body is truncated and keeps its status.

#### Rate limits wait for Retry-After

A `429` with `Retry-After` is retried after the server's delay, not the backoff's, and the retry's token is returned.

#### Exchange requests redact their token

An exchange request's `Debug` shows its audience but not a token given with `.token(t)`.

## vercel-drives

Wire-level tests of the Drives client against a scripted local Drives API; behaviour follows [[drives]].

### Get or create sends the Drives wire format

`get_or_create` posts `{projectId, maxSizeBytes, region}` with only `teamId` in the query, a bearer token and the SDK user agent; `created` is true only for `201`, and the decoded Drive keeps every field.

Mounts made from the Drive carry its project and region.

### Regions are sent only when requested

The call's region beats the client's; `Region::Current` sends `VERCEL_REGION` or nothing, even over a client default; without either no region is sent ([[drives#Regions]]).

### Names are one path segment

Names and ids are percent-encoded as one segment (`/`, `%`, `?`, `#` included) with `teamId` and `projectId` in the query; empty, `.` and `..` names, out-of-range limits and a prefix with a non-name order fail before any request.

### List pages follow the cursor

`pages()` sends limit, cursor and the sort parameters on every page and stops at the last page; it can start at a cursor and stops at an empty page that still has one.

### Drive streams flatten pages

`list().drives()` sends nothing until polled, yields every Drive across pages in order, and ends with a failed page's error as its last item.

### Fork and delete scope by project and name

`fork` posts `{name}` to `/{source}/fork` with the project in the query and returns the new Drive's lineage; `delete` sends no body and returns whichever Drive had the name.

### API errors keep their status and code

`404`, `409` and `403` responses are returned at once as `Error::Api`, with the status, API code, message and JSON body, and the `is_not_found`/`is_conflict` predicates.

### Transient failures are retried twice

`500`, `503` and `429` succeed on the third attempt, the last error is returned after two retries, a `Retry-After` above 20 s is not retried, and connection failures become `Error::Http`.

### Malformed responses are decode errors

A non-JSON body, the wrong envelope, or a Drive missing required fields is `Error::Decode`, without retrying.

### Default credentials follow the OIDC token

The OIDC token is sent for the team and project its claims name, or both environment ids when set; `VERCEL_TOKEN` is used only without one; a request context sends its own token; missing pieces fail before any request ([[drives#Authentication]]).

The chain itself is specified in [[tests#vercel-core#Project Credentials]]; this covers what Drives sends.

### Futures are Send and 'static

Operation futures can be `tokio::spawn`ed after the client is dropped ([[api-design#Rust Idioms]]).

## vercel-cache

The Runtime Cache client against a scripted local cache service, plus unit tests of configuration and keys; behaviour follows [[runtime-cache]].

### Operations send the cache wire format

Set, get, delete and expire-tags hit the namespaced, hashed item path and `revalidate?tags=`, with the platform's headers and the SDK user agent on every request, and set's TTL (rounded up), tags, name and unescaped JSON body.

Expire-tags with no tags sends nothing.

### Only fresh entries are hits

A `200` marked `fresh` (in any case) is a hit, including a cached `null`; `stale`, `expired`, no state and `404` are misses, whatever the body.

### Failures are errors, not misses

A `503` is `Error::Status` for every operation, without the body and, by default, without a retry; an invalid or trailing JSON body, or one that does not decode as the requested type, is `Error::Json`.

### Retries are opt-in

Without a policy the first `503` is returned; with one, `503`s are retried until success for every operation, and a `400` is returned at once.

### Requests time out

`RUNTIME_CACHE_TIMEOUT` bounds a request to a stalled service, the builder's timeout wins over it, and the timeout error leaves the endpoint URL out.

### Invalid input fails before sending

Tags with commas (for set and expire-tags), set tags or a display name with CR/LF, and an unserializable value fail without sending anything.

### Invalid configuration names the variable

Missing or malformed endpoint, headers or timeout, and the disable switch, fail with an error that names the variable and never echoes a value.

### Keys hash like the other SDKs

The shared wire-key vectors (SHA-256 hex, namespace and separator) produce the same item path segment as vercel-go and the other SDKs.

### Futures are Send and 'static

Operation futures can be `tokio::spawn`ed after the client is dropped ([[api-design#Rust Idioms]]).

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

### Files upload in one replayable request by default

`put_file` sends one `PUT` with the file's exact `Content-Length`, and a retry resends the whole file; with `.multipart(true)` it reads the file into parts. A missing file is `Error::Body`.

### Streams upload in one request unless multipart

`put_stream` sends one chunked `PUT` that is not retried; with `.multipart(true)` chunks are regrouped into 8 MiB parts, only a failed part is retried, and an empty stream is an ordinary put.

### Downloads save to disk atomically

`save_to` writes the whole download to the target; a download that fails midway leaves an existing file intact and no temporary file behind.

### Saved downloads preserve destination permissions

On Unix, new downloads are owner-only and replacement keeps an existing regular file's permission bits, including restrictive or shared modes. Replacing a symlink leaves its referent intact and uses owner-only permissions.

### Partial downloads stay owner-only

On Unix, bytes written during a stalled download remain owner-only even when replacing a shared destination. Cancelling removes the partial file and preserves the original contents and permissions.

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

### Upload progress follows the body

In-memory, file and stream uploads report `{0, total}`, one event per 64 KiB frame, nothing at 100% before the response, then `{total, total}`; a retry counts again from the start, and a stream's total is `None` until it ends.

### Multipart progress sums its parts

Parallel parts, one retried after sending its whole body, report from `{0, total}` to a single final `{total, total}` without ever exceeding the total.

### Download URLs come from blob URLs

`download_url` adds `download=1` keeping other parameters, is idempotent, matches a result's `download_url`, and refuses pathnames, foreign hosts and invalid URLs; a download URL works as a `get` and `head` target.

### URL schemes are case-insensitive

`HTTPS://…` is a URL, not a pathname: `get` fetches the blob it names.

### Credentials never travel over plain HTTP

A private download from an `http://` blob URL, whether given by the caller (access inferred or explicit) or resolved by `head`, fails before any request carries the token.

### Cancelled saves leave no temporary file

A `save_to` dropped midway by an outer timeout removes its temporary file: nothing is left in the target directory.

### Upload source failures are not retried

A stream that fails mid-request yields `Error::Body` with the source's message, not a retryable transport error, and the request is not retried.

### Large chunks become parts without copying

A chunk larger than a part is cut into zero-copy parts (they point into the chunk's memory); only a part topped up from a smaller chunk is assembled by copying.

### Operation futures are Send and 'static

A `send()` future can be passed to `tokio::spawn` after the client that created it is dropped, as axum handlers and background tasks need.

### Reads configuration from the environment

A client built from `Context::from_env()` picks up the token, API URL, retry count, API version override and `x-content-length` switch from the process environment, and fails with a clear error when no token is set.

### OIDC tokens authenticate with BLOB_STORE_ID

With `BLOB_STORE_ID` and an OIDC token in the context, requests send the OIDC token, the store-id header and a request id for that store, and a pathname download builds the store's URL without a `head` lookup.

### Request contexts bring their OIDC token

With only `BLOB_STORE_ID`, the app's client fails with missing credentials before sending anything, and its copy for a request's context sends that request's `x-vercel-oidc-token`.

### Read-write tokens back up OIDC; explicit tokens win

Without an OIDC token the read-write token is used with its own store id, an explicit token beats the context's OIDC token, and a token without a store id sends no store-id header.

### Custom credential providers get the client's context

A provider of tokens without a store id returns the store with them, for the header and pathname URLs, and a provider is given the client's context, so a client from `with_context` gets the request's OIDC token.

### Reads configuration from the shared context

`BlobClient::new(&context)` takes the token and `VERCEL_BLOB_*` settings from the context's environment snapshot, and never from the process: with an empty snapshot the first request fails with missing credentials.

### Public store round trip

Against the live service: put (duplicate rejected, overwrite, random suffix), head by URL and pathname, get with ETag and `304`, copy, folders, paginated and folded list, then delete until head and get report not found.

### Private store requires the token

Against the live service: a private upload is readable with the store token and refused without it.

### OIDC round trip

Against the live service, with only a Vercel OIDC token and `BLOB_STORE_ID` in the context: a private put, head, pathname get, list and delete all authenticate with the OIDC token.

### Invalid token is rejected without retries

Against the live service: a token with the right store id but a wrong secret fails fast with the forbidden error and is not retried.

### Multipart upload round trip

Against the live service: an automatic two-part upload of incompressible data reads back byte for byte, and manual parts completed out of order assemble correctly.

### Literal pathnames round trip

Against the live service, unusual pathnames read back by pathname and by URL, with the service's exact URL and the original pathname.

Names: `a%20b.txt`, `a b.txt`, `back\slash.txt`, `q?x=1#frag.txt`, `plus+sign.txt`, `trailing.`, `space .txt`, non-ASCII names, and an empty body.

### Empty multipart uploads preserve put semantics

Against the live service: an empty body uploaded with `.multipart(true)` succeeds like an ordinary put, reads back empty and is deleted.

### Sync replaces edits that preserve file size

Two live private sync runs change `hello` to `jello` without changing the file size. The second run must succeed and store the new bytes; the probe cleans up the remote object and local directory before checking results.

### File and stream uploads round trip

Against the live service: a file and a stream, each in one request and in parts, read back byte for byte through `save_to`.

## Release notices

Guards that keep what users see on crates.io and docs.rs consistent with the release channel.

### Prerelease docs carry the experimental notice

While the shared workspace version is a prerelease, every README, crate-root doc and Cargo `description` says "experimental alpha"; on a stable version none of them may, so promotion must remove it ([[releases#Experimental Notice]]).

## vercel-sandbox

Wire-level tests of the Sandbox client against a scripted local Sandbox API; behaviour follows [[sandbox]].

### Get decodes the sandbox, its session and routes

`get` sends `teamId`, `projectId` and `resume=false` with a bearer token, the SDK user agent and no body, and decodes the sandbox, its session and routes; fields the sandbox leaves out come from its session.

Names are percent-encoded as one segment, and a missing sandbox is a `404` that keeps its code and message. A session in the reply that is not the sandbox's current one is not attached.

### Create sends the sandbox wire format

`create` posts every option under its wire name to `/v3/sandboxes` with `projectId` in the body and only `teamId` in the query, and polls a pending sandbox until it runs.

`Debug` of a request prints neither environment values nor Git passwords.

### Creation fails unless the sandbox runs

A new sandbox that reaches `failed` is `NotRunning` with that status; an unknown status, or a response without a sandbox, is `UnexpectedResponse`.

### Get or create recreates a sandbox with a lost snapshot

An existing sandbox is returned, resumed unless asked not to; `404` creates it; `410 snapshot_not_found` deletes it (a `404` there is fine) and creates it; invalid options fail before the delete ([[sandbox#Wire Protocol#Errors And Lifecycle]]).

### Forks never inherit mounts

`fork` posts to `/{source}/fork` with the project in the query and always sends `mounts`, empty unless set, with only the overrides that were given.

### Mounts are checked before sending

Relative, root, `..`, reserved, overlapping or repeated paths, a Drive mounted twice, more than four Drives, another project's Drive and mismatched regions fail as `InvalidInput` with no request; sibling paths sharing a prefix are fine.

### Regions are sent only when requested

The call's region beats the client's; `Region::Current` sends `VERCEL_REGION` or nothing; the client's default applies to create and fork but never to update.

### Listings follow the cursor

`list().sandboxes()` sends nothing until polled, scopes with `project`, repeats limit and sort on every page and stops at an empty page; a prefix defaults to name order and a tag to creation order, and other combinations are refused.

### Sessions are listed and fetched by id

`session(id)` percent-encodes the id and sends only `teamId`; `sessions()` filters by sandbox name and order; unknown stop reasons are kept; a reply about another session is refused.

### A stopped sandbox is resumed once

A sandbox operation whose session is gone resumes the sandbox and runs once more on the new session, which every clone then sees; a second failure is returned; a `Session` handle never resumes ([[sandbox#Rust Design#Lifecycle]]).

`session()` always asks the API with `resume=true` and returns the session in the reply. After a stop, the next operation resumes first instead of trying the ended session.

### Concurrent callers share one resume

Callers that need a resume at the same time send one `resume=true` request between them; when a resume fails, each waiting caller makes its own attempt in turn.

The scripted reply is held until the other callers have been refused, so the callers overlap however the test is scheduled.

### An abandoned resume is not handed on

When the caller making a resume is cancelled, its request is dropped: the next call sends a new `resume=true` request instead of taking the old one's result, which may describe a session that has since stopped.

### Stop keeps what the response leaves out

`stop` posts `{}` to the current session and records the stopped session, whose status becomes the sandbox's even when the reply has only the session.

A reply with the sandbox keeps the known routes and mounts; a reply about another session is refused.

### Update extends a running session first

A longer time limit extends the running session by the difference before the `PATCH`; `clear_network_id` sends `null` and `clear_mounts` `{}`; the sandbox-only reply keeps what is known from the session.

A status in the reply beats the remembered session's. The last of `network_id` and `clear_network_id` wins. A session that is ending does not block the save, other failures do; a stopped sandbox is not resumed.

### Network policies are checked as vercel-py checks them

Policies the API would refuse fail as `InvalidInput` before sending.

That covers an empty transform list, a match with no dimension, a response status outside 200 to 599, a body with 204, 205 or 304, a proxy-managed header (`connection`, `content-length`, `keep-alive`, `proxy-connection`, `trailer`, `transfer-encoding`, `upgrade`), a body with an empty content type, a `content-type` header beside a body, and a forward URL that is not `https` or has credentials, a query or a fragment.

### Network policies serialize to the wire shape

Allow-all and deny-all are `{mode}`; a custom policy has no `mode`, only `allow` (a domain map of rules with `match`, `transform`, `forwardURL` or `response`) and `subnets` when set. `Debug` hides injected header values.

Header names are lowercased, and one set again in another case replaces the earlier value.

### Network policies read back in every reported shape

The redacted shape (`allowedDomains`, rule summaries, CIDR lists) and the authored one echoed back both decode, with vercel-py's alternative spellings; rule domains join the allowed ones.

A `null` spelling falls back to the other, unknown dimensions are `Unknown` and repeats merge; the legacy `default-allow` and `default-deny` read as `AllowAll` and `DenyAll`; other unknown modes and malformed policies are `NetworkPolicyInfo::Unknown`.

### Network policies are sent and read back

Create, fork, get-or-create and update send `networkPolicy`; a sandbox without its own policy reports its session's; an invalid policy sends nothing from any builder.

A policy in a response that this version cannot read is `NetworkPolicyInfo::Unknown`, and the rest of the response still decodes.

### Update applies a network policy to the live session first

The live POST comes after the extension and before the `PATCH`, and its session is kept; stopping, stopped, failed and aborted sessions are skipped.

A handle from `list()` has no session attached, so the sandbox's status decides whether its current session gets the post. If the post fails, nothing is saved and the sandbox isn't resumed, even when the failure is a `410` ([[sandbox#Rust Design#Network Policy]]).

### Update applies a network policy to a session the save missed

After the `PATCH`, the policy is posted to the reply's current session if the first post didn't reach it and it hasn't ended, e.g. the handle wrongly thought it stopped.

Also covered: a session started before the `PATCH` gets the policy; a stopped one gets no post; a `410` on this post still succeeds; any other failure is returned even though the change was saved.

### A session's network policy changes only that session

`Session::update_network_policy` posts the policy to `…/network-policy`, records the returned session and leaves the sandbox's saved policy alone; an invalid policy or a reply about another session fails.

### Delete keeps orphan snapshots unless asked

`delete` sends no body and `deleteOrphanSnapshots=true` only when asked; the reply replaces what the handle knew, so the session and routes are gone.

### Session-gone errors are told from other failures

Any `410` except `sandbox_stream_closed`, and the codes `sandbox_stopped`, `sandbox_stopping` and `sandbox_snapshotting` on any status, are `is_session_gone`; errors keep their status, code and message.

### Transient sandbox failures are retried twice

`500`, `503` and `429` succeed on the third attempt, mutations included; a `Retry-After` above 20 s and a malformed success are not retried.

### Sandbox futures are Send and 'static

Client, sandbox and session futures can be `tokio::spawn`ed after their handles are dropped ([[api-design#Rust Idioms]]).

### Command stream frames are cut at any byte boundary

A run stream decodes to the same items whether it arrives whole, split in two at every byte offset, or one byte at a time; output is kept byte for byte, non-UTF-8 included ([[sandbox#Wire Protocol#Commands]]).

### Command stream truncation is told from malformed data

A stream cut anywhere but between items is `Truncated`; non-arrays, wrong pairs, non-byte output, invalid UTF-8, reserved or stray CBOR bytes and incomplete error records are `UnexpectedResponse`; deep nesting and huge items are refused.

### Command stream output is sized from its headers

A partly received output item waits for the length its headers declare before it is parsed again, so a large item is not re-parsed per chunk; other items are retried as bytes arrive.

### Command stream items of other types and encodings are read

Error records keep their code and message; indefinite lengths, tags, negative types and floats decode; unknown types are reported as such; command records need their required fields.

### Output collects exact bytes over one streamed request

`output()` sends one `POST …/cmd?wait=true&logs=true` with the CBOR accept type, `connection: close` and every option under its wire name, and returns the exit status and exact output. A `sudo` command is sent under `setpriv --pdeathsig KILL --`.

`status()` and `Session::command` do the same; other content types are refused.

### Run streams must be in order

Output before the first record, an unknown item type, a last record for another command, no record at all, or a last record without an exit code is `UnexpectedResponse`, after one request.

### An interrupted run reports its cause

`Error::Interrupted` passes `code()`, `status()` and `is_timeout()` through to its cause, but never counts as a gone session, so it never resumes a sandbox.

### A run ends at its final record

Once the record with the exit code arrives the stream is not read further, so a cut connection, late output, a third record, an in-band error or a partial item after it does not fail the run.

### A started command is never posted again

A run stream that breaks after its first record (cut, ended, truncated or `sandbox_stream_closed`) is never posted again: `output()` reads the rest from the logs, then waits; `status()` only waits.

The logs' replay of what the stream delivered is dropped, and the output cap counts the logs' bytes too. A follow-up that fails is `Interrupted` with the command and session ids and the cause's code and status.

An in-band `sandbox_stopped` is a `Stream` error that does not resume; failures before the first record are returned as is.

### Commands resume a stopped sandbox before they start

A `410 sandbox_stopped` answering a run, spawn or listing on a `Sandbox` resumes it and sends the request once more to the new session; a `Session` returns the error ([[sandbox#Rust Design#Lifecycle]]).

### Spawn starts a command at most once

`spawn()` posts the detached body without `wait` or `logs` and decodes the command; `kill_after` is rounded up to whole milliseconds, at least one; a `500` or a response cut short after `200` is not retried, a `429` is.

### A child waits, signals and keeps its exit code

`try_wait` sends `wait=false`, `wait` long-polls `wait=true`, `signal` and `kill` post Linux signal numbers; once the exit is known nothing more is sent.

Killing an exited command succeeds only if a lookup confirms the exit; a reply about another command is refused.

### A stale response never clears an exit code

A signal response sent while the command still ran, arriving after a concurrent wait recorded the exit, leaves the exit code in place.

### Waiting retries broken reads

`wait` retries `502`, a cut body, `410 sandbox_stream_closed` and `429` up to the client's two retries, gives up after three `504`s, and returns a `404` at once.

### Waits and logs outlast silence cuts

A wait and a logs body each held open past `SILENCE_CUT` and then broken are sent again even with `RetryPolicy::none()`, so a silent command is followed however many cuts it sees.

Quicker breaks still count, as above, and so does an error response, however late: a `504` after the same wait fails at once.

### Commands are listed and reattached

`children()` sends `GET …/cmd` and returns a `Child` per command, a `sudo` command's info without its `setpriv` wrapper except in its `Debug` output; `child(id)` percent-encodes the id and sends `wait=false`; `Session` does the same without resuming.

### Output readers split one logs stream

`child.stdout` and `child.stderr` read one `GET …/cmd/{id}/logs`, sent by the first read with the CBOR accept type and `connection: close`. Each gets its own bytes exactly, by `read_line`, `read_to_end`, short reads, `chunk()` and `into_stream()`.

Command records and empty items are skipped, and a `Child` found by id reads from the first byte ([[sandbox#Rust Design#Process API#Output readers]]).

### A null or dropped output stream is discarded

`Stdio::null()` leaves the `Child` field `None`; with nothing piped or nothing read the logs are never requested; dropping one reader leaves the other readable.

### Logs reconnect by byte offsets

A logs body that is cut, truncated mid-item or reports `sandbox_stream_closed` is requested again and the replayed bytes are dropped per pipe, however they are chunked, so every byte is read once.

A `502` or `410 sandbox_stream_closed` on opening is retried.

### A failed logs stream fails both readers

After two reconnects without new output the failure is final: the reader that hits it gets the queued bytes and then the error, recoverable from the `io::Error`; the other, and later reads, get `Truncated`, and an `OutputStream` then ends.

In-band `sandbox_stopped`, `410 sandbox_stopped`, `404`, another content type and malformed items are returned after one request.

### An idle reader does not strand the other

With stdout polled last and then left alone while its task goes on, output arriving for stderr still wakes the task reading stderr; the stream is polled with a waker for both readers.

### Wait with output drains both streams

`wait_with_output` reads both pipes over one logs request, then sends the waiting `GET`, returning exact output and the exit status; a pipe taken beforehand is empty in the result and still readable by its owner.

### Command futures are Send and 'static

`output`, `status`, `spawn`, `child`, `children`, `try_wait`, `signal`, `kill`, `wait`, `wait_with_output` and a reader's `chunk` futures can be spawned after their handles are dropped; `Child`, `ChildStdin` and the readers are `Send + Sync` ([[api-design#Rust Idioms]]).

### Stdin writes carry the confirmed offset

`attachStdin` is sent only for piped stdin. A probe precedes the first write; each sends base64 data at the confirmed offset, at most 512 KiB per request.

With no count in the reply the offset advances by what was sent. `shutdown` sends one close, and a later write is a broken pipe.

### Stdin resends a write while that is safe

A `429`, a `502` and `504`s reporting progress resend the identical body, past the retry limit while progress continues; two `504`s without progress fail the write, after which writes are refused but `shutdown` probes and closes.

Progress is resent even with retries off, and stalled `504`s count only in a row.

### A command that stops reading breaks the pipe

A `404`, `command_stdin_unavailable` or `sandbox_stopped` is `ErrorKind::BrokenPipe` carrying the response, and nothing more is sent; a `404` after a close whose response was lost is success; a `4xx` rejected before applying leaves stdin usable.

### Waiting closes stdin left open

`wait` and `wait_with_output` close stdin still in the `Child` or dropped unclosed, before the waiting GET or the logs read; held, already closed, killed and unwritten reattached stdin is left alone.

### Stdin of a command found by id may not exist

On a reattached command, `command_stdin_unavailable` from the first probe is that API error, not a broken pipe, and `shutdown` finds nothing to close.

### A cancelled write still completes

A write future dropped mid-request leaves the request with the `ChildStdin`, and the next write finishes it before sending its own; a `ChildStdin` dropped mid-request leaves the offset unknown, and `wait`'s close probes for it.

An abandoned write's failure is returned by the next call.

### Archives are ustar with PAX names

The archive encoder writes ustar headers (mode, uid and gid 0, mtime 0, checksum) with 512-byte padding and two zero blocks, and a PAX `path` record that counts its own length for a long or non-ASCII name.

A directory entry is typeflag `5`, named with a trailing slash.

### A large chunk is compressed a piece at a time

A single 1 MiB chunk of file data is compressed one 64 KiB piece per poll, so output starts before most of it is read and no poll compresses it all.

### Archive entries must match their size

A file whose data is shorter or longer than its declared size fails the archive with an `Error::Io` naming the declared size instead of producing a corrupt one, and the archive ends there.

### Files are read as raw bytes

`read` posts `{path}` to `fs/read` and returns the body byte for byte; `open` streams it through `AsyncRead`, and `with_current_dir` sends `cwd`, a relative one resolved against the session's. Non-UTF-8 text is `InvalidUtf8`.

### Missing files are not found

`file_not_found` on a `400` and `ENOENT` on a `5xx` are `is_not_found()`; another `400` code is not.

### Directories are made with one request

`create_dir` and `create_dir_all` post `fs/mkdir` with `recursive` false and true, and `cwd` from `with_current_dir`.

### A failed create_dir is not retried

A `5xx` from a non-recursive `create_dir` is returned at once, since a retry would find the directory it made; `create_dir_all` is retried as usual.

### Writes send one gzip tar archive

`write` posts a gzip tar with `content-type: application/gzip` and `x-cwd: /`, named relative to `/` after resolving against the session `cwd`; `write_files` puts several files with their modes in one archive.

No files sends nothing, and a bad mode or a path resolving to `/` fails before sending.

### A reader is written with its declared size

`write_from` streams an `AsyncRead` as one archive entry; a reader shorter or longer than the declared length fails with `Error::Io` saying how many bytes it yielded against the declared length.

### A failed write returns the API error

An error response to `write_from` or `write` is returned with its code.

### Uploads and downloads stream local files

`upload` sends a local file with its Unix permission bits and returns its size; `download` writes the file locally, leaves the destination alone when the remote is missing, and a missing local file is `Error::Io`.

### File calls resume a stopped sandbox

A write that finds the session gone resumes the sandbox and sends the archive again to the new session, with relative paths resolved against the new session's `cwd`.

### Stalled transfers time out

A read or write whose response does not arrive within the client's timeout fails promptly with `Error::Timeout`.

### Command-backed file calls run one command each

Each command-backed `Fs` call runs one command under `LC_ALL=C`, with `--` before its paths and a `with_current_dir` directory as `cwd`.

Output is read as metadata, a listing read with `next_entry` in output order, or a size; empty paths are refused unsent; the futures are `Send + 'static`.

### Command-backed file calls resolve cwd per attempt

A command sent before a resume carries the fallback `cwd` when the session's is unknown; the retry after the resume, whose session reports one, sends none, so relative paths follow the new session as reads do.

### File failures are told apart as std reports them

A failed command is `Error::Fs` carrying its stderr and the `io::ErrorKind` that stderr names; a native `file_error` gets a kind from its message too ([[sandbox#Rust Design#File API]]).

A missing path is `is_not_found`; `DirectoryNotEmpty` and `NotADirectory` are told apart; empty stderr is `Other` with the exit status as the message; `try_exists` is `false` only for a missing path, and a session that is not found is an error.

### File futures are Send and static

`Fs`, `File` and `WriteFiles` are `Send + Sync + 'static`, and every file future runs on `tokio::spawn` after its handle and arguments are dropped.

### User commands run through the helper

A `User`'s command is sent as `python3 -I -S -c <run.py> run <user> <cwd> <program> <args…>` with `sudo: true`: its directory goes in the arguments, not `cwd`, and the account variables it sets are renamed so `sudo` keeps them.

`sudo(true)` sends a plain `sudo` command under `setpriv`, and exit 2 is the program's status. Bad names are refused unsent, and listed commands unwrap to the program and its absolute `cwd`.

### Users are looked up once per session

A `User`'s first call in a session runs `getent passwd` first, unprivileged, and later calls skip it until a resume brings a new session, where it runs again.

`home_dir()` returns the home found, sending nothing more. A missing account is `NoSuchUser` from `output()`, `spawn()`, reads, writes and `home_dir()`, each sending only the lookup.

### Users are created with useradd

`create_user` runs `useradd --create-home --user-group --shell /bin/bash -- <name>` with `sudo` under `LC_ALL=C`; another failure is `Error::Fs` with `useradd`'s message.

Exit 9 is `UserExists` only if `getent` then finds the account; for a group of that name it is `Error::Fs`.

### User file calls run as the user

Reads run `cat`, directories `mkdir` and other calls their usual command, all through the helper and with a `with_current_dir` directory as its `cwd`; a missing file is `is_not_found`.

A write's archive leads with its staging directory at mode `0o700`.

Writes upload the archive to a new `/tmp/vercel-upload-…` directory, then run the helper's `place` with the destinations, resolved against the home and normalised, in the same session; `/` is refused before sending; a refused destination is `PermissionDenied`. `open` spawns `cat`, streams its output, and fails there for a missing file.

### A user's staged upload is removed if never placed

When the upload fails, or the `place` request fails before the helper runs, the next request is `sudo rm -rf -- <staging>` for the directory the archive named.

## vercel-flags-core

Engine parity with `@vercel/flags-core`: expected values are those its own tests state ([[flags#Evaluation Engine]]). The client and its driver run against a scripted local Flags API ([[flags#Client]]).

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

### The driver loads the datafile with the SDK key

A spawned driver fetches `/v1/datafile` once with the bearer SDK key (taken from a connection string), the user agent, `X-Vercel-Env` and the source-project header.

Later reads do no I/O, and `shutdown()` ends the driver while flags keep their definitions.

### A request's OIDC token authenticates the driver

With no token outside requests, as on Vercel, `ready()` reports missing credentials and reads serve defaults; a read given a request's context with an OIDC token makes the driver fetch with it.

### A token provider supplies the credential

A `token_provider` set on the builder authenticates the driver's requests with the tokens it supplies, in place of the `FLAGS` SDK key.

### Version headers refresh the definitions

A request naming the cached config version is served without a fetch, and the driver then stops polling; an older one does not move definitions back.

A request expecting a newer version is served the held definitions while the driver fetches, if they were current within the stale-while-revalidate window, and otherwise waits for the fetch.

### The driver polls without version headers

With no version headers, the driver refetches on its poll interval and later reads see the new definitions.

### Failed fetches serve defaults or the last definitions

`503` is retried and `401` is not. A refused refresh keeps serving the definitions already loaded; with none, `ready()` returns `Unavailable` with the status and reads serve the default with `EvaluationError::Unavailable`.

### Without a driver flags serve defaults

A dropped driver is noticed at once and an unpolled one after the client's timeout: reads serve defaults, `ready()` is `DriverNotRunning`, `shutdown()` returns and nothing is requested. A provided datafile is served regardless.

### Client futures are Send and 'static

`evaluate`, `snapshot` and `ready` futures can be `tokio::spawn`ed after the client is dropped ([[api-design#Rust Idioms]]).

### Usage is aggregated into ingest events

Evaluations are counted per flag, variant, reason, revision and minute, and config reads once per request id, with the wire field names of `/v1/ingest`; only a batch's first event asks for the driver to be woken, and taking a batch empties it.

### The driver reports config reads and evaluations

`flush()` posts one `/v1/ingest` request with the SDK key, the flush reason, `X-Vercel-Env` and the deployment's OIDC token: one config read per request id with the request's and process's details, and evaluation counts per flag.

Evaluations outside a request are counted but not billed; an empty batch sends nothing; `shutdown()` sends what is pending with reason `shutdown`.

### Usage is flushed on a schedule

A batch is sent five seconds after its last event (`idle_timeout`), a later event moving the deadline, and a minute after its first however busy (`max_timeout`).

### Reporting never affects evaluations

A refused usage report is dropped, not sent again, and flags keep evaluating; with evaluation metrics off only config reads are sent; without a driver `flush()` returns.
