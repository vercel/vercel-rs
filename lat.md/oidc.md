# OIDC

The shared `vercel-oidc` crate: finds the Vercel OIDC token a service crate authenticates with, on Vercel and in local development.

Status: implemented ([[architecture#Crates#vercel-oidc]]). Vercel Flags ([[flags]]) is the first consumer; Sandbox ([[sandbox#Wire Protocol#Credentials]]) and later crates build on it, so product crates never look tokens up themselves. Product keys (`FLAGS`, `BLOB_READ_WRITE_TOKEN`) stay in the product crates.

## Token Chain

The order in which `OidcClient` looks for a token; claims are decoded but not verified, because these are tokens the process sends, not ones it accepts.

1. The `x-vercel-oidc-token` header of the request being handled, used while unexpired: given with `TokenRequest::headers`, or visible inside a [[oidc#Request Scope]].
2. The file named by `VERCEL_OIDC_TOKEN_FILE` (`OidcClientBuilder::token_file` overrides it), which some runtimes rotate in place ([[oidc#Token File]]).
3. `VERCEL_OIDC_TOKEN`, set in builds and by `vercel env pull`.
4. Local refresh, outside Vercel only ([[oidc#Local Refresh]]).

- The file comes before the environment variable because it is the source that rotates: the variable is fixed for the life of the process, so on a runtime that sets both, a fresher file token must not lose to a static one.
- An environment token with less than 15 minutes left yields to step 4 when it has one, so a long-running process picks up a fresh token in time; with nothing fresher it is still used while valid.
- `expiration_buffer` (on the builder or per request, default zero) is a hard requirement: tokens expiring sooner are skipped, so a caller can ask for one that outlives a long job.
- A token that is not a JWT has no expiry to check and is passed on as is.
- The environment, home and working directory come from one vercel-core `Env` snapshot ([[architecture#Crates#vercel-core#Environment Snapshot]]), taken when the client is built unless `OidcClientBuilder::env` supplies one, so no lookup reads process state and every path is testable without touching it.
- Through `TokenProvider`, missing credentials (including an expired, rejected or keyring CLI login) become vercel-core's `MissingCredentials`, and a failed refresh (or unavailable signing keys) becomes `CredentialsUnavailable` with the original error as its source, so callers can tell a transient failure from a permanent one.

## Request Scope

A request's header token is used for that request only, never stored on the client: off Vercel any client can send that header, and a stored one would authenticate other requests, or every later one if its `exp` were forged.

The scope is the shared [[architecture#Crates#vercel-headers]] `RequestContext` (re-exported here): `RequestContext::new(headers).scope(future)` makes the request's headers visible, through a tokio task-local, to lookups that cannot see them (an SDK client holding the `OidcClient` as a `TokenProvider`), which read `x-vercel-oidc-token` from `RequestContext::current()`. Apps scope once per request and every SDK crate sees the same headers.

Explicit `.headers()` wins over the scope. Passing values explicitly stays the default ([[api-design#Rust Idioms]]); the scope exists because `TokenProvider::token()` takes no request. `tokio::spawn` inside a scope does not inherit it: background work must be wrapped in the scope again, or it falls back to the file and environment.

## Token File

The file is read through `tokio::fs`, re-read 60 s before its token expires and at most every 30 s after a failed read or inside that final 60 s; a failed re-read keeps serving the last token while it is valid.

The platform must rotate the file no later than 60 s before the current token's `exp`: until then the token already read is served without looking at the file again.

## Local Refresh

Outside Vercel (`VERCEL` unset) a token is minted from the developer's Vercel CLI login, so `vercel link` and `vercel login` are the only setup.

1. The project and team are the builder's or request's `project`/`team` (ids or slugs), which win over `.vercel/project.json` found by walking up from `project_dir` (default: the working directory); the file fills in whichever is missing, and a project alone is enough when nothing is linked. Names that could leave the cache directory are ignored.
2. A token minted earlier by this client for the same project and team, or cached in `<data dir>/com.vercel.token/<project>.json`, is used until 15 minutes before it expires, and after that only if minting fails.
3. Otherwise the CLI's login mints one with `POST <api_url>/v1/projects/<project>/token?source=vercel-oidc-refresh&teamId=<team>` (default `https://api.vercel.com`), retried through vercel-core's policy (transport errors, 429 after `Retry-After`, 5xx). A rejected login (401/403) is not retried. Concurrent lookups share one mint (a caller that wins the flight first checks for a token minted meanwhile), and the response body is capped and wiped.
4. A failed mint pauses minting for 30 s, whether or not a cached token exists: lookups in that window get the same failure (a rejected login stays missing credentials) or the still-valid cached token, without a request. A failure about the login, the API or the network (401, 429, 5xx, transport) pauses every target; a refusal of one target's request (403, other 4xx) pauses only that project and team, so other targets still mint and never see its error.
5. The token is written to a new `0600` file in a `0700` directory and renamed into place, on the blocking pool, so another local user never gets a window to open it and readers never see a partial file.

The disk cache holds only the linked project's tokens, named by its id, which is globally unique and the name other Vercel tools share. Tokens for an explicit `project` or `team` are kept in memory, keyed by both (at most 16 targets): a slug names a project only within its team, so one file per slug could hand one team's token to another.

The CLI login is `auth.json` in the CLI's configuration directory:
- An OAuth login past its `expiresAt` fails at once with "run `vercel login`". A `--token` login has no `expiresAt` and does not expire.
- When `VERCEL_TOKEN_STORAGE` or the CLI's `config.json` (`credStorage`) selects the OS keyring (or `auto` without usable `auth.json` credentials), the error suggests `VERCEL_OIDC_TOKEN=$(vercel project token <project>)`.

It never runs the `vercel` binary, never writes the CLI's files and never modifies the process environment (`set_var` is `unsafe`).

### Directories

Both directories follow one rule each, so every Vercel tool sharing them resolves the same paths; `data_dir` and `cli_config_dir` override them.

- **Token cache** (`com.vercel.token/`): `XDG_DATA_HOME` (absolute) on every platform, else `~/Library/Application Support` (macOS), `%LOCALAPPDATA%` (Windows) or `~/.local/share`.
- **CLI configuration**: the CLI's own search, the first existing of its XDG data directories for `com.vercel.cli` (`XDG_DATA_HOME`, else `~/Library/Application Support`, `%APPDATA%\xdg.data` or `~/.local/share`, then each `XDG_DATA_DIRS` entry), the legacy `~/.now`, then the same directories for `now`; else the first candidate.

### Deferred

Each is left out on purpose, until a consumer needs it.

- Reading logins from the OS keyring and refreshing an expired OAuth login: both would mean running the CLI or rewriting its files.
- A blocking API: every consumer resolves tokens on its own runtime.
- A blocking or synchronous exchange, and persisting exchanged tokens across processes.

## Token Exchange

`oidc.token().audience(aud)` exchanges the deployment's token for one with another audience, for services that accept only their own.

- `POST <oidc_url>/~token` (default `https://oidc.vercel.com`) with `{token, aud, jti?}`, retried like the mint (transport errors, 429, 5xx); other failures keep their status.
- Exchanged tokens are cached by token, audience and `jti` until the response's `expiry`, at most 1000 of them (least recently used evicted), in a lock-free copy-on-write map; responses without `expiry` are not cached, and `skip_cache()` exchanges again.
- `expiration_buffer` holds here too: a cached token expiring within it is a miss, and a fresh one that does not outlast it is refused as missing credentials (it stays cached for callers that need less).
- The request body holds the source token, so it is written once into a buffer that never reallocates, shared by every retry and wiped when the exchange ends.
- `jti` and `skip_cache` without an audience are a configuration error.

## Credentials

`oidc.credentials()` resolves a token with the project and team it acts for, for APIs that take ids (Sandbox).

1. Explicit `token`, `project_id` and `team_id`, when all three are given.
2. Else the OIDC token (request, the token file, `VERCEL_OIDC_TOKEN`; never a local refresh). Explicit ids win; the others come as a pair from one source, `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID` when both are set, else the token's `project_id` and `owner_id` claims, so a project is never paired with another source's team.
3. Else `VERCEL_TOKEN` with `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`; anything missing is an error naming what to set.

## Verification

Feature `verify` checks tokens a service *receives*, and is deliberately narrow because the known JWT attacks are algorithm and key confusion.

`oidc.verify(token)` returns the verified `Claims`:

1. The header must say `RS256` and name a `kid`; `crit` is rejected. The token's own `alg` never selects a verifier, so `none` and HMAC confusion cannot happen.
2. The key is the RSA key Vercel publishes under that `kid` at `<oidc_url>/.well-known/jwks` (default `https://oidc.vercel.com`); no other key is tried, and the URL never comes from the token. The signature is checked with the TLS provider's crypto (aws-lc-rs, else ring), so no crates are added.
3. Only then is the payload read: `exp` is required; `exp`, `nbf` and `iat` are checked with a 60 s leeway (`leeway`).
4. The issuer is pinned to `https://oidc.vercel.com` or `https://oidc.vercel.com/<team>`, so a lookalike host never matches.
5. `aud` must contain an expected audience when any is given; `project_id` and `environment` must match their expectations (default `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV`/`VERCEL_ENV`), and `owner_id` when given.

- Verification fails closed before any request when the expected project or environment is unknown.
- `Expect::Any` accepts any project only together with an expected owner or audience, so a token from any Vercel project cannot pass.
- Keys are trusted for 10 minutes. An unknown `kid` triggers a refetch, so rotations are picked up at once, but a fetch that fails or still lacks the key throttles fetching for 30 s. Concurrent misses share one fetch; the key set is capped at 512 KiB.
- A key set that cannot be fetched or read is `Error::KeysUnavailable`, never `Verification`, also for lookups during the throttle that follows: the token may be valid, so a server answers 503 rather than 401. `Error::is_transient` tells such failures from permanent ones.
- Passport tokens are not accepted. They share the signing key, so keeping them apart needs `typ == "passport"` and their own claim shape; Passport verification can be added as its own request when a consumer needs it.

`oidc.identity(token)` verifies signature, issuer and time only, and returns the SHA-256 (hex) of canonical JSON over `aud` (sorted), `environment`, `iss`, `owner_id`, `project_id` and `sub` (`null` when absent), with sorted keys, compact separators and non-ASCII escaped as `\uXXXX`. Every Vercel SDK computes the same digest, so identity-scoped state can be shared; it is not an authorization check.

`bearer_token(&headers)` takes the token from `Authorization: Bearer …`: the scheme is case-insensitive, any whitespace separates it, and an empty credential is rejected.

## Crate

`vercel-oidc` exposes `OidcClient` (also a vercel-core [[crates/vercel-core/src/token.rs#TokenProvider]]), `RequestContext` and the unverified `Claims`.

```rust
let oidc = OidcClient::from_env()?;                         // reads the environment once
let oidc = OidcClient::builder().env(env.clone()).build()?; // or shares the app's `Env`
let token = oidc.token().headers(&request_headers).await?;  // prefer this request's token
let claims = Claims::decode(&token)?;                       // iss, sub, aud, exp, project_id, …

let oidc = OidcClient::builder()
    .project("my-project").team("my-team")                 // instead of `vercel link`
    .expiration_buffer(Duration::from_secs(300))
    .build()?;
```

- `OidcClient::HEADER`, `ENV_VAR` and `TOKEN_FILE_VAR` name the header and environment variables the chain reads.
- `Claims` has accessors for `iss`, `sub`, `aud` (a string or an array), `exp`, `iat`, `nbf`, `owner`, `owner_id`, `project`, `project_id` and `environment`, plus every other claim in `extra`.
- Tokens stay in [[crates/vercel-core/src/token.rs#Token]]; files and responses are read into zeroizing buffers ([[standards#Secrets Handling]]).
- Feature `local-refresh` (default on) holds the project discovery, cache and mint call, so deployed code can leave out all of it. Feature `verify` (opt-in) holds verification and identities.
- TLS, `compression` (default on), `http2`, `hickory-dns` and `system-proxy` are forwarded to vercel-core, as in vercel-blob.
