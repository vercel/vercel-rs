# Blob

Vercel Blob object storage. Vercel's other Blob SDKs are the behavioural reference for endpoints, headers, retries and error mapping; the interface is Rust-native ([[api-design]]).

## Authentication

Blob requests use a read-write token from the client builder, `BLOB_READ_WRITE_TOKEN`, or `VERCEL_BLOB_READ_WRITE_TOKEN`, in that order.

The token has the form `vercel_blob_rw_<storeId>_...`; the store id (4th `_`-separated part) builds direct blob URLs and request ids.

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

## Request Headers

Every API request carries versioning and tracing headers so the service can deduplicate and debug retries.

- `x-api-version: 11` (override: `VERCEL_BLOB_API_VERSION_OVERRIDE`).
- `x-api-blob-request-id: <storeId>:<unix ms>:<8 hex>` and `x-api-blob-request-attempt: <n>`.
- Put options: `x-content-type`, `x-add-random-suffix`, `x-allow-overwrite`, `x-cache-control-max-age`, `x-vercel-blob-access`.
- Optional `x-proxy-through-alternative-api` and `x-content-length` from env.

## Retries

Blob retries more aggressively than the generic API client: 10 retries by default (`VERCEL_BLOB_RETRIES`).

Retried on transport errors and on error codes `unknown_error`, `service_unavailable` and `internal_server_error`, with exponential backoff (100 ms base, 2 s cap).

## Multipart Uploads

Large bodies are uploaded in parts: files over 5 MiB switch to multipart automatically, using 8 MiB parts and at most 6 parts in flight.

Parts must be at least 5 MiB (except the last). Concurrency follows [[runtime#Runtime Compatibility Rules]] — buffered streams, no hidden spawns.

## Errors

API errors arrive as `{"error": {"code", "message"}}` and map onto variants of one `#[non_exhaustive]` error enum.

Codes: `store_suspended`, `forbidden`, `content_type_not_allowed`, `client_token_pathname_mismatch`, `client_token_expired`, `file_too_large`, `not_found`, `store_not_found`, `bad_request`, `service_unavailable`, `rate_limited` (carries `Retry-After`), otherwise unknown. Some codes are inferred from the message text, matching the other SDKs.
