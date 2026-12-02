---
name: vercel-rs-blocking
description: Use the tokio-only Vercel Rust SDK (vercel-blob, vercel-oidc, vercel-core) from synchronous code by dispatching to a tokio runtime. Use when writing or migrating scripts, CLIs, sync libraries or thread-based programs that call the SDK without being async themselves, when replacing `vercel_blob::blocking`, or when a paginated listing, download or upload has to be consumed as an `Iterator`, `io::Read` or `io::Write`.
---

# Calling the Vercel Rust SDK from blocking code

The SDK is async on tokio and has no synchronous API. Blocking code can still
use it by running SDK futures on a tokio runtime with `block_on`. The setup
below is one that works well; adapt it if your program already has a runtime.

## Setup: one runtime for the whole process

```toml
[dependencies]
vercel-blob = "=0.1.0-alpha.N"
tokio = { version = "1", features = ["rt-multi-thread"] }
```

```rust
use std::sync::LazyLock;
use tokio::runtime::Runtime;
use vercel_blob::BlobClient;
use vercel_blob::vercel_core::Context;

static RT: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("vercel-sdk")
        .enable_all() // the SDK needs both the I/O and the time driver
        .build()
        .expect("failed to start the tokio runtime")
});

fn main() -> vercel_blob::Result<()> {
    let ctx = Context::from_env()?;       // no runtime needed to build these
    let client = BlobClient::new(&ctx)?;  // cheap to clone, Send + Sync

    let put = RT.block_on(client.put("notes/today.txt", "hello").send())?;
    let head = RT.block_on(client.head(&put).send())?;
    println!("{} is {} bytes", head.pathname, head.size);
    Ok(())
}
```

Every request builder ends in `.send()`, which returns the future to hand to
`RT.block_on`. That is the whole translation for put, head, copy, delete,
`create_folder`, `put_file`, multipart parts and OIDC token calls.

Why this shape:

- **Multi-thread runtime with one worker, not `current_thread`.** `block_on`
  runs your future on the calling thread, and the worker keeps pooled
  connections and timers serviced between calls. A `current_thread` runtime
  only makes progress while some thread is inside `block_on`.
- **Any number of threads may call `RT.block_on` at once.** Futures need not
  be `Send` or `'static`, so they can borrow locals.
- **It works from `tokio::task::spawn_blocking`** threads of another runtime.
- **One runtime, kept for the life of the process.** Connections in the pool
  are driven by the runtime that opened them, so a runtime per call discards
  them and pays a new TLS handshake every time.

A program that is free to change `main` can instead use `#[tokio::main]`,
keep its sync logic in `spawn_blocking`, and call
`tokio::runtime::Handle::current()` once to get a handle whose `block_on`
replaces `RT.block_on` below.

## Rules

- Never call `RT.block_on` from async code, including from inside another
  `block_on`. Tokio panics with "Cannot start a runtime from within a
  runtime". Async code should `.await` the SDK directly.
- That includes SDK callbacks: `on_progress` closures and token or
  credentials providers run inside the SDK's future. Have them record or
  send what they saw and do follow-up SDK calls after `block_on` returns.
- Do not use an executor without tokio (`futures::executor::block_on`,
  `pollster`). The SDK panics with "there is no reactor running".
- Cross the boundary as rarely as you can. If several calls belong together,
  put them in one `async` block and `block_on` that; this is also how to run
  requests concurrently (`tokio::task::JoinSet`, `buffer_unordered`) without
  spawning OS threads.
- SDK timeouts apply per request attempt. For a deadline on a whole
  operation, wrap it inside an `async` block:
  `RT.block_on(async { tokio::time::timeout(limit, fut).await })`.
- Create tokio timers and I/O objects inside the `async` block, as above.
  `tokio::time::timeout` and `sleep` register with the runtime when they are
  called, so calling them outside `block_on` panics with "there is no reactor
  running". SDK request builders and `.send()` are safe to call outside.

## Paginated listings

`client.list().pages()` returns `ListPages`, a stream that holds the cursor
and fetches a page only when asked. There are three ways to consume it from
blocking code; pick by how much of the listing you need and how slow the
per-page work is.

### Default: a lazy iterator, one `block_on` per page

```rust
use vercel_blob::{BlobClient, ListBlob, ListPage, Result};

fn pages(client: &BlobClient, prefix: &str) -> impl Iterator<Item = Result<ListPage>> {
    let mut pages = client.list().prefix(prefix).pages();
    std::iter::from_fn(move || RT.block_on(pages.next_page()))
}

for page in pages(&client, "reports/") {
    for blob in page?.blobs {
        println!("{} ({} bytes)", blob.pathname, blob.size);
    }
}
```

No request is made until the iterator is advanced, so `take`, `find` or an
early `break` stops the listing without fetching the rest. Nothing runs
between calls, so there is nothing to cancel or clean up. The iterator ends
after the last page or the first error. This is the direct replacement for
the old `blocking` client's `list().pages()`.

To iterate blobs instead of pages while keeping errors:

```rust
fn blobs(client: &BlobClient, prefix: &str) -> impl Iterator<Item = Result<ListBlob>> {
    pages(client, prefix).flat_map(|page| match page {
        Ok(page) => page.blobs.into_iter().map(Ok).collect::<Vec<_>>(),
        Err(err) => vec![Err(err)],
    })
}
```

The same `from_fn` + `block_on` pattern turns any `Stream + Unpin` into an
iterator: `std::iter::from_fn(move || RT.block_on(stream.next()))` with
`futures_util::StreamExt`.

### When you need all of it: stay async until the end

```rust
fn all_blobs(client: &BlobClient, prefix: &str) -> Result<Vec<ListBlob>> {
    RT.block_on(async {
        let mut all = Vec::new();
        let mut pages = client.list().prefix(prefix).pages();
        while let Some(page) = pages.next_page().await {
            all.extend(page?.blobs);
        }
        Ok(all)
    })
}
```

One boundary crossing, and it fails as a whole. Use it when the listing is
known to be small enough to hold (each page is up to 1000 blobs). The same
shape suits list-then-act jobs: do the per-page SDK work (for example
`client.delete(&page.blobs)`) inside the loop rather than returning to sync
code for each page.

### Slow per-page work over a full scan: read ahead through a channel

```rust
// tokio feature "sync"
fn pages_ahead(client: &BlobClient, prefix: &str) -> impl Iterator<Item = Result<ListPage>> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut pages = client.list().prefix(prefix).pages();
    RT.spawn(async move {
        while let Some(page) = pages.next_page().await {
            if tx.send(page).await.is_err() {
                break; // the iterator was dropped
            }
        }
    });
    std::iter::from_fn(move || rx.blocking_recv())
}
```

A task on the runtime fetches the next pages while the caller processes the
current one, so network time overlaps with the caller's work. The bounded
channel is the backpressure: with capacity `n` the task runs at most `n + 1`
pages ahead (two for the `channel(1)` above), then waits. Trade-offs against
the lazy iterator:

- Pages are requested before anyone asks for them. Stopping early wastes up
  to `n + 1` requests; dropping the iterator stops the task at its next send.
- `blocking_recv` panics if the iterator is advanced from async code.
- The task must own what it uses (`'static`), hence the stream is built
  before `spawn`.

Use it only when both hold: the whole listing will be consumed, and per-page
work takes about as long as a page request or longer.

## Downloads

Prefer the calls that finish the transfer inside one `block_on`:

```rust
let blob = RT.block_on(client.get("videos/talk.mp4").send())?;
let written = RT.block_on(blob.save_to("talk.mp4"))?; // streamed, atomic
// or, for small blobs:  let bytes = RT.block_on(blob.bytes())?;
```

For an API that wants `io::Read` (decoders, `io::copy`, `serde_json::from_reader`),
pull one chunk per `block_on`:

```rust
use std::io::{self, Read};
use bytes::Bytes;
use vercel_blob::GetBlob;

struct BlobReader {
    blob: GetBlob,
    chunk: Bytes,
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match RT.block_on(self.blob.chunk()).map_err(io::Error::other)? {
                Some(chunk) => self.chunk = chunk,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

let blob = RT.block_on(client.get("data/events.json").send())?;
let reader = BlobReader { blob, chunk: Bytes::new() };
```

The download's inactivity timeout only counts time spent waiting for the
network, so a slow reader between chunks does not trip it. Stop at the first
error: do not keep reading a `BlobReader` after `read` fails.

## Uploads

- Bytes in memory: `RT.block_on(client.put(path, bytes).send())`.
- A file: `RT.block_on(client.put_file(path, local_path).send())`. It streams
  from disk and is retried by reopening the file.
- Any other `io::Read` (stdin, a pipe, an encoder): turn it into a stream
  whose reads run on the runtime's blocking pool, and give that to
  `put_stream`.

```rust
// futures-util, bytes
use std::io::{self, Read};
use bytes::Bytes;
use futures_core::Stream;

fn chunks(reader: impl Read + Send + 'static) -> impl Stream<Item = io::Result<Bytes>> + Send {
    futures_util::stream::try_unfold(reader, |mut reader| async move {
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0; 1024 * 1024];
            let n = reader.read(&mut buf)?;
            buf.truncate(n);
            Ok((n > 0).then(|| (Bytes::from(buf), reader)))
        })
        .await
        .map_err(io::Error::other)?
    })
}

let put = RT.block_on(client.put_stream("logs/today.gz", chunks(io::stdin())).send())?;
```

A streamed upload cannot be replayed, so it is not retried; add
`.multipart(true)` to send it in parts that are each retried.

## Migrating from `vercel_blob::blocking`

| Before | After |
|---|---|
| `vercel_core::blocking::Context::from_env()` | `vercel_core::Context::from_env()` plus the `RT` static |
| `blocking::BlobClient::new(&ctx)` | `BlobClient::new(&ctx)` |
| `request.send()?` | `RT.block_on(request.send())?` |
| `client.list().pages()` (an `Iterator`) | `pages(&client, ..)` above |
| `GetBlob` as `io::Read` | `BlobReader` above |
| `get.bytes()?`, `get.save_to(path)?` | `RT.block_on(get.bytes())?`, `RT.block_on(get.save_to(path))?` |
| `client.put_reader(path, reader)` | `client.put_stream(path, chunks(reader))` |
| blocking call inside a callback returned a config error | now a panic; move the call out of the callback |
| blocking call inside async code waited | now a panic; `.await` the async API instead |
