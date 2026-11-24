# Sandbox

Planning notes for a future `vercel-sandbox` crate: wire behaviour distilled from the TypeScript and Python Sandbox SDKs, their divergences, and a proposed Rust shape.

Status: research only. No crate exists yet; nothing here is implemented. Wire facts below were read from source and must be re-verified against the reference SDKs when implementation starts.

## Reference SDKs

The two implementations studied, with the exact revisions read, so later diffs can be checked against them.

- TypeScript: `@vercel/sandbox` 3.8.0, `github.com/vercel/sandbox` `packages/vercel-sandbox` at `cf5a69f` (2026-10-16). About 10k lines; `src/api-client/` holds the wire layer, `sandbox.ts`/`session.ts`/`command.ts` the public API.
- Python: `vercel-sandbox` 0.7.0 in `vercel-py` `src/vercel-sandbox` at `7b26c0b` (2026-09-29). About 27k lines incl. tests; `_internal/api_client.py` is the wire layer, `async_runtime.py`/`sync_runtime.py` the public API.
- The TS repo also ships `@vercel/sandbox-mock` (a just-bash-backed fake) and the `sandbox` CLI, whose `interactive-shell.ts` is the reference PTY client.

## Domain Model

A sandbox is a named, persistent Firecracker microVM configuration; each boot of it is a session. Commands, files and network policy act on a session; config acts on the sandbox.

- **Sandbox**: named config (image, resources, ports, env, tags, network policy, mounts, region, snapshot retention, `persistent`). `currentSessionId`, `currentSnapshotId`, status. Persists across stops.
- **Session**: one running VM. Has `cwd` (default `/vercel/sandbox`), `timeout`, status (`pending`, `running`, `stopping`, `stopped`, `failed`, `aborted`, `snapshotting`), usage counters, `routes`.
- **Route**: `{port, subdomain, url}`; a port's public domain is `https://{subdomain}.vercel.run`.
- **Command**: a process in a session: id, name, args, cwd, `exitCode` (null while running), `startedAt`, `durationMs`.
- **Snapshot**: a filesystem image of a stopped session; can seed new sandboxes; has expiry and a parent tree.
- **Drive**: a named persistent volume in one project and region, mounted read-write (one sandbox at a time) or as a read-only `snapshot`.

## Wire Protocol

JSON over HTTPS against `https://vercel.com/api` with `Authorization: Bearer`. Every request carries `teamId` as a query parameter; times are epoch milliseconds and durations milliseconds.

### Endpoints

All endpoints the SDKs call, grouped by resource. `{s}` is a session id, `{c}` a command id, `{name}` a URL-encoded sandbox or drive name.

| Operation | Method and path | Notes |
|---|---|---|
| Create sandbox | `POST /v3/sandboxes` | body has `projectId`; `/v2/sandboxes` only for deprecated `runtime` |
| Get / resume sandbox | `GET /v2/sandboxes/{name}?projectId=&resume=` | returns sandbox, session, routes, `resumed` |
| List sandboxes | `GET /v2/sandboxes?project=&limit=&cursor=&sortBy=&sortOrder=&namePrefix=&tags=k:v` | one tag filter only |
| Update sandbox | `PATCH /v2/sandboxes/{name}?projectId=` | applies to next session; `networkId: null` detaches |
| Delete sandbox | `DELETE /v2/sandboxes/{name}?projectId=&deleteOrphanSnapshots=true` | |
| Fork sandbox | `POST /v2/sandboxes/{name}/fork?projectId=` | body fields override inherited config; mounts never inherited |
| Get session | `GET /v2/sandboxes/sessions/{s}` | |
| List sessions | `GET /v2/sandboxes/sessions?project=&name=&limit=&cursor=&sortOrder=` | |
| Stop session | `POST /v2/sandboxes/sessions/{s}/stop` | may return updated sandbox and auto snapshot |
| Extend timeout | `POST /v2/sandboxes/sessions/{s}/extend-timeout` | `{duration}` |
| Network policy | `POST /v2/sandboxes/sessions/{s}/network-policy` | live session only |
| Snapshot session | `POST /v2/sandboxes/sessions/{s}/snapshot` | optional `{expiration}`; stops the session |
| Run command | `POST /v2/sandboxes/sessions/{s}/cmd` | see [[sandbox#Wire Protocol#Commands]] |
| Get command | `GET /v2/sandboxes/sessions/{s}/cmd/{c}?wait=true` | long-poll until exit |
| Command logs | `GET /v2/sandboxes/sessions/{s}/cmd/{c}/logs` | NDJSON |
| Kill command | `POST /v2/sandboxes/sessions/{s}/cmd/{c}/kill` | `{signal: <number>}`, default SIGTERM |
| Write stdin | `POST /v2/sandboxes/sessions/{s}/cmd/{c}/stdin` | TS only |
| Open PTY | `POST /v2/sandboxes/sessions/{s}/interactive` | returns `{url, token}` |
| mkdir | `POST /v2/sandboxes/sessions/{s}/fs/mkdir` | `{path, cwd}` |
| Read file | `POST /v2/sandboxes/sessions/{s}/fs/read` | `{path, cwd}` |
| Write files | `POST /v2/sandboxes/sessions/{s}/fs/write` | gzip tar body |
| List / get / delete snapshot | `GET /v2/sandboxes/snapshots?project=&name=…`, `GET`/`DELETE /v2/sandboxes/snapshots/{id}` | |
| Snapshot tree | `GET /v2/sandboxes/snapshots/tree?project=&snapshotId=&limit=&sortOrder=` | `asc` descendants, `desc` ancestors |
| Drives | `GET /v2/sandboxes/drives?projectId=…`, `GET`/`POST`/`DELETE /v2/sandboxes/drives/{name}`, `POST …/{name}/fork` | `POST` is get-or-create |

Project scoping is inconsistent on the wire and must be copied exactly: list endpoints for sandboxes, sessions, snapshots and the tree use `project=`; drive listing and per-resource calls use `projectId=`; create and drive get-or-create put `projectId` in the body.

Responses decode with unknown fields tolerated (sessions are passed through). Mount modes decode legacy `read-only` as `snapshot` and a missing mode as `read-write`.

### Commands

Commands start with one `POST …/cmd`; `wait: true` turns the response into an NDJSON stream of the command record, interleaved output, and the finished record.

- Body: `command`, `args`, `cwd`, `env`, `sudo`, optional `wait`, `logs`, `attachStdin`, and `timeout` (ms; the sandbox SIGKILLs on expiry, detached or not).
- Detached (`wait` absent): plain JSON `{command}`. Output is then read from the logs endpoint and the exit from `GET …/cmd/{c}?wait=true`.
- Streamed (`wait: true, logs: true`): `content-type: application/x-ndjson`. First line `{command}` (exit code null), then `{stream: "stdout"|"stderr", data}` lines, then `{command}` with the exit code. `{stream: "error", data: {code, message}}` is an in-band failure.
- Output `data` is a UTF-8 string, not bytes; binary output is not representable on this channel.
- Interrupted streams: TS falls back to the logs endpoint (skipping already delivered characters per stream) and then `GET …?wait=true`. The logs stream itself reconnects up to 3 times with 200 ms × 2ⁿ backoff. Python fails instead.
- Stdin (TS): `{data: base64, offset?, close?}` returns `{command, bytesWritten}`. With `offset` a write is resendable; it retries up to 5 times with 400 ms × 2ⁿ, treats 504 bodies' `error.bytesWritten` (or a probe with `{}`) as progress, and a 404 after a lost close as success.

### Files

Writes upload a gzip-compressed tar extracted at `/`; reads return the raw bytes. Relative paths resolve against the session `cwd` before archiving.

- Write: `content-type: application/gzip`, `x-cwd: /`. Python writes PAX headers with mode `0o644` by default, uid/gid 0, mtime 0, and streams 64 KiB chunks with declared sizes.
- Read: `404` means the file is missing; any non-`application/octet-stream` response is an error, never file content.
- Everything else (stat, readdir, exists, rm, rename, recursive mkdir) is implemented client-side by running `stat`, `find`, `ls`, `test`, `rm`, `mv` commands and parsing their output.

### Interactive PTY

A PTY is a WebSocket to a controller URL. Both the TS CLI and the Python SDK speak the same small protocol.

1. `POST …/interactive` → `{url, token}`.
2. Poll `GET https://{host}/health` until ready (Python: 5 attempts, 100 ms backoff).
3. Connect to `{url}?token={token}`.
4. Send text `{type: "start", command, args, env: ["K=V", …], cwd, cols, rows}`. `sudo` prepends `sudo` to argv; `TERM` defaults to `xterm-256color`.
5. Binary frames carry terminal bytes both ways. Text `{type: "resize", cols, rows}` resizes. Server text `{type: "exit", code?}` ends the session; a missing `code` means 0. Non-JSON text frames are terminal output.

A connection closing before `exit`, even cleanly, is a failure, not an end of stream (Python, commit `7b26c0b`).

### Errors And Lifecycle

Errors use Vercel's `{"error": {"code", "message"}}` body, which [[crates/vercel-core/src/error.rs#ApiError]] already parses. A few codes drive SDK behaviour rather than being surfaced.

- `410` or code `sandbox_stopped`, and `422` with `sandbox_stopping` or `sandbox_snapshotting`: the session is gone. Sandbox-level operations resume (`GET /v2/sandboxes/{name}?resume=true`) and replay once; concurrent callers share one resume. An `onResume` hook runs when the response says `resumed`.
- `410` `snapshot_not_found` on get: get-or-create deletes the stale sandbox (tolerating 404) and creates it again. `404` on get: create.
- `409` `drive_attached`: a read-write drive is mounted elsewhere.
- File reads use `not_found`, `path_not_found`, `file_not_found`, `ENOENT`.

### Retries And Timeouts

The TypeScript client retries; the Python client does not. Streams and long-polls must not have a total timeout.

- TS default: 2 retries, 400 ms base, factor 2 with jitter, on network errors, 5xx and 429. `Retry-After` up to 20 s is honoured; longer bails. The last response is returned when retries run out. This applies to non-idempotent POSTs too.
- TS exceptions: streamed `cmd` is never retried; `GET …/cmd/{c}` gets its own 2 retries; stdin uses the scheme in [[sandbox#Wire Protocol#Commands]].
- Timeouts: TS disables body timeouts for log streaming. Python uses no timeout for streamed commands and a 5-minute default `file_transfer_timeout` for file transfers.

### Credentials

Both SDKs need a token plus team and project ids, resolved in different orders. This is the main dependency the Blob milestone did not have.

- TS: explicit `{token, teamId, projectId}` (all or none) → `VERCEL_OIDC_TOKEN` via `@vercel/oidc` (refreshed 5 minutes before expiry) → interactive OAuth device login when on a TTY outside CI/production.
- Python: explicit → OIDC from the request context or env → `VERCEL_TOKEN` + `VERCEL_PROJECT_ID` + `VERCEL_TEAM_ID`.
- Team and project come from the unverified JWT payload: `owner_id` and `project_id`.
- `VERCEL_REGION` sets the default region in Python; the server default is `iad1`.

## SDK Divergences

Behaviour where the two SDKs disagree, so the Rust crate makes a deliberate choice for each instead of inheriting one by accident.

| Topic | TypeScript | Python |
|---|---|---|
| Create / fork return | as soon as the API responds | polls every 0.5 s until `running`; `stopped`/`failed`/`aborted` raise |
| Scope cleanup | `await using` stops the sandbox | context exit stops, then destroys with orphan snapshots by default |
| `getOrCreate` resume default | `false` | `true` |
| Process API | `runCommand` → `CommandFinished` or detached `Command` | `subprocess`-like `run_process` / `create_process` → `Process` |
| Stdin | supported, offset-resumable | not supported |
| PTY | returns `{url, token}` only | full WebSocket client with a byte stream |
| Filesystem | Node `fs/promises` clone over commands | pathlib-style API plus streaming open/batch writes |
| Users and groups | `createUser`, `asUser`, groups via `useradd` etc. | absent |
| HTTP retries | yes | no |
| Extras | Workflow serde, `defineSandboxProxy` JWT verifier, OAuth login | standalone vs session-scoped clients, sync mirror |

## Proposed Crate

A `vercel-sandbox` service crate depending on vercel-core, following [[api-design]] and [[runtime]]: one async implementation, builders ending in `.send()`, a `blocking` mirror later.

### Shape

Indicative API, to be refined before implementation. Names follow Vercel's terms; behaviour follows the wire protocol above.

```rust
let client = SandboxClient::new(&ctx)?;             // the app's Context: OIDC or token + team + project
let sbx = client.create().image("node:24").port(3000).send().await?;

let out = sbx.command("npm").args(["test"]).output().await?;   // exit code + captured stdout/stderr
let child = sbx.command("npm").args(["run", "dev"]).spawn().await?;
let mut logs = child.logs();                         // Stream<Item = Result<LogLine>>
child.kill(Signal::Term).await?;

sbx.write_files().file("src/main.rs", body).mode(0o755).send().await?;
let file = sbx.read_file("/etc/hostname").send().await?;       // Option<streaming body>
let url = sbx.domain(3000)?;
sbx.stop().send().await?;
```

- `SandboxClient`: `Clone + Send + Sync`, owns the pool and a credentials provider; `create`, `fork`, `get`, `get_or_create`, `list` (paged `Stream`), `snapshot(id)`, `drive(name)`.
- `Sandbox`: a handle by name with auto-resume; `Session`: pinned to one session id, never auto-resumes (Python's explicit `session()` boundary).
- `Command` builder (`std::process::Command`-like: `arg`, `args`, `env`, `current_dir`, `sudo`, `timeout`) with `output()`, `status()` and `spawn()`; the builder also implements `IntoFuture`.
- Typed `NetworkPolicy` enum (`AllowAll`, `DenyAll`, `Custom { allow, subnets }` with per-domain rules), typed `Source` (`Git`, `Tarball`, `Snapshot`), `Resources`, `Mount`.
- One `#[non_exhaustive]` `Error` with predicates such as `is_not_found()`, `is_sandbox_stopped()`, `is_snapshot_not_found()`; in-band stream errors as their own variant.

### Dependencies

New dependencies the crate would need, each subject to [[build-speed]] and [[portability]].

- Gzip tar writer: `flate2` (already a dev-dep, pure-Rust backend) plus either the `tar` crate or a small hand-written PAX/ustar header writer; streaming is required, so entries need declared sizes.
- Base64 for stdin and JWT payloads: `base64`, or a tiny local decoder.
- NDJSON: a line splitter over `bytes_stream()` plus `serde_json`; no new crate.
- PTY (feature `pty`): a WebSocket client such as `tokio-tungstenite` on rustls, wired to vercel-core's TLS config.
- Auto-resume shares the current session between clones; [[api-design#Rust Idioms]] allows only short critical sections, never locks held across `.await`, so this needs `&mut self` adoption or a single-flight design.

### Phases

A staged plan so each milestone ships something usable and testable against a scripted local server, like vercel-blob's wire tests.

1. **Credentials**: a credentials provider (token, team, project) with JWT claim decoding and the Python env fallback, probably in vercel-core or a new vercel-oidc crate; OIDC refresh may follow.
2. **Lifecycle**: create (v3), get, get-or-create, fork, list, update, delete, stop, extend timeout, network policy, routes and `domain()`, snapshots, resume-and-replay.
3. **Commands and files**: streamed and detached commands, logs with reconnect, wait, kill; `write_files` (streaming tar.gz), `read_file` (streaming, `Option`), `mkdir`, download to path.
4. **Extended**: stdin with offsets, drives and mounts, snapshot tree, sessions listing, command-backed filesystem helpers (`exists`, `metadata`, `read_dir`, `remove`, `rename`).
5. **PTY and blocking**: the WebSocket PTY behind `pty`, then the `blocking` mirror per [[runtime#Blocking API]].

Out of scope unless asked: OAuth device login, Workflow serde, the proxy JWT verifier (would need JWKS and JWT verification), users/groups helpers, a mock crate.

### Open Questions

Decisions to settle before writing code; each changes either the public API or observable behaviour.

- Should create and fork wait for `running` (Python) or return immediately (TS)? Waiting by default, with an opt-out, seems the safer Rust default.
- Should non-idempotent POSTs be retried on 5xx and connection errors as TS does, or only idempotent calls?
- Credential order: which wins when both an OIDC token and `VERCEL_TOKEN` are set, and does credentials resolution live in vercel-core or a separate oidc crate?
- How is the auto-resuming `Sandbox` shared across tasks without locks, and is resume dedup across clones required?
- Is output text-only (`String`, as the wire is) or exposed as `Bytes` for symmetry with file reads?
- Is the `vercel-sandbox` crate name (and `vercel_sandbox`) free on crates.io, or does it need an interim name?
