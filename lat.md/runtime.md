# Runtime

The SDK is async-first on tokio, with a blocking facade layered on the same implementation, and is designed to drop into axum applications.

## Tokio Only

We support exactly one async runtime, tokio, and do not abstract over runtimes.

Rationale: reqwest/hyper/hyper-util are tokio-based, so another runtime would need our own HTTP, timer, fs and spawn abstractions — more code, slower builds, little demand. async-std is discontinued, smol's ecosystem is small, and axum, actix, Lambda and Vercel's Rust runtime all use tokio. google-cloud-rust is tokio-only as well.

Only the tokio features actually used are enabled (`time` for backoff, `fs` for file helpers, `rt` for the blocking facade).

## Runtime Compatibility Rules

Code must run correctly under any tokio runtime flavour the application chooses, including `current_thread`.

- No `block_in_place` (panics on `current_thread`).
- No hidden `tokio::spawn`; concurrency such as multipart part uploads uses buffered streams polled by the caller's task.
- Returned futures are `Send + 'static`.
- Tokio types stay out of public signatures where possible; use `bytes::Bytes`, `http` 1.x and `futures_core::Stream`.

## Blocking API

Sync support is a thin wrapper, `vercel_blob::blocking`, behind the `blocking` feature; there is one implementation, not two.

The blocking client holds the async client plus an `Arc`'d `current_thread` runtime and drives each call with `block_on`, exactly how `reqwest::blocking` works internally. Method names and builders mirror the async API; `.send()` returns `Result<T>` directly.

Calling it from inside an async context returns a descriptive error (use the async API or `spawn_blocking`) instead of panicking.

## Axum Compatibility

Clients and bodies are shaped so they plug into axum handlers without adapters.

- Clients are `Clone + Send + Sync` (cheap `Arc` clone) for `State<Blob>`.
- Uploads accept `Bytes`, `Vec<u8>`, `String`, `tokio::fs::File` or any `Stream<Item = Result<Bytes, E>>`, e.g. `axum::body::Body::into_data_stream()`.
- Downloads can be consumed as a byte stream suitable for `axum::body::Body::from_stream`, without buffering whole blobs.
- Errors are `std::error::Error + Send + Sync + 'static`, so they work with `?` and `anyhow`.
- Users can inject a custom `reqwest::Client`.
