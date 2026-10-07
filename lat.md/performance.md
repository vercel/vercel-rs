# Performance

Runtime cost of the SDK compared with vercel-py and `@vercel/blob`, measured with the same workload so regressions and gaps show up as numbers rather than impressions.

## Benchmark Harness

One workload ran in all three SDKs, one fresh process per phase, rotating SDK order each round so drift hits all equally. The harness was deleted after the final run; this section records its method.

Each phase does one unmeasured warm-up (reported as *cold*: DNS, TCP, TLS), then `n` operations with `c` in flight, and reports p50/p90/p99 latency, ops/s, the process's own CPU time per operation and peak RSS. vercel-py uses a persistent `AsyncBlobClient` (its module functions open a client per call), `@vercel/blob` its pooled module functions.

- **Loopback**: each SDK points `VERCEL_BLOB_API_URL` at a local axum server with canned responses, isolating client overhead from the network.
- **Live**: the real service, scratch public store, from one machine. Payloads must be random: compressible ones measure the CDN's brotli encoding instead of the SDK ([[performance#Findings#Compressed Downloads]]).

Each SDK reused one preallocated upload payload (Rust: a `Bytes` cloned per call, no copy). An earlier run copied the payload per Rust upload, which skewed upload rows against Rust; the loopback table below is from the corrected run, the live upload rows from before it.

## Results

Baseline from Oct 2026 with `compression` on by default: Apple M5 Pro, vercel-blob release build, vercel-py on CPython 3.14, `@vercel/blob` 2.8.0 on Node 26; store in iad1, client near sfo1.

### Loopback

Client overhead without a network: vercel-blob is roughly 10× cheaper than vercel-py and 15–20× cheaper than `@vercel/blob` per operation; compression did not change it.

| Phase | Rust p50 / ops/s / CPU | Python p50 / ops/s / CPU | TypeScript p50 / ops/s / CPU |
|---|---|---|---|
| put 1 KiB, c=1 | 0.04 ms / 22,966 / 23 µs | 0.43 ms / 2,296 / 331 µs | 1.44 ms / 698 / 400 µs |
| head, c=1 | 0.03 ms / 24,638 / 21 µs | 0.29 ms / 3,558 / 229 µs | 1.38 ms / 734 / 312 µs |
| list, c=1 | 0.06 ms / 16,105 / 24 µs | 0.33 ms / 3,089 / 245 µs | 1.45 ms / 698 / 327 µs |
| delete, c=1 | 0.03 ms / 31,601 / 17 µs | 0.35 ms / 2,864 / 276 µs | 1.43 ms / 698 / 365 µs |
| put 1 KiB, c=64 | 0.56 ms / 110,591 / 56 µs | 20.3 ms / 3,129 / 302 µs | 3.10 ms / 18,869 / 86 µs |
| head, c=64 | 0.55 ms / 115,309 / 53 µs | 15.5 ms / 4,108 / 227 µs | 2.10 ms / 26,338 / 62 µs |
| put 16 MiB | 7.8 GB/s / 1.6 ms CPU | 1.1 GB/s / 7.7 ms CPU | 2.3 GB/s / 8.3 ms CPU |

Peak RSS: 9–26 MB (Rust), 51–67 MB (Python), 168–256 MB (TypeScript). Removing the per-upload copy took the Rust 16 MiB put from 5.2 to 7.8 GB/s and its peak RSS from 43 to 26 MB.

### Live

Against the real service API calls are network-bound and tie; vercel-blob uses 4–10× less CPU and 4–7× less memory, and is fastest on large downloads.

| Phase | p50 Rust / Python / TypeScript | CPU per op Rust / Python / TypeScript |
|---|---|---|
| put 1 KiB | 308 / 306 / 285 ms | 0.4 / 2.8 / 5.2 ms |
| head | 104 / 103 / 104 ms | 0.4 / 2.3 / 4.8 ms |
| list | 106 / 109 / 112 ms | 0.4 / 1.9 / 5.1 ms |
| get 1 KiB | 25 / 24 / 38 ms | 0.3 / 1.4 / 4.5 ms |
| delete | 187 / 184 / 185 ms | 0.4 / 2.8 / 2.6 ms |
| put 1 KiB, c=16 | 50 / 48 / 48 ops/s | 0.7 / 2.7 / 3.2 ms |
| put 16 MiB | 10.4 / 10.8 / 10.2 MB/s | 42 / 71 / 93 ms |
| get 16 MiB random | 406 / 655 / 471 ms | 40 / 168 / 245 ms |
| get 8 MiB JSON log | 120 / 172 / 128 ms | 36 / 47 / 82 ms |

Peak RSS live: 13–66 MB (Rust), 54–110 MB (Python), 97–245 MB (TypeScript). Large downloads ran in a paced plan; one `get 1 KiB` round was challenged for all SDKs and is excluded ([[performance#Findings#Bot Mitigation]]).

## Findings

What the benchmark revealed beyond the tables, including one functional gap in vercel-blob.

### Compressed Downloads

The CDN brotli-encodes compressible blobs. vercel-blob originally sent no `Accept-Encoding`, so it downloaded them raw; the `compression` feature (default) fixed it.

On the 8 MiB JSON log (1.24 MB on the wire with brotli), interleaved on the same link: 252 ms p50 without the feature, 120–122 ms with it. On an earlier, slower link (~7 MB/s) it was 1,505 ms versus 222 ms. Decoding costs about 25 ms of CPU per 8 MiB.

The decoders add about 0.3 s to an 11 s cold build, all pure Rust (`miniz_oxide`, `brotli`, `brotli-decompressor`). Trade-offs: features unify, so the application's own reqwest clients decode too, and decoded responses have no `Content-Length`, so `GetBlob::size` is `None` ([[blob#API Endpoint]]).

### Bot Mitigation

Bursts of large automated downloads trip Vercel's bot mitigation for the blob CDN: `403` with `x-vercel-mitigated: challenge` and an HTML "Security Checkpoint" page, clearing after a few minutes.

It is keyed on client behaviour and fingerprint: a `curl` User-Agent over rustls was challenged while vercel-blob's own User-Agent passed, and after heavy runs vercel-blob was challenged while curl and Node passed. Challenges cleared after 6–8 minutes. vercel-blob currently surfaces this as `Error::Api` whose message is the start of the HTML page.

### Sequential Latency In @vercel/blob

`@vercel/blob` spends about 1.4 ms per sequential call even on loopback, against 18–26k ops/s when concurrent, which suggests a fixed per-call delay rather than CPU cost.
