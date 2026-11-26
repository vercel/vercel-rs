# Blob

Vercel Blob object storage. Vercel's other Blob SDKs are the behavioural reference for endpoints, headers, retries and error mapping; the interface is Rust-native ([[api-design]]).

Where they disagree, `@vercel/blob` (TypeScript) wins: it is the canonical SDK and the most current. Behaviour is confirmed against the live service by [[blob#Live Testing]].

## Authentication

Blob requests use a Vercel OIDC token with the store id from `BLOB_STORE_ID`, or a read-write token, as `@vercel/blob` and vercel-py do.

Before every request attempt the client asks its `BlobCredentialsProvider` for `BlobCredentials` (a token and the store it is for), passing the client's context. This mirrors vercel-py's credentials factory, as a trait.

- `DefaultCredentials`, used unless the builder sets others, reads the context each time:
  1. when `BLOB_STORE_ID` (`store_<id>` or `<id>`) is in the context's environment, the context's OIDC token ([[architecture#Crates#vercel-core#Context#OIDC Token Chain]]) for that store, falling back to `BLOB_READ_WRITE_TOKEN` / `VERCEL_BLOB_READ_WRITE_TOKEN` when there is none;
  2. else the read-write token.

  With neither, the request fails with a missing-credentials error that lists them, before anything is sent. As in the other SDKs, missing credentials are found at the first request, not at build.
- `builder.token(t)` gives fixed read-write credentials (`BlobCredentials::read_write`), and `token_provider(p)` a `TokenProvider` of read-write tokens. `credentials(p)` takes any provider: `BlobCredentials` itself, `credentials::from_fn(|ctx| async { .. })`, or a type of the app's own. A provider of tokens that include no store id, such as OIDC tokens, returns `BlobCredentials::new(token, store_id)`.
- A read-write token has the form `vercel_blob_rw_<storeId>_...`; its store id (4th `_`-separated part) builds direct blob URLs, request ids and the store-id header. With OIDC the store id is `BLOB_STORE_ID`'s, because the OIDC token does not include one. A store id that is not a valid host label (ASCII alphanumerics and `-`) is ignored in a token and rejected in `BLOB_STORE_ID` and `BlobCredentials::new`.
- Inside a request, `client.with_context(&ctx.with_headers(&headers))` is the client's copy for that request: the provider gets that context, so OIDC lookups see its `x-vercel-oidc-token`, and settings and the pool stay shared. A client that uses only read-write tokens never needs one.
- Client tokens (`handleUpload`) need a read-write token in the other SDKs; they are not implemented here.

Credentials are resolved where they are used, as late as possible: API calls per attempt; `get` only to read the store id (reused if no network call follows) and again for a private download, never for a public URL. A rotated credential is therefore never sent after a `head` lookup that already saw a newer one.

## Client Configuration

Options left unset on [[crates/vercel-blob/src/client.rs#BlobClientBuilder]] fall back to the environment, then to the defaults the other SDKs use. Settings are read from the context's environment snapshot once, at build time; the default credentials are read from it before every attempt ([[blob#Authentication]]).

The environment is the one of the client's required [[architecture#Crates#vercel-core#Context]] (`BlobClient::new(&ctx)` or `BlobClient::builder(&ctx)`), shared with the app's other SDK clients. The async client uses the context's connection pool; the blocking one takes a [[architecture#Crates#vercel-core#Blocking Context]] instead (`blocking::BlobClient::new(&ctx)`), and uses its runtime and pool.

| Setting | Builder | Environment | Default |
|---|---|---|---|
| credentials | `token`, `token_provider`, `credentials` | `BLOB_STORE_ID` with the context's OIDC token, else `BLOB_READ_WRITE_TOKEN`, `VERCEL_BLOB_READ_WRITE_TOKEN` | error at the first request |
| API URL | `api_url` | `VERCEL_BLOB_API_URL`, `NEXT_PUBLIC_VERCEL_BLOB_API_URL` | `https://vercel.com/api/blob` |
| retries | `retry` | `VERCEL_BLOB_RETRIES` | 10 |
| timeout | `timeout` (and per operation) | — | 30 s per request (inactivity for streamed transfers) |
| API version | — | `VERCEL_BLOB_API_VERSION_OVERRIDE` (or `NEXT_PUBLIC_`) | `12` |

Empty values count as unset, except `VERCEL_BLOB_PROXY_THROUGH_ALTERNATIVE_API`, which is forwarded whenever present. The 30 s timeout is applied per request, so it also governs injected pools ([[api-design#Connection Pools And Timeouts]]).

The API URL is parsed once: a trailing `/` is dropped from its path, operation suffixes (`/delete`, `/mpu`) extend the path, and a configured query (e.g. a proxy's `?tenant=`) is kept on every request.

### Timeouts

Timeouts apply per HTTP request and per attempt, not to a whole operation. Bodyless requests are bounded in total; uploads, JSON-body requests and downloads are bounded by inactivity.

- Retries reset the timer for each attempt; backoff and later attempts are additional. Bodyless requests are `head`, `list`, `create_folder`, `copy` and multipart creation. `delete` and multipart completion carry JSON bodies, so they use inactivity timing.
- Uploads in one request (`put`, `put_file`, `put_stream`) and each multipart part or completion: [[crates/vercel-blob/src/idle.rs#watch]] fails with `Error::Timeout` once no body frame has been handed to the connection, and no response has arrived, for the timeout (retryable for replayable bodies, like reqwest timeouts). Bodies go out in frames of at most 64 KiB, even in-memory ones, so progress follows the network: eight parallel 8 MiB parts on a slow link no longer fail every attempt.
- The service stores a body before answering, silently and in time proportional to its size (measured live: ~1.1 s after 24 MiB, 3.3 s after 96 MiB, 6 s after 192 MiB). So once the whole body is sent, the wait for the response may take the timeout plus 1 s per 8 MiB sent (a 4x margin). The response arriving ends the allowance; a small body against a server that never answers still fails after about the timeout. While an allowance is active, the watcher rechecks at least once per timeout, so a delayed response that ends the allowance shortens the active timer without a lock or notifier.
- hyper stops polling a known-length body once its `Content-Length` is written, so `StreamBody` holds the final frame until the source confirms its end; only then does the body count as sent. A source that grew fails as `Error::Body` instead of being cut short.
- Single-request stream uploads time out when the source produces no frame. Multipart sources (`put_stream`/`put_reader` with `.multipart(true)`) are read between part requests and are watched separately. A blocking reader stuck in `read` cannot be interrupted; the upload fails and the read finishes in the background.
- Multipart creation, every part and completion each have their own timer; there is no shared upload deadline.
- Downloads: the wait for the response headers, then each wait for the next body chunk (`BodyStream`, `bytes`, `chunk`, `save_to`), is bounded. The timer runs only while waiting on the network, so a slow consumer never trips it. Measured live, headers arrive within 0.3 s regardless of size and chunk gaps stay under 0.2 s, even for a 192 MiB cold download taking 37 s.
- Each request has its own timeout: a get by pathname whose token lacks a store id, and a copy from a pathname, bound the preliminary `head` and later request separately.
- Builder and setter docs link to one timeout-scope explanation instead of renaming the existing setters. A longer value tolerates longer stalls; it is not a transfer budget.
- This follows the other SDKs: vercel-py uses per-request httpx timeouts, while `@vercel/blob` exposes cancellation through `abortSignal`. Whole-operation deadlines are caller-side: wrap a future in `tokio::time::timeout`. Local cancellation does not prove the service did not complete the request.

## API Endpoint

Requests go to `https://vercel.com/api/blob`, overridable with `VERCEL_BLOB_API_URL` (or `NEXT_PUBLIC_VERCEL_BLOB_API_URL`).

| Operation | Request |
|---|---|
| put | `PUT ?pathname=<path>` with body |
| head | `GET ?url=<url or path>` |
| list | `GET ?limit=&prefix=&cursor=&mode=` |
| delete | `POST /delete` with `{"urls": [...]}` |
| copy | `PUT ?pathname=<dst>&fromUrl=<src>` |
| create folder | `PUT ?pathname=<path>/` |
| multipart | `POST /mpu?pathname=<path>` with `x-mpu-action: create / upload / complete` |

`get` fetches the blob URL directly (`https://<storeId>.<access>.blob.vercel-storage.com/<path>`); private blobs send the bearer token.

- Targets are [[crates/vercel-blob/src/blob_ref.rs#BlobRef]]s: URLs, pathnames or previous results. A pathname without a store id in the token is first resolved to its URL with `head` (within the operation's timeout); `copy` resolves a source pathname the same way.
- Pathnames are literal: a URL is built by escaping each `/`-separated segment like `encodeURIComponent`, as the service does, so `a%20b.txt` and `a\b.txt` address themselves and our URLs equal the service's byte for byte (verified live). `.` and `..` segments are rejected, since URL parsers normalise them away.
- The reverse holds too: `GetBlob::pathname` is the URL path percent-decoded, matching `PutBlob`/`HeadBlob` however the blob was targeted.
- Access is inferred from a URL's host (`<store>.private.blob…` sends the token), `Public` for pathnames, and an explicit `access` wins.
- A URL argument, and a URL resolved by `head` for a pathname, must point at `*.blob.vercel-storage.com` (as in `@vercel/blob` for arguments), so the token is never sent elsewhere, and a private download must be `https`: an `http://` blob URL, given or resolved by `head`, is refused before the token is attached.
- `use_cache(false)` adds `cache=0` for private blobs only: the CDN rejects it on public stores with `400`, as found in live testing (vercel-py sends it anyway). The CDN also caches misses, so a read right after uploading a previously requested pathname needs it.
- `if_none_match` turns a match into a `304` result with an empty body; `404` is the not-found error.
- The body is streamed (`bytes`, `chunk`, or a `Stream`), and downloads are not retried, matching the other SDKs.
- With `compression` (default) requests advertise `gzip, deflate, br` like the other SDKs and bodies are decoded transparently; the CDN brotli-encodes compressible blobs. Decoded responses have no `Content-Length`, so `GetBlob::size` is `None`; `HeadBlob::size` is the stored size.
- Timestamp metadata stays `SystemTime`: RFC 3339 parsing uses `time`, with the existing `T`/`t`/space separators, fractional truncation to nanoseconds, offsets and leap-second carry preserved. `Last-Modified` accepts IMF-fixdate, RFC850 and asctime via `httpdate`, with the existing RFC 3339 fallback.
- Successful API responses must be JSON (`application/json` or `+json`) and are buffered up to 8 MiB; error bodies are read up to 64 KiB.

### Defaults

Uploads default to public access, no random suffix and no overwrite; the `x-add-random-suffix`, `x-allow-overwrite` and `x-vercel-blob-access` headers are always sent.

`create_folder` appends a trailing `/` and sends the access (default public, as in `@vercel/blob` 2.8, whose `createFolder` takes `access`), suffix and overwrite headers; a private store refuses public folders (verified live), so `.access(Access::Private)` is needed there. `delete` posts `{"urls": [...]}` and ignores the response body. `list` follows `cursor` only while `hasMore` is true.

Pathnames are validated before every write: non-empty, at most 950 characters, no `//` (as the other SDKs), plus no `.`/`..` segments and no control characters.

- The service accepts both, but they are traps (verified live). It resolves dot segments when reading *and* when targeting, so a `head` or `delete` of `dir/../file.txt` acts on `file.txt`: deleting such a blob's URL deleted a different blob.
- Control characters (C0, DEL, C1) are stored, but the CDN answers `400 Not a valid path`, so the blob can never be downloaded. Format characters (zero-width, BOM, bidi) read back fine and are allowed.
- [[crates/vercel-blob/src/blob_ref.rs#BlobRef]] targets also refuse dot segments, in pathnames and in raw URL strings, before URL parsing could rewrite them. The check reads the string as the URL standard does: `%2e` forms count as dots, `\` separates like `/` (even right after the host), tabs and newlines are dropped (`.\n.` is `..`), and outer controls and spaces are trimmed. A property test over every short combination asserts that no accepted URL loses a segment in `Url::parse`.

## Request Headers

Every API request carries versioning and tracing headers so the service can deduplicate and debug retries.

- `x-api-version: 12` (override: `VERCEL_BLOB_API_VERSION_OVERRIDE`), as `@vercel/blob` sends; vercel-py still sends 11. Version 12 adds `etag` to put, copy, head and list results.
- `x-vercel-blob-store-id: <storeId>`, as `@vercel/blob` sends, for read-write and OIDC tokens alike; never sent empty, for a token without a store id.
- `x-api-blob-request-id: <storeId>:<unix ms>:<8 hex>`, fixed for one logical call, and `x-api-blob-request-attempt: <n>` counting from 0.
- `authorization: Bearer <token>` and `user-agent: vercel-rs-blob/<version>`.
- Put options: `x-content-type`, `x-add-random-suffix`, `x-allow-overwrite`, `x-cache-control-max-age`, `x-vercel-blob-access`.
- Optional `x-proxy-through-alternative-api` from env, and `x-content-length` for non-empty bodies when `VERCEL_BLOB_USE_X_CONTENT_LENGTH=1`.

## Retries

Blob retries more aggressively than the generic API client: 10 retries by default (`VERCEL_BLOB_RETRIES`).

Retried on transport errors and on error codes `unknown_error`, `service_unavailable` and `internal_server_error`, with exponential backoff (100 ms base, 2 s cap).

A response without a code counts as `unknown_error`, so it is retried; unrecognised codes and `rate_limited` are not. The classifier is [[crates/vercel-blob/src/error.rs#Error#retry_decision]]; each attempt resends the retained body.

## Multipart Uploads

Large bodies can upload in parts, each retried on its own: `.multipart(true)` on `put`, `put_file` or `put_stream` sends 8 MiB parts with at most 8 in flight, as `@vercel/blob` does on servers.

Multipart is always opt-in, as in `@vercel/blob`; vercel-py's `upload_file` switches at 5 MiB, ours does not ([[api-design#Deviation Log]]). `create_multipart_upload` returns a cloneable `MultipartUpload` handle (`upload_part`, `complete`) to drive parts yourself; parts may complete in any order.

- One engine serves every source ([[crates/vercel-blob/src/upload.rs#upload_parts]]): in-memory bodies as zero-copy slices, files and streams regrouped into 8 MiB parts. The next part is read only when a slot frees, so memory stays near (8 + 1) × 8 MiB whatever the size.

- Protocol: `POST /mpu?pathname=` with the put headers on every call plus `x-mpu-action` `create` → `{uploadId, key}`; `upload` with `x-mpu-key` (URI-encoded), `x-mpu-upload-id`, `x-mpu-part-number` → `{etag}`; `complete` with a JSON list of `{partNumber, etag}` sorted by number → the put result.
- Parts are 1..=10000, at least 5 MiB except the last; bodies of known size (in memory, files) over the limit are refused before anything is sent; slices are zero-copy `Bytes`. Empty parts are refused locally (the service answers `Missing x-content-length header`), and `.multipart(true)` with an empty body sends an ordinary put, so the mode never changes what is accepted (`@vercel/blob` rejects empty multipart bodies instead).
- Lifecycle: nothing exists until `complete` succeeds. The service has no abort action (only create, upload, complete), so an abandoned or cancelled upload creates no blob and its parts cannot be listed or removed. `resume_multipart_upload(pathname, upload_id, key)` rebuilds the handle from persisted ids. Callers must also persist and reapply creation options (access, content type, random suffix, overwrite and cache max age) plus returned parts, because options are resent with parts and completion.
- Concurrency follows [[runtime#Runtime Compatibility Rules]]: `futures-util::try_buffer_unordered` polls the source and in-flight parts together in the caller's task (no spawning); the first source or part failure cancels the rest and abandons the upload. The 10,000-part limit remains checked before starting an excess part.

## File And Stream Uploads

`put_file` and `put_stream` upload bodies that are not in memory, streamed rather than buffered, as one request unless multipart is requested.

| Source | Default request | Retries |
|---|---|---|
| `put(bytes)` | one `PUT` | yes, resent from memory |
| `put_file(path)` | one `PUT` streamed from disk, exact `Content-Length` | yes, each attempt reopens the file; a file that changed size is `Error::Body`, not retried |
| `put_stream(stream)` | one chunked `PUT` (no length) | no: a stream cannot be replayed |
| any, `.multipart(true)` | create, parts, complete | per part, from its buffered bytes |

- Chunked uploads without a length are accepted by the service (verified live, 9 MiB).
- Streams take any `Stream<Item = Result<impl Into<Bytes>, impl Into<BoxError>>> + Send`, e.g. an axum body's `into_data_stream()`; the blocking API takes any `io::Read` (`put_reader`).
- A failure reading the source is `Error::Body` and is not retried; for multipart it abandons the upload. In a single request reqwest would wrap the body error into a retryable transport error, so `StreamBody` hands the original error to the request through a oneshot and reqwest sees only a marker.
- File chunks come from `tokio-util::io::ReaderStream` with a 1 MiB read capacity, avoiding a separate scratch-to-chunk copy; reader failures still map to non-retryable `Error::Body`.
- Memory: chunks larger than a part are cut into parts without copying; only bytes topping up a partly filled part are copied. A zero-copy part keeps its source chunk's allocation alive until uploaded, so the bound is the in-flight parts plus the caller's current chunk.
- `GetBlob::save_to(path)` streams to an exclusively owned `tempfile` beside the target (`<name>.<random>.part`, with `<name>` cut to its first 100 bytes so the temporary name fits a 255-byte limit wherever the target does), syncs the file and atomically persists it over the target. A `304` (from `if_none_match`) has no body: the target is left untouched and `0` returned. On Windows, tempfile's rename uses plain Win32 paths, so whole paths stay within 260 characters (`MAX_PATH`). Concurrent saves never share a file: the last complete one wins. `TempPath` cleans only the owned file on failure or cancellation, leaving an existing target intact.
- Creation and persistence are synchronous so neither can outlive a cancelled future; writes and syncing remain asynchronous. The file closes before its cleanup guard drops, including on Windows. On Unix, partial downloads and new destinations are owner-only (`0600`, further restricted by umask). After writing finishes, an existing regular destination's read/write/execute permission bits are copied through the temporary file's open handle before syncing and replacement; symlinks are replaced without following them. Blocking in-memory test doubles share these rules without requiring a runtime. File system failures are `Error::Io`.

## Upload Progress

`put`, `put_file` and `put_stream` (and the blocking `put_reader`) take `.on_progress(f)`, reporting [[crates/vercel-blob/src/progress.rs#UploadProgress]] as `@vercel/blob` and vercel-py do.

- Events: `{0, total}` at the start, one per 64 KiB frame handed to the connection (the same frames as [[blob#Client Configuration#Timeouts]]), and `{total, total}` once the service has stored the blob. Before that, an event that would read 100% is held back, as in `@vercel/blob`.
- Multipart sums its parts. Each request counts its own bytes into a shared atomic total, and a retried request (or part) first takes back what its failed attempt counted, like the per-part maps of the other SDKs, without a lock.
- `total` is `Option<u64>`: `None` for streams until they end. `@vercel/blob` reports `loaded` as the total instead; [[api-design#Deviation Log]].
- The callback is `Fn + Send + Sync` and runs on the task sending the body, possibly concurrently for parallel parts, so `loaded` may arrive slightly out of order. There is no throttle (`@vercel/blob` throttles multipart to 150 ms): events are cheap and callers filter, as the `files` example does with each new tenth.

## Download URLs

Results carry `download_url` (the URL with `download=1`); [[crates/vercel-blob/src/blob_ref.rs#download_url]] builds it from a stored URL or result, like `getDownloadUrl`, keeping other query parameters.

- Verified live on public and private stores: the CDN answers a download URL with `Content-Disposition: attachment` (`inline` without it, for text and images), and `get`, `head`, `copy` and `delete` all accept a download URL as their target (delete removes the blob).
- A private blob's download URL answers `403` without the token (verified), so browsers cannot open it: apps stream it through `client.get(..)`, which keeps the attachment disposition.
- Pathnames are refused (the URL needs the store's host; `head(..).download_url` has it), as are URLs outside Vercel Blob, which `@vercel/blob` would accept.
- `get` has no raw `headers` option: `@vercel/blob` documents its own as an escape hatch "you probably don't need" that can even replace `Authorization`, and vercel-py has none. A typed setter (e.g. a byte range) can be added when a use appears.

## Errors

API errors arrive as `{"error": {"code", "message"}}` and map onto variants of one `#[non_exhaustive]` error enum.

Codes: `store_suspended`, `forbidden`, `content_type_not_allowed`, `client_token_pathname_mismatch`, `client_token_expired`, `file_too_large`, `not_found`, `store_not_found`, `bad_request`, `service_unavailable`, `rate_limited` (carries `Retry-After`), otherwise unknown. Some codes are inferred from the message text, matching the other SDKs.

[[crates/vercel-blob/src/error.rs#Error#from_response]] maps codes onto variants; every API variant keeps the full `ApiError` (status, raw code, message, `x-vercel-id`). Message inference applies only to a JSON `error.message`, never to raw text bodies. Unknown codes become `Error::Api`; transport failures stay `Error::Http` rather than collapsing into an unknown error.

## Live Testing

Wire parity is checked against the real service, because mocks only encode our reading of the other SDKs; the first live run found the public `cache=0` bug.

`tests/live.rs` holds ignored end-to-end tests that need tokens for a public and a private scratch store (`VERCEL_BLOB_LIVE_PUBLIC_TOKEN`, `VERCEL_BLOB_LIVE_PRIVATE_TOKEN`). Each run writes under a unique `vercel-rs-live/<test>/<time>/` prefix and deletes it; runs older than an hour that failed before cleaning up are swept at startup. `uploadedAt` comes from the server's clock (observed about 1 s ahead of local), so cleanup never filters fresh blobs by time. CI has no store tokens, so these run manually before releases and after behaviour changes.

```sh
VERCEL_BLOB_LIVE_PUBLIC_TOKEN=... VERCEL_BLOB_LIVE_PRIVATE_TOKEN=... \
  cargo test -p vercel-blob --test live -- --ignored --test-threads 1
```

Every example is also run against real stores before it changes; `sync` mirrors a directory (concurrent uploads, prune, byte-for-byte verification) and `list` checks that a run left nothing behind. `sync` skips folder markers (`dir/`), so `--prune` never deletes them, and is private-only: verification needs uncached reads, and the CDN ignores `use_cache(false)` for public blobs, so a public read right after an overwrite may return the old bytes.

## Implementation Status

vercel-blob covers the full API: single-request, file and stream uploads, multipart, downloads to disk, and the blocking facade.

Done: client and builder, put (in-memory bodies, multipart), the manual multipart API, head, list (pages, and streams of pages or blobs that follow the cursor), delete, copy, create_folder, streaming get, error mapping, retries, the [[runtime#Blocking API]], and one example per feature area ([[architecture#Crates#vercel-blob]]).

Also done: upload progress and download URLs.

Next: an axum example, and newer `@vercel/blob` features (OIDC and client tokens, `if_match`/`precondition_failed`, presigned URLs).
