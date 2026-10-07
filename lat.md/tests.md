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
