# Runtime

The SDK is async-first on tokio, with a blocking facade layered on the same implementation, and is designed to drop into axum applications.

## Tokio Only

We support exactly one async runtime, tokio, and do not abstract over runtimes.

Rationale: reqwest/hyper/hyper-util are tokio-based, so another runtime would need our own HTTP, timer, fs and spawn abstractions — more code, slower builds, little demand. async-std is discontinued, smol's ecosystem is small, and axum, actix, Lambda and Vercel's Rust runtime all use tokio. google-cloud-rust is tokio-only as well.

Only the tokio features actually used are enabled: `time` for backoff and inactivity timeouts (already built by reqwest), `fs` and `io-util` for file uploads and `save_to`, `sync` for the oneshot carrying upload-source errors, `rt` for the blocking facade.

## Runtime Compatibility Rules

Code must run correctly under any tokio runtime flavour the application chooses, including `current_thread`.

- No `block_in_place` (panics on `current_thread`).
- No hidden `tokio::spawn`; concurrency such as multipart part uploads uses buffered streams polled by the caller's task.
- Returned futures are `Send + 'static`.
- Tokio types stay out of public signatures where possible; use `bytes::Bytes`, `http` 1.x and `futures_core::Stream`.

## Blocking API

Sync support is a thin wrapper, `vercel_blob::blocking`, behind the `blocking` feature; there is one implementation, not two.

Blocking clients run on a [[architecture#Crates#vercel-core#Blocking Context]]: one background thread running a `current_thread` runtime, shared by every blocking client built from the context. Each call is spawned onto it while the caller is parked on a channel, as `reqwest::blocking` does. Names and builders mirror the async API; `.send()` returns `Result<T>`.

- Works from plain threads, `spawn_blocking` and even inside async code (the caller waits, but the work runs on the runtime thread). It never panics, including when the last clone is dropped inside a runtime.
- Blocking calls cannot come from code running on any SDK blocking runtime thread, such as progress callbacks or token providers. A thread-local marker, set by vercel-core on every blocking runtime thread whichever crate uses it, makes them fail immediately with a configuration error; waiting on the same runtime, or a cycle between clients or contexts, would otherwise deadlock without running the timeout.
- An earlier design ran `block_on` on the caller's thread and returned an error inside async contexts. Dropped: tokio has no public, panic-free way to tell an async worker from a `spawn_blocking` thread (`Handle::try_current` and `task::try_id` cannot), so it rejected `spawn_blocking`, the recommended escape hatch.
- The context builds its pool on its runtime (optionally from a caller's `reqwest::ClientBuilder`), never an injected `Client`, because pooled connections are driven by the runtime that opened them. Every blocking client requires one (`blocking::BlobClient::new(&ctx)`), so clients share its thread and pool.
- Downloads implement `std::io::Read` (a zero-length read returns at once, without network I/O); after a failed read, or a runtime call that was cancelled or panicked, later reads and `chunk()` fail too instead of reporting a truncated end. `bytes()` fills one buffer (reserved from `Content-Length`, capped at 64 MiB). `list().pages()` and `list().blobs()` are `Iterator`s.
- `put_reader` takes any `io::Read`; each read runs on the client runtime's blocking pool, the reader and one reused 1 MiB buffer moved into the task and back (each chunk copies only the bytes read), so a sync reader never blocks the runtime thread. Values cross to the runtime thread by move, so all futures are `Send + 'static`.

## Axum Compatibility

Clients and bodies are shaped so they plug into axum handlers without adapters.

Verified with a scratch axum 0.8 app: `State<Blob>` and `Body::from_stream(got.into_stream())` compiled unchanged and streamed 5 MB private blobs to ten concurrent clients.

- Clients are `Clone + Send + Sync` (cheap `Arc` clone) for `State<Blob>`.
- Uploads accept in-memory `Body` values, files (`put_file`) and any `Stream<Item = Result<impl Into<Bytes>, E>> + Send` (`put_stream`), e.g. `axum::body::Body::into_data_stream()`, without buffering ([[blob#File And Stream Uploads]]).
- Downloads can be consumed as a byte stream suitable for `axum::body::Body::from_stream`, without buffering whole blobs ([[crates/vercel-blob/src/download.rs#BodyStream]]).
- Errors are `std::error::Error + Send + Sync + 'static`, so they work with `?` and `anyhow`.
- Users can inject a custom `reqwest::Client`.
