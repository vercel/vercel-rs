# OIDC

The shared `vercel-oidc` crate: the Vercel OIDC token chain, ported from vercel-py's `vercel-oidc` for every service crate that needs them.

Status: implemented ([[architecture#Crates#vercel-oidc]]). Vercel Flags is the first consumer; Sandbox ([[sandbox#Wire Protocol#Credentials]]) and later crates reuse it.

## Other SDKs

Both other languages ship OIDC as its own package that product SDKs depend on: `@vercel/oidc` and vercel-py's `vercel-oidc`. Product keys (`FLAGS`, `BLOB_READ_WRITE_TOKEN`) stay in the product SDKs.

The TypeScript reference read is `github.com/vercel/vercel` `packages/oidc` at `84878e5`.

## Token Chain

The order used to find the deployment's OIDC token, following vercel-py; claims are decoded but not verified.

1. The request's `x-vercel-oidc-token` header, used as is while unexpired. Rust passes headers explicitly ([[api-design#Rust Idioms]]); `OidcTokenProvider::observe` records a header seen outside token resolution.
2. The most recent valid token seen, kept per `OidcTokenProvider` value (no global state).
3. `VERCEL_OIDC_TOKEN`, set in builds and by `vercel env pull`.
4. The file named by `VERCEL_OIDC_TOKEN_FILE` (`OidcTokenProviderBuilder::token_file` overrides it), re-read 60 s before its token expires and at most every 30 s after a failed read; between re-reads its last token is served.
5. Local refresh, only next to a `.vercel/project.json` ([[oidc#Local Refresh]]).

As in vercel-py, tokens from steps 2 and 3 with less than 15 minutes left yield to steps 4 and 5. Only missing credentials (including a rejected CLI login) become vercel-core's `MissingCredentials`; other refresh failures stay retryable.

### Differences From vercel-py

Deliberate differences, so they are not "fixed" back to Python's behaviour.

- A valid request header is used as is; Python returns a cached token instead when it outlives the header. Claims are unverified, so under Python's rule a forged far-future `exp` would stick; the remembered token is the latest seen, not the longest-lived.
- A token with less than 15 minutes left is still served while valid when steps 4 and 5 have nothing, and a failed refresh falls back to it; Python raises.
- A minted token is kept in memory, never written to `os.environ` (`set_var` is `unsafe`), and the cache file is created `0600` rather than chmod-ed after the write.
- Not ported yet: `get_credentials()` (token, project and team; Sandbox will add it), token verification (`verify_vercel_oidc_token`, JWKS) and a blocking API.

## Local Refresh

Outside Vercel a token is minted from the developer's CLI login, as vercel-py does, so `vercel link` and `vercel login` are the only setup.

1. Project and team come from `.vercel/project.json` (`projectId`, `orgId`), walking up from the current directory; ids that are not plain names are ignored.
2. A cached token in `<data dir>/com.vercel.token/<projectId>.json`, the cache the other SDKs share, is used until 15 minutes before it expires, and after that only if minting fails (then not again for 30 s).
3. Otherwise the CLI's `auth.json` token mints one with `POST https://api.vercel.com/v1/projects/<id>/token?source=vercel-oidc-refresh&teamId=<team>`. The result is written to a new `0600` file in a `0700` directory and renamed into place.

It never runs the `vercel` binary, never refreshes or writes CLI files and does not read the OS keyring; those cases fail with an error naming `vercel login` or `vercel env pull`. The process environment is never modified.

## Crate

`vercel-oidc` exposes the chain as a vercel-core [[crates/vercel-core/src/token.rs#TokenProvider]], plus unverified claims.

```rust
let oidc = OidcTokenProvider::from_env();
let token = oidc.token_for(&request_headers).await?;  // prefer this request's header
let claims = vercel_oidc::Claims::decode(&token)?;    // project_id, owner_id, exp
```

- `OidcTokenProvider::HEADER`, `ENV_VAR` and `TOKEN_FILE_VAR` name the header and environment variables the chain reads.
- A service composes its own order around it: Flags tries its SDK key (`FLAGS`), then `OidcTokenProvider`.
- Python's `get_credentials()` (token, project and team, falling back to `VERCEL_TOKEN`) is left for the first crate that needs project and team ids.
- Tokens stay in [[crates/vercel-core/src/token.rs#Token]]; files are read into zeroizing buffers ([[standards#Secrets Handling]]).
- Feature `local-refresh` (default on) holds the file discovery, cache and mint call, so deployed code can opt out of all filesystem access. `OidcTokenProvider::builder().http_client(..)` reuses an existing pool for minting.
