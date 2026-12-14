# OIDC

Exchanging the deployment's OIDC token for one with another audience, in vercel-core behind feature `oidc-exchange`, and verifying tokens a service receives, in vercel-oidc; finding the token is [[architecture#Crates#vercel-core#Context#OIDC Token Chain]].

`@vercel/oidc` (TypeScript) is the behavioural reference for exchange; vercel-py has no token exchange. Verification and identities follow the Python reference implementation's checks and digest.

It lives in core, not only in vercel-oidc, because some Vercel services accept only a token exchanged for their own audience, and their service crates must be able to exchange one without depending on another service crate. vercel-oidc wraps it for applications ([[architecture#Crates#vercel-oidc]]).

In core all of it is `#[doc(hidden)]` (the `oidc` module, `Context::exchange_oidc_token`, `ContextBuilder::oidc_url`) and the feature is left out of core's docs, like `transfer`: it is plumbing for the service crates, not a stable API, and applications use vercel-oidc's documented client.

## Context Exchange

The exchange is a [[crates/vercel-core/src/context/mod.rs#Context]] method, so service crates exchange the context they were built from without holding a second client.

- `ctx.exchange_oidc_token(aud)` returns the [[oidc#Token Exchange]] request for the context's token; a request's context exchanges that request's token.
- `ContextBuilder::oidc_url(url)` sets the issuer (default `https://oidc.vercel.com`), so a service crate's tests point every exchange at a fake one; a URL that is not a base fails `build()` as `Config`.
- The pool is taken from the context when the request is sent, as `oidc_token()` reads the token file then.

## OIDC Client

[[crates/vercel-oidc/src/client.rs#OidcClient]] is the public, application-facing shape of [[oidc#Context Exchange]], kept for consistency with `BlobClient` and the other SDK clients: a context and an optional issuer override.

It wraps core's hidden [[crates/vercel-core/src/oidc/client.rs#OidcClient]], which does the exchanging, and adds what only applications need: verification and the crate's own errors.

- `OidcClient::new(&ctx)` uses the context's issuer; `OidcClient::builder(&ctx).oidc_url(url).build()` another (a URL that is not a base fails as `Config`).
- Like `BlobClient`, it takes the context's pool when built, so building fails if the pool cannot be built.
- `oidc.with_context(&request_ctx)` is the client's copy for one request, so that request's `x-vercel-oidc-token` is the one exchanged.
- Errors are the crate's own [[crates/vercel-oidc/src/error.rs#Error]]: `Verification` and `KeysUnavailable` (feature `verify`, [[oidc#Verification]]), and `Core` for vercel-core's. Building the client and verifying return it; `exchange` returns core's request, whose vercel-core errors (`MissingCredentials`, `CredentialsUnavailable`, `Api`, `Decode`) convert into `Error::Core(..)` with `?`. `status()`, `api_error()`, `is_missing_credentials()` and `is_timeout()` see through `Core`.
- With feature `verify`, the client also holds a vercel-jwt `Verifier` for Vercel's signing keys, built on the context's pool, for the keys beside the client's token URL, and shared by its `with_context` copies.

## Token Exchange

`ctx.exchange_oidc_token(aud)` (or `oidc.exchange(aud)`) exchanges the context's token, or one given with `.token(t)`, for one with that audience, for services that accept only their own (AWS STS, for example).

- It sends `POST <issuer>/~token` with `{token, aud, jti?}` and reads `{token}`, as `@vercel/oidc`'s `exchangeVercelOidcToken` does. The issuer authenticates the request by the token itself.
- The issuer accepts only an original Vercel OIDC token (audience `https://vercel.com/<owner>`, never exchanged before) and keeps its `exp`, so the exchanged token never outlives the original.
- There is no expiration buffer, as in `@vercel/oidc`'s `exchangeVercelOidcToken`: the exchanged token expires with the original, so a caller that needs one lasting a while checks the original's expiry itself.
- Transport errors, `429` and `5xx` are retried with the default `RetryPolicy`, looking the context's token up again on each attempt so a rotated one is picked up; failures that outlast the retries are `CredentialsUnavailable`, others are `Api` errors with the issuer's status and message. A success response without a non-empty `token`, or over 64 KiB, is a `Decode` error; error bodies over 64 KiB are truncated, keeping their status.
- Exchanged tokens are not cached: each call exchanges again. `@vercel/oidc` keeps an in-process LRU keyed by token, audience and `jti`; one can be added when a consumer exchanges often enough to need it.

## Verification

Feature `verify` checks tokens a service *receives*, and is deliberately narrow because the known JWT attacks are algorithm and key confusion.

```rust
let ctx = Context::from_env()?;
let oidc = OidcClient::new(&ctx)?;
let token = bearer_token(&headers)?;          // Authorization: Bearer …
let claims = oidc.verify(token.clone())       // team, project and env from ctx
    .owner_id("team_1")
    .await?;                                  // verified Claims
let caller = oidc.identity(token).await?;     // stable digest, safe to log
```

`oidc.verify(token)` returns the verified `Claims`. Steps 1–4 and the audience check are [[architecture#Crates#vercel-jwt]]'s, given Vercel's key set URL and a scoped issuer; vercel-oidc adds the rest:

1. The header must say `RS256` and name a `kid`; `crit` is rejected. The token's own `alg` never selects a verifier, so `none` and HMAC confusion cannot happen.
2. The key is the RSA key Vercel publishes under that `kid` at `<oidc_url>/.well-known/jwks` (default `https://oidc.vercel.com`), fetched with the context's pool; no other key is tried, and the URL never comes from the token. The signature is checked with the TLS provider's crypto (aws-lc-rs, else ring).
3. Only then is the payload read: `exp` is required; `exp`, `nbf` and `iat` are checked with a 60 s leeway (`leeway`).
4. The issuer is pinned to `https://oidc.vercel.com` or `https://oidc.vercel.com/<team>`, so a lookalike host never matches. A custom `oidc_url` changes where keys are fetched, never which issuers are accepted.
5. `aud` must contain an expected audience (default `https://vercel.com/<team>`, below); `project_id` and `environment` must match their expectations (default the context's `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV`, else `VERCEL_ENV`), and `owner_id` when given.

- Without an audience check, a token the project sent to any other service (another audience from `exchange`) could be replayed here, so the audience is always checked unless `Expect::Any` says otherwise.
- The default audience is `https://vercel.com/<owner>`, the audience Vercel gives tokens minted for a team's deployments, with `owner` (the team slug) read unverified from the context's own OIDC token (`ctx.oidc_token()`). No environment variable or documented header carries the slug. The fixed prefix means even a spoofed own token (a client-set `x-vercel-oidc-token` off Vercel) can only name another team, whose tokens never carry this project's `project_id`.
- Services that receive tokens exchanged for their own audience pass it with `.audience(..)`.
- Verification fails closed before any key is fetched when the audience, project or environment is neither given nor known; without an own token naming an `owner`, the audience is unknown. A lookup of the own token that fails for now (a local refresh) is `Error::Core`, not `Verification`, so the server does not answer 401.
- `Expect::Any` accepts any project only together with an expected owner or a specific audience given with `.audience(..)`, so a token from any Vercel project cannot pass. The default audience does not count: its own token is not verified, and off Vercel a client can set `x-vercel-oidc-token`.
- Keys are trusted for 10 minutes. An unknown `kid` triggers a refetch, so rotations are picked up at once, but a fetch that fails or still lacks the key throttles fetching for 30 s. Concurrent misses share one fetch: a `tokio::sync::Mutex` is held across it, and callers that waited check the cache again before fetching ([[api-design#Rust Idioms]]); the cached key set is an `Arc` behind a `std::sync::Mutex`. The key set is capped at 512 KiB.
- A rejected token is `Error::Verification` (`is_verification()`): the server answers 401. That includes a `kid` missing from a key set that was fetched, and a key published under it that is not an RS256 RSA key.
- A key set that cannot be fetched or read is `Error::KeysUnavailable` (`is_keys_unavailable()`), never `Verification`, also for lookups during the throttle that follows: the token may be valid, so the server answers 503. Keys whose 10 minutes are up are not used while a refetch fails.
- Passport tokens are not accepted. They share the signing key, so keeping them apart needs `typ == "passport"` and their own claim shape; Passport verification can be added as its own request when a consumer needs it.

`oidc.identity(token)` verifies signature, issuer and time only, and returns the SHA-256 (hex) of canonical JSON over `aud` (sorted), `environment`, `iss`, `owner_id`, `project_id` and `sub` (`null` when absent), with sorted keys, compact separators and non-ASCII escaped as `\uXXXX`. Every Vercel SDK computes the same digest, so identity-scoped state can be shared; it is not an authorization check.

`bearer_token(&headers)` takes the token from `Authorization: Bearer …`: the scheme is case-insensitive, any whitespace separates it, and an empty credential is rejected.

`Claims` has accessors for `iss`, `sub`, `aud` (a string or an array), `exp`, `iat`, `nbf`, `owner`, `owner_id`, `project`, `project_id` and `environment`, plus every other claim in `extra`. It is only built from verified tokens: there is no unverified decode.
