# OIDC

Vercel OIDC for applications: exchanging the deployment's OIDC token for one with another audience. Finding the token itself is core's job ([[architecture#Crates#vercel-core#Context#OIDC Token Chain]]).

`@vercel/oidc` (TypeScript) is the behavioural reference; vercel-py has no token exchange.

## OIDC Client

[[crates/vercel-oidc/src/client.rs#OidcClient]] exchanges tokens at Vercel's OIDC issuer, using its context's token and pool, as `BlobClient` does.

- `OidcClient::new(&ctx)` uses `https://oidc.vercel.com`; `OidcClient::builder(&ctx).oidc_url(url).build()` another issuer (a URL that is not a base fails as `Config`).
- Like `BlobClient`, it takes the context's pool when built, so building fails if the pool cannot be built.
- `oidc.with_context(&request_ctx)` is the client's copy for one request, so that request's `x-vercel-oidc-token` is the one exchanged.
- Errors are vercel-core's `Error` for now; the crate gets its own when it grows operations with failures of their own (token verification).

## Token Exchange

`oidc.exchange(aud)` exchanges the context's token, or one given with `.token(t)`, for one with that audience, for services that accept only their own (AWS STS, for example).

- It sends `POST <oidc_url>/~token` with `{token, aud, jti?}` and reads `{token}`, as `@vercel/oidc`'s `exchangeVercelOidcToken` does. The issuer authenticates the request by the token itself.
- The issuer accepts only an original Vercel OIDC token (audience `https://vercel.com/<owner>`, never exchanged before) and keeps its `exp`, so the exchanged token never outlives the original.
- There is no expiration buffer, as in `@vercel/oidc`'s `exchangeVercelOidcToken`: the exchanged token expires with the original, so a caller that needs one lasting a while checks the original's expiry itself.
- Transport errors, `429` and `5xx` are retried with the default `RetryPolicy`, looking the context's token up again on each attempt so a rotated one is picked up; failures that outlast the retries are `CredentialsUnavailable`, others are `Api` errors with the issuer's status and message. A success response without a non-empty `token`, or over 64 KiB, is a `Decode` error; error bodies over 64 KiB are truncated, keeping their status.
- Exchanged tokens are not cached: each call exchanges again. `@vercel/oidc` keeps an in-process LRU keyed by token, audience and `jti`; one can be added when a consumer exchanges often enough to need it.
