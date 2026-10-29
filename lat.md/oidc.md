# OIDC

vercel-oidc resolves a deployment's own Vercel OIDC token, exchanges it for a custom audience, and verifies tokens presented by others. Every operation goes through an [[crates/vercel-oidc/src/client.rs#OidcClient]], which owns the caches the operations share.

## Client

One client per application, shared by cloning: it holds the connection pool, the [[env#Configuration As A Value|Env]] it reads, and three caches (signing keys, exchanged tokens, a token refreshed in development).

- Built by [[crates/vercel-oidc/src/client.rs#OidcClientBuilder]] or `OidcClient::from_env()`, which snapshots the process with `Env::from_env`. Building never fails for a missing token: tokens are resolved per call.
- Endpoints: `api_url` (default `https://api.vercel.com`, for development refresh) and `oidc_url` (default `https://oidc.vercel.com`, for exchange and signing keys). Overriding `oidc_url` never changes the accepted issuer ([[oidc#Verification#Issuer]]).
- Refresh and exchange requests retry transport failures, 429 and 5xx through [[crates/vercel-core/src/retry.rs#RetryPolicy#run]]; signing-key fetches make one attempt with a 10 s timeout. Response bodies are capped at 1 MiB and wiped after use.
- It implements [[crates/vercel-core/src/token.rs#TokenProvider]], resolving the deployment's token with the client's defaults, so other SDK clients can authenticate with it. Its errors become missing-credentials core errors with the same message.
- Request builders live in `ops` (`TokenRequest`, `ExchangeRequest`, `VerifyRequest`, `IdentityRequest`); each has `send()` and `IntoFuture`, and every future is `Send + 'static`.

## Token Sources

`client.token()` returns the deployment's token from the first source that has one; see [[crates/vercel-oidc/src/source.rs#TokenRequest]].

1. The `x-vercel-oidc-token` request header: from `.headers(&map)`, else the current [[headers#Request Scope|RequestContext]]. The context is read when the future first runs, so awaiting inside the scope is enough. Explicit headers without the header skip the context.
2. The file named by `VERCEL_OIDC_TOKEN_FILE`, read on every call because its content rotates, and trimmed. An unreadable or empty file is an error rather than a fallback.
3. The token refreshed by an earlier call of this client, while unexpired, else `VERCEL_OIDC_TOKEN`.

A token that is missing, or whose `exp` (decoded without verification) falls within the expiration buffer (default zero), triggers [[oidc#Development Refresh]]. A token without `exp` counts as expired; one that is not a JWT is an error. When nothing was found and the refresh fails too, the error states both reasons. With `.audience(..)` the result is then exchanged ([[oidc#Token Exchange]]).

`ambient_token(&headers, &env)` is the synchronous header-or-variable lookup without file, refresh or exchange; `decode_unverified` reads claims of a token the caller already trusts.

## Development Refresh

Locally, after `vercel link` and `vercel login`, a fresh token is requested for the linked project with the Vercel CLI's own access token.

- Project and team: explicit values (request, then client) win; `.vercel/project.json` fills the rest (`projectId`, `orgId`), found by walking up from `project_dir` or the current directory to the first directory containing `.vercel`. An explicit project alone is enough when nothing is linked.
- A token stored by an earlier refresh, `<data dir>/com.vercel.token/<projectId>.json` as `{"token": ...}`, is reused while it is outside the expiration buffer. The data dir is `XDG_DATA_HOME`, else `~/Library/Application Support` (macOS), `~/.local/share` (other Unix) or `LOCALAPPDATA` (Windows).
- Otherwise the CLI token comes from `auth.json` in the CLI configuration directory: the first existing of `<data>/com.vercel.cli` for the XDG data home (platform default on macOS and Windows: `%APPDATA%\xdg.data`) and each `XDG_DATA_DIRS` entry, then `~/.now`, then the same data dirs with `now`; else the first candidate. It is used while `expiresAt` is absent (a `--token` login) or not yet within the buffer.
- `POST {api}/v1/projects/{project}/token?source=vercel-oidc-refresh[&teamId={team}]` with the CLI token as bearer returns `{"token": ...}`. The path and query are percent-encoded.
- The token is stored atomically (temporary file, then rename) in a `0700` directory as a `0600` file on Unix, and cached in the client.
- The refreshed token is never written to the process environment, which would need `unsafe` `set_var`.

### Unsupported Logins

Two CLI states end in an actionable error instead of a refresh; supporting them is planned.

- An expired CLI access token, even with a refresh token: "run `vercel login`". Refreshing the CLI's own OAuth session would rewrite the CLI's `auth.json`.
- Credentials in the OS keyring (`VERCEL_TOKEN_STORAGE` or `credStorage` in the CLI's `config.json` set to `keyring`, or `auto` without usable `auth.json` credentials): the error suggests `VERCEL_OIDC_TOKEN=$(vercel project token <project>)`.

## Token Exchange

`client.exchange(token, audience)` mints a token for the same identity with a custom `aud`; see [[crates/vercel-oidc/src/exchange.rs#ExchangeRequest]].

- `POST {oidc}/~token` with JSON `{"token", "aud", "jti"?}` (`jti` omitted when unset) and `Accept: application/json`. A non-2xx answer's message is its `{"error": string}`, else the status line; a body without a string `token` is an error.
- The cache key is SHA-256 of the JSON array `[token, audience, jti]` (`null` for no `jti`), so raw tokens are never keys and a rotated source token yields a fresh exchange.
- Entries are cached only when the reply's `expiry` (seconds) is in the future and are dropped once it passes. At most 1000 entries; the least recently used are evicted.
- `skip_cache(true)` bypasses the lookup but still stores the fresh token.
- Lock-free: an `arc_swap::ArcSwap` map read without copying; hits bump an entry's atomic recency stamp, inserts swap in a new map.

## Verification

`client.verify(token)` authenticates an incoming token and returns its typed [[crates/vercel-oidc/src/jwt.rs#Claims]]; see [[crates/vercel-oidc/src/verify.rs#VerifyRequest]]. It is narrow by design, because JWT vulnerabilities are almost always algorithm or key confusion.

Order of checks, each failing with `Error::Verification`:

1. **Expectations, before any network.** Project from the request, the client (`expected_project_id`) or `VERCEL_PROJECT_ID`; environment likewise or `VERCEL_TARGET_ENV`, then `VERCEL_ENV`. An undetermined expectation (unset, empty string, empty list) rejects every token.
2. **Header.** `alg` must be `RS256` (it is checked, never used to choose a verifier); `kid` must be present; any `crit` header is rejected.
3. **Key and signature.** The key named by `kid` from [[oidc#Verification#Signing Keys]] verifies RSASSA-PKCS1-v1_5 SHA-256 over `header.payload`, for 2048–8192-bit keys.
4. **Time.** `exp` is required and `now < exp + leeway`; `nbf` and `iat` must not be later than `now + leeway`. The leeway defaults to 60 s.
5. **Issuer**, then **audience**: with audiences set, `aud` (string or array) must include one of them.
6. **Claims**: `environment`, `project_id`, then `owner_id` if one is expected.

[[crates/vercel-oidc/src/verify.rs#bearer_token]] extracts the token from `Authorization`: case-insensitive `Bearer`, any whitespace separator, surrounding whitespace ignored, empty credentials rejected.

### Expectations

[[crates/vercel-oidc/src/verify.rs#Expect]] says what a claim must be: `Exact(value)` (from a string), `OneOf(values)` (from a list) or `Any`.

There is no wildcard string: `"*"` matches only `"*"`. `Expect::Any` for the project additionally requires an expected owner or audience, so a token of *some* Vercel project is never sufficient.

### Issuer

The issuer is pinned to `https://oidc.vercel.com` or `https://oidc.vercel.com/<team>`, whatever `oidc_url` points at.

The team must be a non-empty `[A-Za-z0-9_-]+` slug directly after `/`, so lookalike hosts (`https://oidc.vercel.com.evil.example`), extra segments, queries and `http` are rejected.

### Signing Keys

Keys come from `{oidc}/.well-known/jwks`, a URL fixed by configuration and never derived from a token; [[crates/vercel-oidc/src/jwks.rs#JwksCache]] owns them.

- Selection is by `kid` only. A matching key whose `kty` is not `RSA`, or whose `alg` is set to anything but `RS256`, is an error; there is no fallback to other keys.
- A fetched set is trusted for 10 minutes.
- An unknown `kid` triggers a refetch, so rotations are picked up at once. A fetch that fails, or does not contain the `kid` it was started for, blocks further fetches for 30 s; known keys keep verifying meanwhile, and a failed fetch keeps serving the previous unexpired set.
- Single flight: each fetch is a generation (`ArcSwapOption` holding a `tokio::sync::OnceCell`). Concurrent callers await the same generation; a replacement is installed with compare-and-swap, so a burst of unknown `kid`s causes one request. If the fetching future is dropped, the next waiter runs the fetch.

## Identity

`client.identity(token)` returns an opaque [[crates/vercel-oidc/src/identity.rs#Identity]] that stays the same across reissued tokens of one identity, for keying identity-scoped state.

- The signature, issuer and time claims are verified first; project, environment, owner and audience are not compared, so it is not an authorization check.
- The digest is lower-case hex SHA-256 over `{"aud": sorted audiences, "environment", "iss", "owner_id", "project_id", "sub"}` as compact JSON with sorted keys, `null` for absent claims and every character outside printable ASCII escaped as `\uXXXX` (UTF-16 surrogate pairs above the BMP). This canonical form lets other implementations reproduce it. A token without `sub` is rejected.

## Crypto

RS256 and SHA-256 use the TLS crypto provider rustls already builds: `aws-lc-rs` (feature `rustls-aws-lc-rs`, default) or `ring` (`rustls-ring`), with aws-lc-rs winning when both are enabled.

Both expose the same `RsaPublicKeyComponents::verify` and `digest` APIs, so token handling compiles no extra crypto. One of the two features is required; without either the crate fails to build with a message naming them. The RustCrypto `rsa` crate was rejected: it adds a bignum stack and carries an open timing advisory for private-key operations that scanners flag.
