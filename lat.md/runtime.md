# Runtime

The SDK is async on tokio, with no blocking API, and is designed to drop into axum applications.

## Tokio Only

We support exactly one async runtime, tokio, and do not abstract over runtimes.

Rationale: reqwest/hyper/hyper-util are tokio-based, so another runtime would need our own HTTP, timer, fs and spawn abstractions — more code, slower builds, little demand. async-std is discontinued, smol's ecosystem is small, and axum, actix, Lambda and Vercel's Rust runtime all use tokio. google-cloud-rust is tokio-only as well.

Only the tokio features actually used are enabled: `time` for backoff and inactivity timeouts (already built by reqwest), `fs` and `io-util` for file uploads and `save_to` and `sync` for the oneshot carrying upload-source errors.

## Runtime Compatibility Rules

Code must run correctly under any tokio runtime flavour the application chooses, including `current_thread`.

- No `block_in_place` (panics on `current_thread`).
- No hidden `tokio::spawn`; concurrency such as multipart part uploads uses buffered streams polled by the caller's task.
- Returned futures are `Send + 'static`.
- Tokio types stay out of public signatures where possible; use `bytes::Bytes`, `http` 1.x and `futures_core::Stream`.

## Synchronous Callers

There is no blocking API: synchronous code runs the async one on a tokio runtime it creates. `skills/vercel-rs-blocking/SKILL.md` is the guide for users.

- The guide's bridge is one process-wide multi-thread runtime with one worker and a `block_on` per call. A page stream becomes an `Iterator` with one `block_on` per page, a download an `io::Read` with one per chunk, and an `io::Read` upload a stream whose reads run on `spawn_blocking`.
- `Context` and the clients are built without a runtime (the pool is built when first needed), so only the calls themselves cross into async code.
- An earlier `blocking` facade (`vercel_blob::blocking` on a `vercel_core::blocking::Context`) spawned each call onto a background `current_thread` runtime and parked the caller on a channel, as `reqwest::blocking` does, so that it never panicked. Removed: not panicking inside async code meant silently blocking an executor thread, which is what tokio's `block_on` panic exists to prevent. It also needed `Send + 'static` futures, a thread-local deadlock guard for callbacks, and a mirror of every builder and result type.

## Axum Compatibility

Clients and bodies are shaped so they plug into axum handlers without adapters.

Verified with a scratch axum 0.8 app: `State<Blob>` and `Body::from_stream(got.into_stream())` compiled unchanged and streamed 5 MB private blobs to ten concurrent clients.

- Clients are `Clone + Send + Sync` (cheap `Arc` clone) for `State<Blob>`.
- Uploads accept in-memory `Body` values, files (`put_file`) and any `Stream<Item = Result<impl Into<Bytes>, E>> + Send` (`put_stream`), e.g. `axum::body::Body::into_data_stream()`, without buffering ([[blob#File And Stream Uploads]]).
- Downloads can be consumed as a byte stream suitable for `axum::body::Body::from_stream`, without buffering whole blobs ([[crates/vercel-blob/src/download.rs#BodyStream]]).
- Errors are `std::error::Error + Send + Sync + 'static`, so they work with `?` and `anyhow`.
- Users can inject a custom `reqwest::Client`.
