# Drives

Vercel Drives: named persistent filesystems that belong to one project and one region, and mount into sandboxes. vercel-py's `vercel-drives` is the behavioural reference.

vercel-py extracted it from `vercel-sandbox`, as the TypeScript `@vercel/drives` was from `@vercel/sandbox`; the sandbox SDKs depend on it for mounts. [[sandbox]] has no crate yet, so [[crates/vercel-drives/src/types.rs#DriveMount]] is defined here for it to consume.

## API Endpoint

The public Drives API lives under `<api_url>/v1/drives` (default `https://api.vercel.com`), addressed by project-local name or Drive id.

| Operation | Request | Notes |
|---|---|---|
| `get(name_or_id)` | `GET /v1/drives/{nameOrId}?teamId&projectId` | `404` when missing |
| `get_or_create(name)` | `POST /v1/drives/{name}?teamId`, body `{projectId, maxSizeBytes?, region?}` | `201` only when it created the Drive, which is how `created` is known |
| `fork(source, name)` | `POST /v1/drives/{source}/fork?teamId&projectId`, body `{name}` | `409` for a taken name or an uninitialized source |
| `delete(name)` | `DELETE /v1/drives/{name}?teamId&projectId` | the Drive must be unmounted |
| `list()` | `GET /v1/drives?teamId&projectId&limit&cursor&sortBy&sortOrder&namePrefix` | `{drives, pagination: {next}}` |

- Every request carries `teamId`; the project goes in the body for get-or-create and in the query for everything else, exactly as vercel-py sends it.
- Responses are `{"drive": {...}}` with camelCase fields; unknown fields (`workloadType`) are ignored, and a missing required field is a `Decode` error. Millisecond timestamps become `SystemTime` ([[api-design#Deviation Log]]).
- Names are one percent-encoded path segment. Names that are empty, `.` or `..` after trimming are refused before sending ([[tests#vercel-drives#Names are one path segment]]), since URL resolution would send them to another route.
- `list` takes 1–50 per page (`DriveClient::MAX_PAGE_SIZE`). `sortBy` and `sortOrder` are sent together; a `namePrefix` needs `sortBy=name` (descending unless set), and combining it with another order is `InvalidInput`.
- Pagination follows `pagination.next` and also stops at an empty page, so a cursor that never advances cannot loop.
- `list().drives()` streams every Drive across pages, as vercel-py's `query_drives` generator and TypeScript's `for await` over `Drive.list()` do; `list().pages()` streams pages, as TypeScript's `.pages()` does. Both are lazy `Stream`s built with `futures_util::stream::try_unfold`; a failed page is the last item.
- The snapshot and filesystem routes are private and feature-flagged in the API, and are not implemented, as in vercel-py.

## Authentication

Requests send `Authorization: Bearer <token>` with the team and project the credentials name, so Drives always belong to the project the credentials resolve to.

They are core's [[architecture#Crates#vercel-core#Project Credentials]]: `DefaultCredentials` resolves them once per operation from the client's context, from the OIDC token with ids from the environment or its claims, else `VERCEL_TOKEN` with both ids, else `MissingCredentials`.

- `credentials::DriveCredentials` is an alias of core's `ProjectCredentials` and `DriveCredentialsProvider` a re-export of `ProjectCredentialsProvider`; `from_fn`, `FnCredentials`, `DefaultCredentials` and the variable names are re-exported unchanged. The sandbox crate will use the same types.
- `DriveClientBuilder::credentials` takes fixed `DriveCredentials` or any `DriveCredentialsProvider` (`credentials::from_fn`), called with the client's context. `with_context` gives a request's copy, whose `x-vercel-oidc-token` is then used.
- Providers return `vercel_core::Result`; their errors surface as `Error::Core`, so `is_missing_credentials()` holds for the default chain and custom providers alike.

## Regions

A new Drive's region is sent only when asked for; otherwise the API places it.

The call's `.region(..)` wins over the client's `DriveClientBuilder::region`. [[crates/vercel-core/src/region.rs#Region]] is core's, re-exported. `Region::Current` reads `VERCEL_REGION` from the context's environment when the request is sent, and sends nothing if it is unset, even if the client default names a region ([[tests#vercel-drives#Regions are sent only when requested]]). An existing Drive must already be in the requested region; the API enforces that.

## Retries

Transport failures, `429` and `5xx` are retried twice, mutations included, matching vercel-py's Drives and Sandbox policy.

- Backoff is 400–800 ms, then 800–1600 ms: [[crates/vercel-core/src/retry.rs#RetryPolicy]] with a 400 ms base and its 0–100% jitter reproduces vercel-py's `uniform(0.4, 0.8) * 2^n`.
- A `429` with a numeric `Retry-After` waits that long instead (vercel-py adds it to the backoff); one over 20 s is returned at once.
- Other statuses are `Error::Api`, keeping the status, `code`, message and body: `is_not_found()` (`404`), `is_conflict()` (`409`), `code()` for the cause such as `drive_not_initialized`.
- Each attempt has the pool's total timeout unless `DriveClientBuilder::timeout` replaces it, like vercel-py's `request_timeout`; a timed-out attempt is retried. There are no per-operation timeouts: calls are small metadata requests, and a whole-operation deadline is `tokio::time::timeout` ([[api-design#Connection Pools And Timeouts]]). vercel-py has no read timeout by default; ours is the pool's 60 s.

## Mounts

[[crates/vercel-drives/src/types.rs#DriveMount]] names a Drive to mount in a sandbox and its [[crates/vercel-drives/src/types.rs#MountMode]]: `read-write` (the default; one sandbox at a time) or a read-only `snapshot`.

`Drive::mount()` and `Drive::snapshot()` keep the Drive's project and region, which a sandbox checks against its own (vercel-py refuses another project's Drive and mixed regions); a mount made from a name has neither. Validating and serializing a mount map (at most four Drives, no overlapping paths) belongs to the sandbox crate.

## Blocking API

`vercel_drives::blocking` (feature `blocking`) mirrors the async client on a [[architecture#Crates#vercel-core#Blocking Context]], with the same names and a synchronous `send()`; `list().pages()` and `list().drives()` are `Iterator`s ([[runtime#Blocking API]]).
