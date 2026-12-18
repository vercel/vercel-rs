# OIDC

Exchanging the deployment's OIDC token for one with another audience, in vercel-core behind feature `oidc-exchange`; finding the token is [[architecture#Crates#vercel-core#Context#OIDC Token Chain]].

`@vercel/oidc` (TypeScript) is the behavioural reference; vercel-py has no token exchange.

It lives in core, not only in vercel-oidc, because some Vercel services accept only a token exchanged for their own audience, and their service crates must be able to exchange one without depending on another service crate. vercel-oidc re-exports it for applications ([[architecture#Crates#vercel-oidc]]).

In core all of it is `#[doc(hidden)]` (the `oidc` module, `Context::exchange_oidc_token`, `ContextBuilder::oidc_url`) and the feature is left out of core's docs, like `transfer`: it is plumbing for the service crates, not a stable API, and applications use vercel-oidc's documented re-export.

## Context Exchange

The exchange is a [[crates/vercel-core/src/context/mod.rs#Context]] method, so service crates exchange the context they were built from without holding a second client.

- `ctx.exchange_oidc_token(aud)` returns the [[oidc#Token Exchange]] request for the context's token; a request's context exchanges that request's token.
- `ContextBuilder::oidc_url(url)` sets the issuer (default `https://oidc.vercel.com`), so a service crate's tests point every exchange at a fake one; a URL that is not a base fails `build()` as `Config`.
- The pool is taken from the context when the request is sent, as `oidc_token()` reads the token file then.

## OIDC Client

[[crates/vercel-core/src/oidc/client.rs#OidcClient]] is the public, application-facing shape of [[oidc#Context Exchange]], kept for consistency with `BlobClient` and the other SDK clients: a context and an optional issuer override.

- `OidcClient::new(&ctx)` uses the context's issuer; `OidcClient::builder(&ctx).oidc_url(url).build()` another (a URL that is not a base fails as `Config`).
- Like `BlobClient`, it takes the context's pool when built, so building fails if the pool cannot be built.
- `oidc.with_context(&request_ctx)` is the client's copy for one request, so that request's `x-vercel-oidc-token` is the one exchanged.
- Errors are vercel-core's `Error` for now; the crate gets its own when it grows operations with failures of their own (token verification).

## Token Exchange

`ctx.exchange_oidc_token(aud)` (or `oidc.exchange(aud)`) exchanges the context's token, or one given with `.token(t)`, for one with that audience, for services that accept only their own (AWS STS, for example).

- It sends `POST <issuer>/~token` with `{token, aud, jti?}` and reads `{token}`, as `@vercel/oidc`'s `exchangeVercelOidcToken` does. The issuer authenticates the request by the token itself.
- The issuer accepts only an original Vercel OIDC token (audience `https://vercel.com/<owner>`, never exchanged before) and keeps its `exp`, so the exchanged token never outlives the original.
- There is no expiration buffer, as in `@vercel/oidc`'s `exchangeVercelOidcToken`: the exchanged token expires with the original, so a caller that needs one lasting a while checks the original's expiry itself.
- Transport errors, `429` and `5xx` are retried with the default `RetryPolicy`, looking the context's token up again on each attempt so a rotated one is picked up; failures that outlast the retries are `CredentialsUnavailable`, others are `Api` errors with the issuer's status and message. A success response without a non-empty `token`, or over 64 KiB, is a `Decode` error; error bodies over 64 KiB are truncated, keeping their status.
- Exchanged tokens are reused until they expire ([[oidc#Token Exchange#Cache]]); `.skip_cache()` exchanges again.

### Cache

Each context keeps the tokens exchanged through it, shared with the contexts derived from it and every client built from them, as `@vercel/oidc` does in a process-wide LRU.

- It lives in the context, like the token file, so a service crate and the app's `OidcClient` built from one context reuse each other's exchanges, and a request's context shares the app's cache.
- Entries are keyed by the issuer, the token exchanged, the audience and the `jti`, so a rotated token, another request's, or an `OidcClient` with its own issuer is a new exchange. The cache is checked on each attempt, after the context's token is looked up.
- An entry lasts until the response's `expiry` (the exchanged token's `exp`, Unix seconds), with no buffer, as in `@vercel/oidc`. Responses without a numeric future `expiry` are not kept.
- `.skip_cache()` exchanges even on a hit, and its token replaces the entry.
- At most 1000 entries, least recently used evicted, so callers passing a fresh `jti` each time cannot grow it without bound; expired entries are dropped on each insert.
- [[crates/vercel-core/src/oidc/cache.rs#ExchangeCache]] is a `std::sync::Mutex` around a `HashMap` keyed by the inputs. `Token` has no `Hash` or `Eq` ([[standards#Secrets Handling]]), so the cache's private key type implements them, comparing the token in constant time with `subtle` (already in the graph via rustls; optional, enabled by `oidc-exchange`). Concurrent misses each exchange: no single flight, as in `@vercel/oidc`.
