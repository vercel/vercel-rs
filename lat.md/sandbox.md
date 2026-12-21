# Sandbox

Vercel Sandbox: how vercel-py's SDK is built, the wire protocol it speaks, the Rust design, and the PR plan. vercel-sandbox implements lifecycle, network policies, snapshots, commands and native files so far.

Status: [[architecture#Crates#vercel-sandbox]] implements the items marked done in [[sandbox#Plan]]; everything else here is plan. Wire facts were read from source and must be re-verified against the reference SDK before each is implemented. The command facts were also checked against the live API.

## Reference SDKs

The implementations studied, with the revisions read, so later diffs can be checked against them. vercel-py is the behavioural reference.

- Python: `vercel-sandbox` 1.2.0 in `vercel-py` `src/vercel-sandbox` at `2a0503de` (2026-11-23). About 12k lines of source plus a 5k-line sync mirror and 19k lines of tests.
- TypeScript: `@vercel/sandbox` 3.8.0 at `cf5a69f` (2026-10-16), read for an earlier version of these notes and not re-read since. TypeScript-only facts below are marked and may be stale.
- Python 0.7.0, which earlier notes described, had no stdin, no retries, no users, NDJSON output and built-in Drives. All of that has changed.

## Domain Model

A sandbox is a named, persistent microVM configuration; each boot of it is a session. Commands, files and live network policy act on a session; configuration acts on the sandbox.

- **Sandbox**: named config (image, resources, ports, env, tags, network policy, mounts, region and failover regions, snapshot expiration and retention, `persistent`, expiry notification lead time), plus `currentSessionId`, `currentSnapshotId` and status. Persists across stops.
- **Session**: one running VM. Has `cwd` (default `/vercel/sandbox`), a timeout, status (`pending`, `running`, `stopping`, `stopped`, `failed`, `aborted`, `snapshotting`), `stopReason` (open enum: `requested`, `snapshot`, `timeout`, `exited`, `error`) and routes.
- **Route**: `{port, subdomain, url, system}`.
- **Command**: a process in a session: `id` (a string, not a pid), `name`, `args`, `cwd`, `sessionId`, `exitCode` (null while running), `startedAt`; a finished run stream's last record adds `durationMs`. There is no signal or termination-reason field: a command ended by a signal exits with 128 plus its number (137 after `SIGKILL`, 143 after an untrapped `SIGTERM`, observed live).
- **Snapshot**: a filesystem image taken from a session (which stops it); seeds new sandboxes; has an expiry, regions and a parent id.
- **Drive**: managed by [[drives]]; a sandbox only names Drives in its mount map.

## Python SDK Design

How vercel-py structures the SDK: a thin public surface over one async implementation, with sandbox-level handles that resume lazily and session-level handles that never do.

### Public Surface

Module functions and a standalone `SandboxClient` expose the same operations; handles returned from them carry the service and refresh themselves in place.

- **Entry points**: `create_sandbox`, `fork_sandbox`, `resume_sandbox` return single-use "operations" that are both awaitable (leave it running) and async context managers (stop on exit; create and fork also destroy with orphan snapshots by default). `get_sandbox`, `get_or_create_sandbox` (returns `(sandbox, created)`), `query_sandboxes`, `query_sessions`, `query_snapshots`, `get_snapshot`.
- **`Sandbox`**: properties mirroring the config, `current_session` (passive), `session()` (acquire, resuming if needed), `update(...)`, `stop()`, `destroy()`, `snapshot()`, `extend_execution_time_limit()`, `list_sessions()`, `list_snapshots()`, plus the execution surface below. Session-bound calls resume a stopped sandbox and replay once.
- **`SandboxRuntimeSession`**: the same execution surface pinned to one session id, with `refresh`, `stop`, `snapshot`, `extend_execution_time_limit`, `update_network_policy`. Never resumes.
- **Execution surface** (on sandbox, session and user handles): `run_command` (modelled on `subprocess.run`), `create_command` (`Popen`/`anyio.open_process`), `get_command`, `query_commands`, `open_interactive`, `.fs`, `as_user`, `create_user`.
- **`Command`**: `id`, `name`, `args`, `cwd`, `returncode`, `status`; `stdin` (anyio `ByteSendStream`), `stdout`/`stderr` (`ByteReader`, an anyio `ByteReceiveStream`); `wait`, `communicate`, `send_signal`, `terminate`, `kill`, `refresh`.
- **`SandboxFilesystem`**: pathlib-flavoured and small: `read_bytes`, `read_text`, `write_bytes`, `write_text`, `batch()`, `open()` (modes `r`, `rb`, `w`, `wb` only; no seek), `mkdir`, `exists`, `is_file`, `is_dir`, `listdir`, `remove`, `rename`. No stat, chmod, copy or symlink operations.
- **`SandboxUser`**: `run_command`, `create_command` and `.fs` executed as a Linux account.
- **Drives**: re-exported from `vercel.drives` for compatibility. The Rust crate does not re-export them.

### Internal Structure

Three layers under `_internal/`: a wire client, a service that adds multi-request behaviour, and runtimes that hold handles. The sync API drives the same coroutines over a transport that never suspends.

| Layer | Files | Responsibility |
|---|---|---|
| Wire | `api_client.py`, `retry.py`, `log_stream.py`, `pagination.py`, `state.py` | One method per endpoint, request and response models, the retry policy, CBOR stream decoding |
| Service | `service.py`, `recovery.py`, `process_stdin.py`, `streaming_archive.py`, `filesystem_write.py`, `user_core.py`, `interactive_session.py` | Wait-for-running, get-or-create, live-then-PATCH update, interrupted-run recovery, stdin protocol, tar.gz encoding, shell-script filesystem operations, user wrapping, the PTY client |
| Runtime | `async_runtime.py`, `runtime_common.py`, `byte_reader.py`, `process_output.py`, `*_filesystem_handle*.py` | Public handles, shared resume, output demultiplexing, file handles |
| Public | `__init__.py`, `client.py`, `user.py`, `protocols.py`, `models.py`, `errors.py`, `options.py` | Module functions, standalone client, input models, exception classes |

### Major Components

The parts with real logic, each of which becomes a Rust module. Everything else is request plumbing.

- **Lifecycle and resume**: create, fork and get-or-create poll until `running`. A sandbox handle deduplicates concurrent resumes behind a lock and an attempt record; waiters re-raise the owner's error or take over if the owner was cancelled.
- **Command stream**: one streamed POST carries the command record, output and the final record; a dropped stream falls back to the logs endpoint and a waiting GET, never a second POST.
- **Output readers**: one lazily opened logs stream per command, demultiplexed into per-stream unbounded buffers. Pull-based: whichever reader needs data pumps the shared stream. Cancelling the pumping reader breaks both.
- **Stdin**: an offset-acknowledged write protocol with its own retry scheme, so writes are ordered and never duplicated.
- **File transfer**: a streaming gzip tar encoder for writes, raw byte streams for reads.
- **Command-backed filesystem**: `sh -c` scripts for everything the three native endpoints do not cover.
- **Users**: no wire concept; commands are wrapped in `setpriv` and bash monitor scripts, uploads are followed by `chown`.
- **PTY**: a WebSocket client with a JSON control channel.

### Warts To Avoid

Python complexity that exists for Python reasons and should not be carried over.

- The execution surface is written three times (sandbox, session, user) plus deprecated `*_process` aliases; the shared Protocol has drifted from the real signatures.
- `on_start` callbacks exist because `run_command` has no handle; `spawn` plus `wait_with_output` replaces it.
- `PIPE`/`DEVNULL`/`STDOUT` integer sentinels, local stdout as the default sink, file objects as sinks.
- Unsized writes silently spool to a local temporary file; text modes translate newlines with the client's `os.linesep`.
- `Command.args` excludes the program name and `CompletedCommand.args` includes it.
- The detached command POST is retried on transport errors and 5xx, so a lost response can start a command twice.
- Missing paths are detected three ways: error codes for native calls, an English stderr substring for user reads, a bare exit code 1 for `listdir` and `remove`.
- Each command-backed filesystem call costs three requests (start, wait, logs); the streamed run does it in one.
- Base and user `listdir` use different scripts with different ordering.

## Wire Protocol

JSON over HTTPS against `https://vercel.com/api` with `Authorization: Bearer`. Every request carries `teamId` as a query parameter; times are epoch milliseconds and durations milliseconds.

Absent optional fields are omitted, never sent as null, except where noted. Query booleans are the strings `true` and `false`. Path values are percent-encoded as one segment. JSON calls send `content-type: application/json` even without a body. Unknown response fields are ignored.

### Endpoints

Every endpoint the Python client calls. `{s}` is a session id, `{c}` a command id, `{name}` a sandbox name; session paths are under `v2/sandboxes/sessions/{s}`.

| Operation | Method and path | Notes |
|---|---|---|
| Create | `POST v3/sandboxes` | `projectId` in the body; returns `{sandbox, session?, routes, resumed?}` |
| Get / resume | `GET v2/sandboxes/{name}?projectId=&resume=` | `resume` always sent; optional `__includeSystemRoutes` |
| List | `GET v2/sandboxes?project=&limit=&cursor=&sortBy=&sortOrder=&namePrefix=&tags=k:v` | `sortBy`: `createdAt`, `name`, `statusUpdatedAt`, `currentSnapshotId`; one tag |
| Update | `PATCH v2/sandboxes/{name}?projectId=` | applies to the next session |
| Delete | `DELETE v2/sandboxes/{name}?projectId=&deleteOrphanSnapshots=true` | flag sent only when true |
| Fork | `POST v2/sandboxes/{name}/fork?projectId=` | `mounts` always sent (default `{}`): never inherited |
| Get session | `GET …/{s}` | `{session, routes?}` |
| List sessions | `GET v2/sandboxes/sessions?project=&name=&limit=&cursor=&sortOrder=` | |
| Stop | `POST …/{s}/stop` | body `{}`; returns `{session, sandbox?}` |
| Extend timeout | `POST …/{s}/extend-timeout` | `{duration}` |
| Network policy | `POST …/{s}/network-policy` | body is the policy object; returns `{session}`; changes only that session |
| Snapshot | `POST …/{s}/snapshot` | `{expiration}` or no body; `201` with `{snapshot, session}`; see [[sandbox#Wire Protocol#Snapshots]] |
| List snapshots | `GET v2/sandboxes/snapshots?project=&name=&limit=&cursor=&sortOrder=` | by creation time, newest first unless `sortOrder=asc` |
| Get / delete snapshot | `GET` / `DELETE v2/sandboxes/snapshots/{id}` | no project; `{snapshot}` |
| Start command | `POST …/{s}/cmd` | see [[sandbox#Wire Protocol#Commands]] |
| Run command | `POST …/{s}/cmd?wait=true&logs=true` | streamed |
| Get command | `GET …/{s}/cmd/{c}?wait=true\|false` | long-poll when waiting |
| List commands | `GET …/{s}/cmd` | `{commands}`, unpaginated |
| Logs | `GET …/{s}/cmd/{c}/logs` | streamed; always replays from the first byte |
| Kill | `POST …/{s}/cmd/{c}/kill` | `{signal: <Linux number>}`; returns `{command}`; `404 command_not_found_or_exited` once it has exited |
| Stdin | `POST …/{s}/cmd/{c}/stdin` | see [[sandbox#Wire Protocol#Stdin]] |
| Open PTY | `POST …/{s}/interactive` | body `{}`; returns `{url, token}` |
| mkdir | `POST …/{s}/fs/mkdir` | `{path, cwd?, recursive}` |
| Read file | `POST …/{s}/fs/read` | `{path, cwd?}`; raw bytes back |
| Write files | `POST …/{s}/fs/write` | gzip tar body |

List endpoints scope with `project=`; per-resource calls with `projectId=`; create puts `projectId` in the body. List responses carry `pagination: {count, next, prev}`; `next` is an opaque cursor and page sizes are 1 to 50.

The `User-Agent` is `vercel-sandbox/{version}[ agent/{name}] (…)`; the agent part is dropped when `VERCEL_TELEMETRY_DISABLED` or `VERCEL_SANDBOX_TELEMETRY_DISABLED` is set.

### Sandbox Bodies

Create, fork and update share one set of camelCase fields; the client adds no defaults, so an omitted field is the server's choice.

- Create: `projectId`, `name`, `image`, `source`, `ports`, `timeout`, `resources: {vcpus?, memory?}`, `persistent`, `credentials: {npm?: true, aiGateway?: true}` (create only: Vercel-managed npm and AI Gateway credentials, no token inside the sandbox), `networkPolicy`, `networkId`, `env`, `tags`, `mounts`, `snapshotExpiration`, `keepLastSnapshots: {count, expiration?, deleteEvicted}`, `region`, `failoverRegions`, `expiryNotificationLeadTime`.
- Observed live (2026-12-10): with `credentials: {aiGateway: true}`, an unauthenticated `POST https://ai-gateway.vercel.sh/v1/chat/completions` from inside the sandbox succeeds, and without it fails with `Missing Authorization header`; `GET /v1/credits` is not authenticated either way.
- `keepLastSnapshots.count` is 1 to 10 (checked by the API only); `deleteEvicted` defaults to `true` on the server and vercel-py always sends it; a missing `expiration` falls back to `snapshotExpiration`. Sandboxes read both back under the same names.
- `source` is `{type: "git", url, depth?, revision?, username?, password?}`, `{type: "tarball", url}` or `{type: "snapshot", snapshotId}`.
- `mounts` is `{"/abs/path": {drive, mode: "read-write" | "snapshot"}}`. Client checks: at most 4, absolute canonical paths of at most 256 characters, not `/`, `/run/cell` or `/run/vercel/share`, no path an ancestor of another, each Drive once, Drives in the sandbox's project and all in one region equal to an explicit `region`.
- Fork: the same overrides plus `image`; no `projectId`, `source` or `credentials`.
- Update: no `name`, `image` or `credentials`; adds `currentSnapshotId`. `networkId` and `keepLastSnapshots` may be explicit `null` to clear; `mounts: {}` removes all mounts. The region fallback from client options does not apply.
- Update first acts on the current session: a larger timeout extends a `running` session by the difference (a 410 or `sandbox_stopping` is ignored); then a network policy is posted to the session unless it is `stopping`, `stopped`, `aborted` or `failed` (so also when `pending`, `snapshotting` or without a status), and any failure aborts before the PATCH. The PATCH carries the policy too.
- Snapshot expiration is 0 (never) or between 1 and 3650 days, in milliseconds, wherever it is sent; the API answers 400 otherwise. vercel-py checks it before sending.
- `currentSnapshotId` must name a `created` snapshot of the same project: otherwise `404 not_found` or `400 bad_request`.

#### Network Policy

The `networkPolicy` body field and the live endpoint's body: a mode, or a domain map of rules. Responses report it in a redacted shape without header or matcher values.

- Sent: `{mode: "allow-all" | "deny-all"}`, or for custom policies `{allow: {domain: [rule]}, subnets?: {allow?: [cidr], deny?: [cidr]}}` with no `mode`. A domain with `[]` is allowed without rules; domains may be wildcards (`*.vercel.com`); denied CIDRs beat everything allowed.
- A rule has exactly one of `transform: [{headers?: {name: value}}]` (non-empty), `forwardURL` (`https` only, which the API enforces with `400 bad_request`; no credentials, query or fragment), or `response: {statusCode, headers?, body?, contentType?}`, and an optional `match: {path?, method?: [..], queryString?: [kv], headers?: [kv]}`. A `kv` is `{key?, value?}`, at least one set; a matcher is one of `{exact}`, `{startsWith}`, `{regex}`. A domain's rules are tried in order and the first match wins.
- vercel-py's client checks: one rule kind; a request match with at least one dimension and no empty list; a key or a value per `kv`; status 200 to 599; no body for 204, 205, 304; `contentType` whenever there is a body; response header names unique case-insensitively and none of `connection`, `content-length`, `transfer-encoding`. Domains, CIDRs, URLs and regexes are not checked.
- Read back (`networkPolicy` on sandboxes and sessions; live, a sandbox reported only domains and CIDRs and its session also the rule summaries): `{mode: "allow-all" | "deny-all"}`, or `{mode: "custom", allowedDomains?, allowedCIDRs?, deniedCIDRs?, injectionRules?: [{domain, headerNames?, matchDimensions?}], forwardRules?: [{domain, forwardURL, matchDimensions?}], responseRules?: [{domain, statusCode, matchDimensions?}]}`. `matchDimensions` are `path`, `method`, `queryString` (or `query`) and `headers`, each once.
- vercel-py also reads `forwardingRules`, `forwardUrl`, injection `headers` (keys only; not together with `headerNames`), and the authored shape echoed back (any `allow` or `subnets` key; `allow` a domain map or a domain list). Rule domains count as allowed. Any other `mode`, including the API's legacy `default-allow` and `default-deny`, and any malformed field fail the whole response.
- Observed live (2026-12-03): `POST …/sessions/{id}/network-policy` also saves the policy on the sandbox, and answers with only `session`; on a stopped session it is `410 sandbox_stopped`. A `PATCH` does not change the running session. Rules without a `match` have no `matchDimensions`; a sandbox without a policy reports `null`.
- Observed live, enforcement: a domain that is not allowed fails at DNS; plain HTTP is reset even for allowed domains under a custom policy; a rule's domain must resolve before it applies. A forward rule appends the request's path and query to the URL's path and adds `Vercel-Forwarded-*` headers and a `Vercel-Sandbox-Oidc-Token`. The API also refuses the forward URLs, empty matches and bodies with 204 that the client does, but accepts `transform: []`.

### Snapshots

Snapshotting stops the session: the API stops it with snapshot-on-shutdown and answers once the snapshot is recorded as the sandbox's current one.

- The session must accept commands. One already being snapshotted is `422 sandbox_snapshotting`, which counts as session gone ([[sandbox#Wire Protocol#Errors And Lifecycle]]).
- A snapshot not recorded in time is `504 snapshot_timeout`: the session has stopped and the snapshot appears in listings later.
- A snapshot is `{id, sourceSessionId, status: created | deleted | failed, sizeBytes, createdAt, updatedAt, lastUsedAt, expiresAt?, region?, regions?, creationMethod?: manual | automatic, parentId?, architecture?, workloadType?}`. Without `regions`, `region` is the only one. `expiresAt` is absent when it never expires.
- `v3/…/{s}/snapshot` also exists and defaults to a 7-day expiration; vercel-py, TypeScript and Rust use v2, which observed live defaults to 30 days when neither the request nor the sandbox sets one.
- Observed live (2026-12-03): the snapshot `POST` answers `201` with the session still `snapshotting` and no `stopReason`; a fetch moments later reports it `stopped` with `stopReason: snapshot`. Snapshots took 1 to 2 seconds. `expiresAt` and `lastUsedAt` move forward whenever a session starts from the snapshot, so expiration counts from last use.
- Observed live: retention marks evicted snapshots `deleted` rather than removing them; `get` and listings still return them. A get by an id of the wrong length is `400 bad_request`, a well-formed unknown id `404 not_found`. A `Source::snapshot` sandbox does not inherit the source's snapshot settings.
- Observed live, open: `currentSnapshotId` naming another sandbox's snapshot is accepted, but every resume after it hangs until the connection times out; creating a sandbox from that snapshot works. An API problem, not yet reported to the Sandbox team.
- Deleting a snapshot that has expired or is already deleted is `400 bad_request`. `PATCH v2/sandboxes/snapshots/{id}` (region transfer, behind a flag) and `GET v2/sandboxes/snapshots/tree` are private; only TypeScript's `Snapshot.tree` calls one of them.

### Commands

A command starts with one `POST …/cmd`. Detached, the response is JSON; with `wait` and `logs` it is a CBOR Sequence of the command record, output, and the finished record.

- Body: `command`, `args`, `cwd?`, `env?`, `sudo`, `timeout?` (ms; the sandbox SIGKILLs on expiry; vercel-py rounds `kill_after` down, vercel-sandbox up to at least 1), `attachStdin?` (only `true`), and for the streamed form `wait: true, logs: true` in both body and query. There is no shell form. vercel-py always sends `sudo`, always sends `args` when detached, and sends it on a run only when given; vercel-sandbox always sends both.
- A program that does not exist is `400 executable_not_found` before any stream, on both forms.
- Streamed requests and the logs endpoint send `accept: application/vnd.vercel.sandbox.command-stream+cbor-seq` and `connection: close`; any other response content type is an error.
- The body is an RFC 8742 CBOR Sequence of two-element arrays `[type, payload]`: `1` stdout and `2` stderr with byte-string payloads (output is binary-exact), `3` an in-band error `{code, message}` (both text), `0x80` a command record (a map with text keys; `exitCode` is CBOR null while running, `startedAt` an unsigned integer). Live, the API sends definite lengths only.
- A run stream is: command record with null `exitCode`, output items, command record with the exit code and the same `id` and `sessionId`. Anything out of that order, a type other than these four, or a stream with no record is a malformed response. On the logs stream, items other than 1 to 3 are skipped.
- An in-band error, `sandbox_stopped` included, is never a lifecycle failure to resume and replay for: vercel-py's recovery looks only at error responses, since the command may have run.
- Reconnection is by per-stream byte offsets: reopen the logs endpoint, which replays everything, and drop the bytes already delivered on each stream. Two retries per interruption, reset whenever new bytes arrive; 200 ms × 2ⁿ once a body had opened.
- Transient stream failures are transport errors, a truncated item, `429`, `5xx`, and code `sandbox_stream_closed` (in band, or a `410` with that code).
- A run stream that breaks after the first command record continues from the logs endpoint and `GET …?wait=true`; the command is never posted again. A failure before the first record is returned as is, since it is unknown whether the command started.
- Nothing kills a remote command when the client goes away. A detached command runs until it exits or the session stops.
- Observed live: the logs stream delivers output as it is written (about 64 KiB per item for bulk output), ends when the command does, and replays in full for a command that has exited. A signal reaches only the command's own process: while a child it left behind holds its output open, the command stays running, its logs stay open and a waiting `GET` does not return (`sh -c 'sleep 20'` killed at once reports 137 after 20 s; with `exec sleep` at once).
- A stale response must never clear an exit code already seen.
- `sudo: true` runs `sudo <command>`, with the command as `sudo`'s child. A signal reaches `sudo`, which passes catchable ones on and stops itself for `SIGSTOP`; a `SIGKILL` or `timeout` ends only `sudo`, and the command runs on, so `kill()` waited forever (observed live 2026-12-09 on Ubuntu 26.04, Arch and Amazon Linux 2023). vercel-sandbox sends a `sudo` command as `setpriv --pdeathsig KILL -- <command> <args…>`, which every managed image has, and takes the wrapper off the `CommandInfo` it reads back, keeping the full argv in a private `wire_argv` shown by `Debug`.
- Observed live (2026-12-03), of the streamed run and long-held responses:
  - Dropping a run stream after its first record does not stop the command: a silent `sleep` and a command printing every second both ran to exit 0, with no `SIGPIPE`, `SIGHUP` or `SIGTERM`.
  - The streamed run accepts `attachStdin: true`. Stdin written through `…/stdin` appears on the run stream at once, and closing it brings the final record and a clean end.
  - The server closes any response that has sent nothing for 300 to 340 s: a bare TCP close, with no status, in-band error or partial item, and no heartbeat before it. It counts silence, not length: runs printing every 60 s, or once after 300 s, completed after 420 s. `GET …?wait=true` is cut the same way, so a long silent command needs its waits reconnected in a loop.
  - reqwest's default 30 s `TCP_USER_TIMEOUT` cut every silent response at 30 s, `output()` and `status()` included; vercel-core's pool no longer sets it ([[api-design#Connection Pools And Timeouts]]).

### Stdin

Stdin is written with offset-acknowledged POSTs, so a resend is idempotent and writes stay ordered.

- A command accepts stdin only if it was started with `attachStdin: true`; otherwise the endpoint answers `400 command_stdin_unavailable`.
- Body `{data?: base64, offset?, close?}`; response `{command?, bytesWritten?}`. An empty body is a probe for the current offset, sent before the first write.
- Data goes in 512 KiB chunks (the API caps a body at 1 MB), each with the confirmed `offset`; close is `{offset, close: true}`.
- Up to 5 retries per request with 400 ms × 2ⁿ: transport errors, `502`, `503`; `429` honours a `Retry-After` of at most 20 s; a `504` carries `error.bytesWritten` and is retried at once while that advances, giving up after 2 timeouts without progress.
- A `404`, or `400 command_stdin_unavailable`, means the process no longer reads: a broken pipe. A `404` after a close that may have applied is success.
- After a failure that may have partly applied, further writes are refused; close is still allowed.

### Files

Three native endpoints: read a file, write a tar archive, make a directory. Everything else runs a shell script through the command API.

- Read: raw bytes, streamed. Path and `cwd` are sent as given for the server to resolve.
- Write: headers `content-type: application/gzip` and `x-cwd: /`. The client resolves each path against the session `cwd`, normalises it and names the entry relative to `/`.
- Archive: gzip at the default level; ustar headers with PAX extensions for long or non-ASCII names; regular files, plus a user upload's staging directory, mode `0o644` unless given, uid and gid 0, mtime 0, the size declared up front; 512-byte padding and two zero blocks at the end; streamed in 64 KiB chunks.
- A missing path on read or mkdir is an API error whose code is `not_found`, `path_not_found`, `file_not_found` or `ENOENT`, on any status.
- Observed live (2026-12-03): a missing file on read is `404 not_found`. `mkdir` on an existing path, or with a missing parent and `recursive` false, is `400 file_error` with the OS message (`error creating directory: /tmp/t/d: File exists`, `error creating directory: No such file or directory`), from which `io_error_kind()` reads `AlreadyExists` or `NotFound`, and `is_not_found()` follows it. A write the server cannot extract (over a directory, into `/proc`) is `400 bad_request`. A fresh sandbox reported session `cwd` `/vercel`, and relative paths in reads, `mkdir` and commands resolved against it; `/vercel/sandbox` is only the client's fallback.
- Scripts run as `sh -c <script> vercel-fs-<op> <args…>` with relative paths prefixed `./`: `test -e|-f|-d`, a glob loop printing NUL-separated `name`, `kind` pairs for listing, `rm -f` or `rm -rf`, `mv`.
- Listed names that are not UTF-8 cannot be sent back, because requests are JSON.

### Users

There is no user field on the wire: a user handle wraps commands client-side and runs them with `sudo: true`.

- Usernames match `[a-z_][a-z0-9_-]{0,31}`. `getent passwd <user>` resolves the home and primary gid once per session; `id -g` gives the sandbox default gid.
- Creating an account runs a bash script with `sudo`: `useradd --create-home --home-dir /home/<u> --user-group --shell /bin/bash`, then `chown <u>:<default gid>` and `chmod 770` on the home so HTTP uploads can reach it. Exit 9 with a sentinel line means the account exists.
- Running as a user sends `command: /usr/bin/setpriv` with `--reuid`, `--regid`, `--init-groups`, an `env` prefix setting `HOME`, `USER`, `LOGNAME`, and two bash scripts that forward signals, implement the kill timer in the sandbox and relay the exit status. The wire `timeout` is not sent.
- File reads run `base64 -w 0` as the user and decode the output; uploads go through `fs/write` as the default account and are then `chown`ed, so the user's write permission is not enforced.
- TypeScript runs `sudo -u <user> -- bash -c 'cd "$1" || exit 1; shift; exec "$@"'` without `sudo: true`, and puts `env` in argv. A kill or `timeout` ends only `sudo`, leaving the command running.

### Interactive PTY

A PTY is a WebSocket to a controller URL carrying terminal bytes in binary frames and control messages as JSON text.

1. `POST …/interactive` → `{url, token}`.
2. Poll `GET https://{host}/health` up to 5 times, 100 ms × attempt; failure is ignored.
3. Connect to `{url}?token={token}`.
4. Send text `{type: "start", command, args, env: ["K=V", …], cwd, cols, rows}`. `sudo` prepends `sudo` to argv; `TERM` defaults to `xterm-256color`.
5. Binary frames carry terminal bytes both ways. Text `{type: "resize", cols, rows}` resizes. Server text `{type: "exit", code?}` ends the session; a missing `code` means 0. Text that is not such JSON is terminal output.

A connection closing before `exit`, even cleanly, is a failure. Closing the client sends no kill.

### Errors And Lifecycle

Errors use Vercel's `{"error": {"code", "message"}}` body, which [[crates/vercel-core/src/error.rs#ApiError]] already parses. A few codes drive SDK behaviour rather than being surfaced.

- Session gone: any `410` whose code is not `sandbox_stream_closed`, or code `sandbox_stopped`, `sandbox_stopping` or `sandbox_snapshotting` on any status. A sandbox-level operation resumes (`GET …?resume=true`) and replays once; concurrent callers share one resume.
- A command that has started is never replayed: lifecycle failures after its first record surface as a stream error carrying the code.
- Session-pinned handles and existing command handles never resume.
- `404` on get-or-create: create. `410 snapshot_not_found`: delete the stale sandbox (tolerating `404`) and create it again. The API also answers `400 snapshot_not_found` for a sandbox with no snapshot to resume from; every SDK returns that one.
- Create, fork and get-or-create poll `GET` every 0.5 s until `running`; `stopped`, `failed` and `aborted` are errors.

### Retries And Timeouts

Ordinary requests are retried twice on transport errors, `429` and `5xx`, mutations included, with the same policy as [[drives#Retries]]. Streams have their own rules.

- Backoff is `uniform(0.4, 0.8) × 2ⁿ` seconds; a numeric `Retry-After` on `429` is added, and one over 20 s fails at once. A malformed success is not retried.
- Not retried at the request level: the streamed run, `fs/write`, stdin (own scheme) and the logs stream (own reconnect). `GET …/cmd/{c}` is retried by its caller, which also counts truncated streams and `sandbox_stream_closed` as transient; with `wait=false` too. `fs/read` retries only until the body opens.
- The detached start is retried like any request in vercel-py; vercel-sandbox retries it only on connect failures and `429` ([[sandbox#Rust Design#Process API]]).
- Timeouts bound one attempt. Ordinary requests have no read timeout unless `request_timeout` is set; file transfers default to 5 minutes, passed to httpx as a per-operation timeout, so it bounds each wait for the connection, a write or a read rather than the whole transfer; the streamed run, logs and waiting GET have none.

### Credentials

A token plus team and project ids: vercel-core's [[architecture#Crates#vercel-core#Project Credentials]], which [[drives#Authentication]] also uses. The OIDC token with ids from the environment or its claims, else `VERCEL_TOKEN` with both ids.

Python's sandbox and Drives packages share one resolver in `vercel-oidc`. Region is omitted unless asked for; `CURRENT_REGION` opts into `VERCEL_REGION`, as in [[drives#Regions]].

## Rust Design

A `vercel-sandbox` crate on vercel-core and vercel-drives, following [[api-design]] and [[runtime]]: async only, with no blocking mirror ([[runtime#Synchronous Callers]]); process and file APIs shaped like `tokio::process` and `tokio::fs`.

### Shape

Indicative API: the lifecycle, snapshot and command calls, the stdio handles and the file calls exist. Names follow Vercel's terms and tokio's; behaviour follows the wire protocol above.

```rust
let client = SandboxClient::new(&ctx)?;
let sbx = client.create().port(3000).await?;

let out = sbx.command("npm").arg("test").output().await?;      // Output { status, stdout, stderr }
let mut child = sbx.command("npm").args(["run", "dev"]).spawn().await?;
let mut stdout = child.stdout.take();                           // Option<ChildStdout>: AsyncRead
child.kill().await?;

let fs = sbx.fs();
fs.write("src/main.rs", body).await?;
let bytes = fs.read("/etc/hostname").await?;
sbx.stop().await?;
```

- **`SandboxClient`**: `Clone + Send + Sync`, built from a `Context`; `create`, `fork`, `get`, `get_or_create`, `resume`, `list`, `session(id)`, `sessions`, `snapshot(id)`, `snapshots`, `delete_snapshot(id)`. Builders end in `.send()` and implement `IntoFuture`.
- **`Sandbox`**: a cheap-clone handle (client, name, project, and the latest `SandboxInfo`, shared by its clones). `info()`, `refresh()`, `update()`, `stop()`, `delete()`, `session()`, `current_session()`, `sessions()`, `extend_execution_time_limit()`, `snapshot()`, `snapshots()`.
- **`Session`**: pinned to one session id; never resumes. `info()`, `refresh()`, `stop()`, `extend_execution_time_limit()`, `update_network_policy()`, `snapshot()`, and the same `command`, `child`, `children` and `fs` surface as `Sandbox`; later `user`.
- **One execution core**: `Sandbox` and `Session` each wrap an internal `Target` (resuming or pinned) that `Command` holds, so the surface is written once; `User` will add a user-wrapping target; `Fs` holds one too.
- **No scope cleanup**: Rust has no async drop and [[runtime#Runtime Compatibility Rules]] forbids hidden spawns, so nothing stops or deletes a sandbox on drop; callers call `stop()` and `delete()`.
- **Mounts** take [[crates/vercel-drives/src/types.rs#DriveMount]]; regions are vercel-core's `Region`, re-exported as `vercel_sandbox::Region` and shared with vercel-drives. The Drives crate is re-exported as `vercel_sandbox::vercel_drives`, its items and Drive operations are not.
- **Errors**: one `#[non_exhaustive]` `Error` with `is_not_found()`, `is_session_gone()`, `code()`, `status()`. Streams add `Stream { code, message }` (an in-band record; `code()` sees it, `is_session_gone()` does not), `Truncated` (ended mid-item or before the last record) and `Interrupted { command_id, session_id, source }` (`code()`, `status()` and `is_timeout()` see through it); stdin adds `BrokenPipe { message, source }` (`is_broken_pipe()`); files add `Timeout` (no progress), `Io` (the local side, or a `write_from` reader that yielded a different number of bytes than declared) and `InvalidUtf8`, and `is_not_found()` also sees the missing-path codes; users add `NoSuchUser { name }` and `UserExists { name }`. The `AsyncRead` and `AsyncWrite` impls wrap it in `io::Error`, recoverable by `downcast`; `BrokenPipe` is `io::ErrorKind::BrokenPipe`.

### Lifecycle

What vercel-sandbox does today beyond one request per call: waiting for a new sandbox, sharing a resume, and keeping a handle's state current.

- **Boot**: `create`, `fork` and a creating `get_or_create` poll `GET` every 0.5 s until the session (else the sandbox) is `running`. `stopped`, `failed` and `aborted` are `Error::NotRunning`; an unknown or missing status is `Error::UnexpectedResponse`. There is no opt-out and no deadline of its own: wrap the future in `tokio::time::timeout`.
- **Resume and replay**: [[crates/vercel-sandbox/src/handle.rs#Sandbox#with_session]] runs an operation on the current session id and, on [[crates/vercel-sandbox/src/error.rs#Error#is_session_gone]], resumes and runs it once more. `extend_execution_time_limit`, `snapshot`, every command call on a `Sandbox` (run, spawn, lookup, listing) and every file call but `write_from` use it. A lookup or listing on a stopped sandbox therefore looks in the new session, as in vercel-py and the TypeScript SDK; a [[crates/vercel-sandbox/src/handle.rs#Session]] reaches an earlier session's commands. A session the handle already knows has stopped, failed or been aborted is not tried: the sandbox is resumed first, saving a request that could only fail. Neither vercel-py nor the TypeScript SDK skips a resume when the session has already changed, or the doomed request.
- **One resume at a time**: [[crates/vercel-sandbox/src/handle.rs#Sandbox#resume]] takes a `tokio::sync::Mutex` for the length of the resume request. A caller replaying an operation names the session it found gone; once it has the lock, a different current session means another caller already resumed, and it sends nothing. `session()` names none and always asks. A caller cancelled mid-resume drops its request and the lock, and the next starts afresh, which is what vercel-py's abandoned attempt does.
- **Failures are not shared**: callers waiting behind a failed resume each make their own attempt in turn, where vercel-py hands them the first caller's error.
- **`session()`** always resumes (a `GET …?resume=true`), and once more if that fails with `sandbox_stopping` or `sandbox_snapshotting`, as vercel-py does.
- **State**: a full response replaces a handle's `SandboxInfo`; its session, if it is the sandbox's current one, sets the status and supplies cwd, region, resources, time limit and network where the sandbox omits them. A response with only the sandbox (`PATCH`, stop) keeps the known routes, the mounts unless it lists some, and the session while it is still current, which then only fills what the reply omits. `DELETE` is a full response, as in vercel-py, so it drops the session. A response with only a session (stop, extend, snapshot) updates the session and the status; a snapshot also becomes the `current_snapshot_id`. Inherited fields are not refreshed when the session later changes, and a `Session` from `current_session()` does not report back to its sandbox handle (vercel-py's does).
- **Identity checks**: a session or snapshot response for another id than the one asked for is `Error::UnexpectedResponse`.
- **Not carried over from vercel-py**: private `__*` parameters and `__includeSystemRoutes` and the per-call project override (handles use their sandbox's project).
- **Differs from vercel-py, undecided**: each attempt has the pool's 60 s timeout and a timed-out attempt is retried, where vercel-py has no read timeout; a create or resume slower than that would be sent again. A numeric `Retry-After` replaces the backoff, as in [[drives#Retries]], where vercel-py adds it.

### Network Policy

Typed policies built from enums and builders, checked when sent, and a separate redacted readback type; built in `network_policy` ([[sandbox#Wire Protocol#Sandbox Bodies#Network Policy]]).

- **Module**: `network_policy` is public; only `NetworkPolicy` and `NetworkPolicyInfo`, which appear in builder and info signatures, are re-exported at the crate root. The rest is used only to write or inspect a custom policy, so it stays out of the root namespace.
- **Input**: [[crates/vercel-sandbox/src/network_policy.rs#NetworkPolicy]] is `AllowAll`, `DenyAll` or `Custom(CustomNetworkPolicy)`; the builder has `allow(domain)`, `rule(domain, rule)`, `allow_subnet`, `deny_subnet`. Every config builder has `.network_policy(..)`; get-or-create applies it only when it creates.
- **Rules**: `NetworkRule::inject_headers`, `transform([HeaderTransform])`, `forward(url)` or `respond(ProxyResponse)`, then `.when(RequestMatch)`. One kind per rule, a key or value per pair and `contentType` with a body (`ProxyResponse::body(content_type, body)`) hold by construction.
- **Checks at send**: what types cannot hold (an empty transform list, a match with no dimension, the status and header rules (the firewall docs also forbid `keep-alive`, `proxy-connection`, `trailer` and `upgrade`, which vercel-py lets through), a `content-type` header beside a body or an empty content type with one, a forward URL that is not `https` or has credentials, a query or a fragment) is `Error::InvalidInput` before any request. Status is `http::StatusCode` and methods `http::Method`.
- **Header names**: `HeaderTransform` and `ProxyResponse` lowercase names as they are set, so a name set again in any case replaces the earlier value rather than failing at send. vercel-py rejects case-variant repeats in responses and keeps both in transforms; vercel-sandbox (TS) keeps both everywhere.
- **Wire format**: requests are built as JSON by hand alongside their checks; an all-optional private `Deserialize` struct reads every reported shape. The public types derive neither, so serde is not part of their API.
- **Secrets**: injected header values are plain `String`s, like env values and Git passwords; `Debug` prints only header names.
- **Readback**: `network_policy: Option<NetworkPolicyInfo>` on `SandboxInfo` and `SessionInfo`; `Custom` holds domains, optional subnet lists and rule summaries with `MatchDimension`s. The sandbox takes its current session's policy where it reports none, like the other session fields ([[sandbox#Rust Design#Lifecycle]]). A policy this version cannot read, such as a new mode or a field of the wrong type, is `NetworkPolicyInfo::Unknown` rather than failing the response, unlike vercel-py; an unknown match dimension is `MatchDimension::Unknown`.
- **Legacy modes**: observed live, the API accepts `default-allow` and `default-deny` and reports them back at sandbox level, while sessions report `allow-all` and `deny-all`; they decode as `AllowAll` and `DenyAll`.
- **Readback leniency**: `null` lists and fields count as absent, so `null` under one spelling (`forwardRules`, `forwardURL`) falls back to the other; repeated dimensions are merged and `headerNames` wins over `headers`. Rules in an echoed authored shape are checked to be objects but not validated as vercel-py does; echoed domains come back sorted, since JSON objects decode sorted here.
- **Live**: [[crates/vercel-sandbox/src/handle.rs#Session#update_network_policy]] posts the policy to one session and records the result. Observed live, the API also saves it on the sandbox, so later sessions start with it. There is no `Sandbox::update_network_policy` (vercel-py deprecated it); use `update()` or `sandbox.session().await?.update_network_policy(..)`.
- **Through `update()`**: the `PATCH` saves the policy for future sessions but does not change a running one, so `Sandbox::update()` also posts it to the running session, as vercel-py and the TS SDK do. The steps:
  1. Unless the handle's status says the current session is stopping, stopped, failed or aborted, post the policy to it. A handle from `list()` has no session attached, so the sandbox's status decides and the post goes to `currentSessionId`.
  2. If that post fails, return the error without saving, as the SDKs do. This includes a `410` or `422 sandbox_stopping`: the session we knew about is gone, but a replacement may already be running with the old policy.
  3. Send the `PATCH`. If it fails, the running session keeps the new policy.
  4. If the reply's current session is not the one we posted to in step 1, and the reply's status doesn't say it has ended, post the policy to it as well. That covers a handle whose status was out of date and a session a concurrent resume started before the `PATCH`. A `410` or `sandbox_stopping` here is ignored, since any session started after the `PATCH` uses the new policy; other failures are returned even though the change was saved. Neither SDK does this step.
- **Still open**: a resume the API starts from the old saved policy but only records as current after answering the `PATCH` would be missed by step 4.

### Snapshots

How vercel-sandbox takes, configures and manages snapshots ([[sandbox#Wire Protocol#Snapshots]]): plain `SnapshotInfo` values, with operations on the client and the handles.

- **Module**: `snapshots` is public and holds every snapshot type. Only `SnapshotInfo`, which every snapshot call returns, is re-exported at the crate root; `SnapshotRetention`, `SnapshotStatus`, `SnapshotCreationMethod`, `SnapshotPage`, `SnapshotPages` and `ListSnapshots` stay out of the root namespace. The request builders stay in `ops`.
- **Taking one**: [[crates/vercel-sandbox/src/ops/mod.rs#SnapshotRequest#send]] serves `Sandbox::snapshot()` and `Session::snapshot()`, with an optional `expiration`. On a `Sandbox` it goes through `with_session`, so a stopped sandbox is resumed and its new session snapshotted, as in vercel-py and TypeScript; a `Session` never resumes.
- **State**: the reply's session must be the one asked for. The API still reports it `snapshotting`; it is recorded as stopped with stop reason `snapshot`, as a later fetch shows, so the next sandbox call resumes first instead of finding it gone. The sandbox handle records it while it is still current, and sets `current_snapshot_id` to the new snapshot, which the API has already made current; vercel-py leaves it until the next fetch. A `Session` handle records only the session.
- **Values, not handles**: `SandboxClient::snapshot(id)`, `snapshots()` and `delete_snapshot(id)`, as Drives are managed ([[api-design#Deviation Log]]); `Sandbox::snapshots()` lists the sandbox's own. Get and delete check the reply names the id asked for.
- **Expirations** are `Duration`s, `Duration::ZERO` meaning never, on the snapshot, `snapshot_expiration` and `SnapshotRetention::with_expiration`. The range (0 or 1 to 3650 days) is left to the API to enforce, not checked before sending. `SnapshotInfo::expires_at` is `None` for a snapshot that never expires.
- **Configuration**: create, fork and update take `snapshot_expiration` and `snapshot_retention`; update also takes `current_snapshot_id` and `clear_snapshot_retention` (`keepLastSnapshots: null`). The retention count is left to the API, as in vercel-py; `deleteEvicted` is always sent.
- **Source**: `Source::snapshot(id)` starts a new sandbox from a snapshot.
- **Retries**: taking and deleting a snapshot retry only failures that show nothing was sent (`Retries::Unsent`). A repeated snapshot would find the session stopped, so a sandbox would resume and snapshot its new session too; a repeated delete is a `400`. A `504 snapshot_timeout` reaches the caller. vercel-py retries both like any `5xx`.

### Process API

`Command` and `Child` mirror `tokio::process` wherever the wire allows; the differences come from the process being an HTTP resource. Rows marked planned do not exist yet.

| `tokio::process` | Sandbox | Notes |
|---|---|---|
| `Command::new(program)` | `sbx.command(program)` | needs a target; also on `Session` and later `User` |
| `arg`, `args`, `env`, `envs`, `current_dir` | same, `&mut self -> &mut Self` as in tokio | paths and values are `impl Into<String>`: the wire is JSON |
| `env_remove`, `env_clear` | none | `env` only adds to the session environment |
| `stdin`/`stdout`/`stderr(Stdio)` | same, own `Stdio` with `piped()` and `null()` | no `inherit()`: there is no parent process to inherit from; they configure `spawn()` only: `output()` collects both outputs and `status()` neither, and both give no stdin, as tokio's `output()` does by default |
| default stdio | stdin null, stdout and stderr piped | piped costs nothing until read; the logs stream opens lazily |
| `kill_on_drop` | none | would need a hidden task; dropping a `Child` detaches, tokio's default |
| `uid`, `gid` | `sudo(true)`; `sbx.user(name)?.command(..)` | `sudo` under `setpriv --pdeathsig KILL`, so kills reach the command ([[sandbox#Wire Protocol#Commands]]); users: [[sandbox#Rust Design#Users]] |
| none | `kill_after(Duration)` | server-side SIGKILL (`timeout` on the wire); not named `timeout`, which means HTTP attempts here |
| none | `output_limit(usize)` | caps what `output()` keeps, stdout and stderr together; past it, `ResponseTooLarge` |
| `spawn() -> io::Result<Child>` | `spawn().await -> Result<Child>` | one detached POST, retried only when it cannot have arrived |
| `output().await` | same, own `Output { status, stdout, stderr }` | one streamed POST |
| `status().await` | same | streamed POST, output discarded |
| `child.id() -> Option<u32>` | `child.id() -> &str` | command id, valid after exit |
| `child.stdin`, `stdout`, `stderr` (`Option`, `take()`) | same | `ChildStdin: AsyncWrite`, `ChildStdout`/`ChildStderr: AsyncRead + AsyncBufRead`; a reattached `Child` has both outputs piped and a `ChildStdin` |
| `wait().await` | same | closes stdin first, as tokio does, including a `ChildStdin` dropped without `shutdown`; waiting GET with transient retries; no request once the exit is known. Unlike tokio's, it also waits for the output to be closed, so for processes the command left behind: the API's behaviour, documented on the method |
| `try_wait()` | `try_wait().await` | a GET, so async |
| `wait_with_output().await` | same | closes stdin as `wait` does, reads stdout, then stderr, then waits; a taken or null stream is empty, as in tokio |
| `kill().await` | same | SIGKILL then wait, so it can block on leftover processes where vercel-py's and TypeScript's `kill`, which only signal, cannot; its docs point to `start_kill()`; stdin is not closed first |
| `start_kill()` | `start_kill().await`, `signal(Signal).await` | a POST, so async; `Signal` is an enum of Linux numbers; an exited command is `Ok`, as for std's `kill` |
| `ExitStatus::success`, `code` | own `ExitStatus`, `code() -> i32` | always known; no `signal()`, a killed process reports 128 + n |
| none | `sbx.child(id)`, `sbx.children()`, `child.info()` | reattach to and list commands started elsewhere; `info()` is a `CommandInfo` snapshot |

#### Behaviour

How the existing calls in `process/` send requests, decode the run stream and track a child's state.

- **Methods** take `&self` (or `&mut self` where tokio does) and return `Send + 'static` futures that clone what they need. `Command` is reusable and `Clone`; `Child` is not `Clone`: it owns its readers.
- **Run**: `output()` and `status()` send `POST …/cmd?wait=true&logs=true` through the target, so a `Sandbox` resumes and replays only on an error response, before any stream. The stream is decoded strictly. A broken stream after the first record (transport failure, truncation, in-band `sandbox_stream_closed`) is followed up, never replayed: `output()` reads the rest from `…/logs`, from the byte offsets the stream reached, then both wait with `GET …?wait=true`; `status()` only waits. A failure of that follow-up is `Error::Interrupted` with the command and session ids, except `ResponseTooLarge`; any other failure of the stream is returned as is. `output()` keeps all output in memory with no limit by default, as neither vercel-py (`PIPE`) nor the TypeScript SDK caps it. `output_limit` sets one for a caller running untrusted code: past it the stream is dropped and the call fails with `ResponseTooLarge`, while the command runs on. The stream is not read past the final record, so nothing after it can fail a finished run, as in the TypeScript SDK; vercel-py reads on and fails.
- **Start**: `spawn()` posts the detached form with `Retries::Unsent`: a connect failure (`reqwest::Error::is_connect`, which precedes sending) or a `429` is retried, while `5xx`, timeouts and a body cut off after a `200` are not, since the command may have started.
- **Child state**: an `Arc` holding the id, session and a `Mutex<CommandInfo>`, locked only to read or replace it. A response for another command is `UnexpectedResponse`; one without an exit code never replaces one with it.
- **Reads**: `wait()` long-polls (no attempt timeout) and `try_wait()` does not; both retry transport errors, `429`, `5xx` and `410 sandbox_stream_closed` with the client's policy, except that a wait's silence cuts are not counted (below). `children()` uses ordinary retries, as vercel-py does.
- **Silence cuts**: a retryable failure of an attempt open for at least `SILENCE_CUT` (5 s) is taken for a cut if the connection dropped (a transport failure other than failing to connect; an error response such as a slow `504` is no cut), the API's after 300 s of silence or a proxy's, and sent again at once with a fresh retry budget, so waits and logs outlast a silent command of any length. 5 s also covers reqwest's 30 s `TCP_USER_TIMEOUT` on a pool that still sets it; a server that holds and drops every connection is asked at most once per 5 s.
- **Signals**: `signal()` sends nothing once the exit is known; on `404 command_not_found_or_exited` it looks the command up and succeeds if it has exited.

#### Detached spawn

`spawn()` posts the detached form, then reads output from `…/logs` and the exit from a waiting `GET`: three requests, where the streamed run could carry all of it in one. That was considered and decided against.

- **What one request saves**: two round trips, next to a command start that takes 200 to 300 ms in the sandbox. Measured live (2026-12-09, `iad1`) with a streaming `read_dir` built over each kind of spawn and against the one-shot `output()`, alternating builds over three rounds of 20 listings of 10, 1,000 and 100,000 entries: no difference outside the 100 to 500 ms the rounds drifted by.
- **What it costs**: every running child holds its run stream's connection until the command exits or the `Child` and its readers are dropped; under HTTP/2 that is a stream each, against the connection's window and the server's limit on streams. The stream sends output from the start, so unread output needs a per-pipe bound, and `wait()` and `try_wait()` drain the stream into it before falling back to `GET ?wait=true`. Readers, waits and the reconnect each handle two sources. It came to about 600 lines, built and set aside.
- **Revisit** if a caller far from its sandbox's region finds the two round trips matter: nothing in the public API would change.

#### Stdin

[[crates/vercel-sandbox/src/process/stdin.rs#ChildStdin]] is tokio's `AsyncWrite` over the offset protocol in [[sandbox#Wire Protocol#Stdin]], unbuffered like a pipe: a write returns once the API has the bytes.

- **Writes**: each `poll_write` sends up to 512 KiB in one request and is `Ready` once it is confirmed, so `write_all` reaches the command with no `flush`; `tokio::io::BufWriter` batches small writes. A buffered writer, the earlier plan, would hold a line back until flushed, which tokio's pipe never does.
- **Cancellation**: the request in flight belongs to the `ChildStdin`, not the write future. A write polled again with the same bytes finishes it; a different write, `flush` or `shutdown` finishes it first and returns its error if it failed, so lost data is not passed over. Dropping the `ChildStdin` mid-request leaves the offset unknown, and the close probes for it.
- **Close**: `poll_shutdown` sends it, where tokio's is a no-op on Unix and only drop closes its pipe. Dropping a `ChildStdin` only marks it: `drop` cannot await a request, and sending one would need a hidden spawn or blocking, which [[runtime#Runtime Compatibility Rules]] forbid. `wait()` and `wait_with_output()` close a marked or untaken stdin first, so tokio's drop-then-wait pattern works. `kill()` does not. A `ChildStdin` still held elsewhere stays open.
- **State**, in [[crates/vercel-sandbox/src/process/stdin.rs#Stdin]], shared by the `ChildStdin` and the `Child`: a `State` enum (unverified, open, poisoned, broken, closed) carrying the confirmed offset where one can be known, plus whether `wait()` should close it. A `tokio::sync::Mutex` held for each operation keeps them in order.
- **Broken pipe**: a `404`, `command_stdin_unavailable` or a stopped session ends input as `Error::BrokenPipe`; so does any write after a failure that may have partly applied, though `shutdown` still closes. A write rejected with a `4xx` before it can have applied leaves stdin usable.
- **Reattached commands** (`child(id)`, `children()`) get a `ChildStdin` whose existence is unknown: `command_stdin_unavailable` on its first probe is that API error, not a broken pipe, since no input was lost, and `wait()` closes it only if this handle wrote to it, as vercel-py's `communicate` does.
- **Retries** follow the client's `RetryPolicy`, as the logs reconnect does, where vercel-py has five at 400 ms × 2ⁿ of its own; a `504` that reports progress is resent at once, even under `RetryPolicy::none()`, and resets the count; two without progress in a row fail.
- **Run with input**: `output()` and `status()` give no stdin, as tokio's do. Feeding input means `spawn`, write, `wait_with_output`: a logs request and a waiting GET instead of `output()`'s one stream. Decided against a shortcut like vercel-py's `input=`, to match tokio; the API has no inline input either, only `attachStdin` on the streamed run and the stdin endpoint.

#### Output readers

`ChildStdout` and `ChildStderr` are two pipes over the one logs stream the API sends, with the shape of vercel-py's readers: whichever is read drives the stream and queues what belongs to the other.

- **Surface**: `chunk()` and `into_stream()` (an `OutputStream` of non-empty `Bytes`, ending after its first error) like Blob downloads, plus tokio's `AsyncRead` and `AsyncBufRead`, so `lines()` and `read_to_end` need no `BufReader`. Implementing tokio's I/O traits is the point of the mirror and is the one place tokio appears in the public API beyond what [[runtime#Runtime Compatibility Rules]] allows. There is no merged stream of both outputs.
- **Demultiplexing** is poll-based, in `process/stdio`: both readers share the stream and one queue of `Bytes` per pipe behind a `std::sync::Mutex` taken only inside `poll`. No task, no lock across `.await`, and nothing in flight belongs to a reader, so cancelling a read loses nothing and cannot break the other reader, which vercel-py's pumping reader can.
- **Wakers**: the stream is polled with one waker that wakes both readers' tasks, never with the polling reader's own. A stream remembers only its last waker, so a reader that polled last and then stopped being polled (a `select!` that moved on) would otherwise leave the other waiting forever.
- **Backpressure**: nothing is received while neither reader is polled. Reading one queues the other's output without bound, as in Python; a bound would deadlock like an OS pipe read from one end only. A null or dropped pipe discards its output, and when both are gone the stream and its connection are dropped.
- **Lazy**: the logs request is sent by the first read, so piped output that is never read costs nothing, and since the endpoint replays from the first byte a late or reattached reader misses nothing.
- **Reconnect**, in `process/logs`: the stream is written as an `async fn` over one connection and wrapped with `futures_util::stream::unfold`, so its state lives in the stream between polls. A body that breaks (transport failure, truncation, in-band `sandbox_stream_closed`) is reopened and the bytes already queued are dropped from the replay, per pipe. Opening is retried as a command read (`Retries::Read`); a broken body follows the client's `RetryPolicy` (its retry count, and its backoff without jitter), counted afresh whenever new output arrives or a connection open for `SILENCE_CUT` breaks, which is reopened at once, where vercel-py has a fixed two retries at 200 ms × 2ⁿ. `RetryPolicy::none()` therefore disables reconnects.
- **Failures** end both pipes after what was queued: the reader that polls first gets the `Error` itself, the other and all later reads get `Error::Truncated` carrying its message, because `Error` is not `Clone`.

### File API

`sbx.fs()` returns an [[crates/vercel-sandbox/src/fs/mod.rs#Fs]] whose methods are named and shaped like `tokio::fs` functions. Three are native requests; the rest, from `try_exists` down, each run one command ([[sandbox#Rust Design#File API#Command-backed calls]]).

| `tokio::fs` | Sandbox | Backing |
|---|---|---|
| `read`, `read_to_string` | same | `fs/read` |
| `write` | same | `fs/write`, one tar entry |
| `create_dir`, `create_dir_all` | same | `fs/mkdir` with `recursive` false or true |
| `File::open` + `AsyncRead` | `fs.open(path)` → `File: AsyncRead` | `fs/read`, streamed |
| `File::create` + `AsyncWrite` | `fs.write_from(path, len, reader)`, pulling from any `AsyncRead` | `fs/write`, one tar entry; the size is required up front because the tar header precedes the data |
| `try_exists` | same | `stat -L`; only the command's not-found is `false`, so a missing session is an error |
| `metadata`, `symlink_metadata` | same → `Metadata` (`file_type`, `len`, `permissions`, `mode`, `accessed`, `modified`, `uid`, `gid`; times in whole seconds; `accessed`/`modified` return `io::Result<SystemTime>` as std's do, failing for a time the platform cannot hold (before 1601 on Windows), and `atime`/`mtime` give the raw seconds as `MetadataExt`'s do) | `stat [-L] -c` (new; Python has `is_file`/`is_dir` only) |
| `read_dir` → `ReadDir::next_entry` | same, async, in no promised order; `DirEntry::file_type()` is free; `path()` returns an owned `String`, joined on each call as std's `PathBuf` is; names are lossy UTF-8, not `OsString`, which would claim a local encoding for a remote Linux name | Python helper: `scandir` |
| `remove_file`, `remove_dir`, `remove_dir_all` | same | `rm`, `rmdir`, Python helper (unlink a link, remove a directory through descriptors) |
| `rename` | same | `mv -T` |
| `copy` | same, returning the bytes copied | Python helper: `fstat` the open source, copy, set its bits (new) |
| `set_permissions` | same, `Permissions::from_mode` | `chmod` (new) |
| `symlink`, `read_link`, `hard_link`, `canonicalize` | later, if wanted | `ln`, `readlink`, `realpath` |
| `OpenOptions`, `AsyncSeek`, `set_len`, `sync_all`, append, `create_new` | none | transfers are whole-file and sequential |
| none | `fs.write_files().file(path, bytes).file_with_mode(path, bytes, 0o755).send()` | many files in one archive |
| none | `fs.upload(local, remote)`, `fs.download(remote, local)` | streamed, sized from the local file; `upload` keeps Unix permission bits, as `tokio::fs::copy` does |

- Paths are `impl AsRef<str>`, not `AsRef<Path>`: they are POSIX paths in JSON, and a local `Path` would be wrong on Windows and for non-UTF-8 names.
- Relative paths resolve against the session `cwd`; `fs.with_current_dir(path)` gives a handle rooted elsewhere, replacing Python's per-call `cwd`.
- Missing paths are `Error::is_not_found()` everywhere, and `Error::io_error_kind()` gives the `io::ErrorKind` of any file failure. Command-backed calls run the one command that does the work, under `LC_ALL=C`, and classify a failure by the `strerror` text in its stderr (`No such file or directory`, `Not a directory`, `Is a directory`, `Directory not empty`, `File exists`, `Permission denied`), as the native `file_error` messages are. That is the errno of the call that failed; a pre-check by path would not be atomic with it, so it could pass and the call still fail, or fail for another reason, or act on what replaced the path. Nothing checks a path first: `rm` without `-r`, `rmdir` and `mv -T` already refuse the right cases, `try_exists` is `stat -L` with not-found meaning `false`, and the Python helper checks open descriptors ([[sandbox#Rust Design#File API#Command-backed calls]]).
- Command-backed calls use the streamed run, so each is one request; each is still a remote process and not atomic with the next call.
- No text modes, no newline translation, no implicit spooling of unsized writes.
- Methods with generic arguments return a boxed `Send + 'static` future: an `impl Future + use<>` cannot leave out a type parameter such as `impl AsRef<str>`.

#### Command-backed calls

How the `Fs` calls past the native three run: one command each through the target's streamed run, built in `fs/command` ([[crates/vercel-sandbox/src/fs/command.rs#run]]).

- **Commands**: `stat`, `rm`, `rmdir`, `mv -T` and `chmod` run directly, with `--` before the paths; `read_dir`, `remove_dir_all` and `copy` take more than one system call, so they run one Python helper, `python3 -I -S -c <fs/ops.py> <call> <paths>`. Every command has `LC_ALL=C`, and the `cwd` reads send (a `with_current_dir` directory, or the fallback when the session's is unknown), worked out for each attempt so a resume's new session `cwd` is used. `chmod` gets a five-digit mode, since GNU `chmod` keeps a directory's setuid and setgid bits under a shorter one, and `stat` gets `./-` for `-`, which it would read as its stdin even after `--`.
- **Output cap**: a call keeps at most 64 MiB of stdout and stderr together and fails with `ResponseTooLarge` past it, so a huge `read_dir` listing cannot grow memory without bound. The command is left to finish in the sandbox.
- **Errors**: a non-zero exit is [[crates/vercel-sandbox/src/error.rs#Error]]`::Fs` with the call's name, the trimmed stderr (or the exit status when it is empty) and the kind [[crates/vercel-sandbox/src/fs/command.rs#classify]] reads from the reason after the last `: ` of its last line, so a path that reads like a reason is not taken for one. The table also holds uutils' wording (`Already exists`), `mv`'s own type-clash messages and the helper's refusals to copy, read as `InvalidInput`.
- **Python helper**: shell scripts tested a path and then used it, so a path replaced in between was acted on unchecked, and `copy` did not check at all: it read `/dev/zero` until the disk filled. The helper decides on what it opened or what one call reported. Python is on every image; `-I` keeps the working directory and `PYTHON*` variables from changing its imports.
  - **Listing**: `os.scandir`, so the error is that of opening the directory, and each entry's type is the one the listing reported, looked up again only where the filesystem reports none. Entries are NUL-ended letter and name pairs, in directory order; one gone by a lookup is left out, one that cannot be looked up has no type. Names that are not UTF-8 are replaced lossily; Python keeps them with `surrogateescape`.
  - **`remove_dir_all`**: a link is removed itself. The directory is opened with `O_NOFOLLOW` and emptied through descriptors with `unlinkat` and `openat`, never following a link inside it; what another process removed first is skipped. A non-directory that is not a link is `Not a directory`. As with `std` and `rm -r`, `link/` names the link's target, which is emptied before removing `link/` fails with `Not a directory`.
  - **`copy`**: as `std::fs::copy` on Linux: the source is opened (non-blocking, so a FIFO does not hang) and `fstat`ed, and anything but a regular file is refused with std's message. The destination is opened without truncating, refused if it is the source (where std would empty it), then truncated and given the source's bits; `copy_file_range`, then `sendfile`, then reads and writes copy the data.
- **`ReadDir` is async and unordered** though today it has the whole output at once: `next_entry().await`, as tokio's, and no sort, so it can later read entries as they arrive without an API change. That option is deferred: built over a spawned helper (three requests, measured no slower), it buys only listings past the output cap, for an error that can come after entries were returned, a listing cut mid-entry, and a partial entry kept across a cancelled `next_entry`. It is not `Clone` or an `Iterator` for the same reason. It checks the output up front but keeps it as printed, building each `DirEntry` only in `next_entry`. As in std, entries share the directory (an `Arc<str>`) and `path()` joins it with the name on each call: a stored path per entry would let a capped listing of short names under a long directory take gigabytes.
- **Not retried**: as for every streamed run, a stream that breaks is followed from the logs, never run again ([[sandbox#Rust Design#Process API#Behaviour]]); a `Sandbox` resumes and runs once more only when the session was gone before the command started.
- Observed live (2026-12-03): the default image is Ubuntu 26.04 with `dash` as `sh`, running as uid 1000. `rm`, `rmdir`, `stat` and `mv` print GNU coreutils' messages; `mkdir` and `ln` are uutils and print `mkdir: d: File exists` and `Already exists`. `mv` across filesystems copies. `python3` is 3.14; its start costs about 12 ms in the sandbox, within the noise of the ~230 ms a call takes from outside. The user could remove `/etc/hostname` and list a mode-`000` directory, so permission errors are rare there.

#### File behaviour

How the native calls in `fs/` send requests and stream bodies, using vercel-core's `transfer` plumbing ([[architecture#Crates#vercel-core]]).

- **Reads**: `open` posts `fs/read` with ordinary retries until a response arrives, each attempt waiting at most the transfer timeout; the body then streams through core's `ResponseStream` and is never retried. `read`, `read_to_string` and `download` are built on it; `download` creates the local file only once the response has arrived, so a missing file leaves it untouched.
- **Writes**: `write`, `write_files`, `write_from` and `upload` build the archive lazily ([[crates/vercel-sandbox/src/fs/archive.rs#stream]]), pulling each file's bytes only as the request takes compressed output; a large chunk, such as all of `write`'s bytes, is compressed 64 KiB per poll, so no poll holds the thread for the whole file. They send it once through core's `RequestBody`: like vercel-py, `fs/write` is never retried, not even on a `429` or `5xx`, though in-memory bytes and a reopened file could be sent again. With a `Sandbox`, a gone session resumes and the archive is built and sent again: in-memory bytes are cheap to clone and an uploaded file is reopened. `write_from` cannot replay its reader, so it is sent to the session current when it starts and is never resent: a sandbox is resumed first only if the handle already knows it has stopped, and a session the upload finds gone is returned as that error.
- **Paths**: written entries are resolved on the client against the session `cwd` (preferred over a `cwd` the sandbox reports for itself, since the server resolves reads against the session's; else `/vercel/sandbox`) or `with_current_dir`, normalised and named relative to `/`, as vercel-py does; a path that resolves to `/` is `InvalidInput`, checked before any resume. Names and `cwd` bodies are resolved again for each attempt, so a resumed sandbox's new session `cwd` is used. Reads and `mkdir` send the path as given and a `with_current_dir` directory resolved the same way, so a relative one means the same for every call; without one they send no `cwd`, unless the session's is unknown, when they send the fallback writes use so the two agree. Modes above `0o777` are refused before sending. A non-recursive `mkdir` is retried only when unsent, as a retry after the server made the directory would fail with already-exists.
- **Timeouts**: transfers are bounded by inactivity, the client's `timeout` or 5 minutes, through core's `Activity`. This matches vercel-py, whose httpx timeouts apply to each read and write; reqwest's timeout covers the whole request, so the inactivity bound is built here. Activity is marked as the body is sent, so a `write_from` reader that produces nothing for the timeout fails the write with `Timeout`; httpx's write timeout does not count waiting on vercel-py's source. Once the whole archive is sent, the wait for the response is allowed an extra second per 8 MiB, vercel-blob's measured storing rate (unmeasured here), so a large write the server is still flushing does not time out though it may have succeeded.
- **Abandoned uploads**: observed live, the API keeps nothing of an upload cut off part way or never completed: no partial file appears.

### Users

A [[crates/vercel-sandbox/src/user/mod.rs#User]] runs commands and file calls as a Linux account, through the same `Command` and `Fs` types; designed from live measurements ([[sandbox#Wire Protocol#Users]]).

```rust
let alice = sandbox.create_user("alice").await?;   // or sandbox.user("alice")?
alice.command("whoami").output().await?;
alice.fs().write("notes.txt", "hi").await?;        // relative to /home/alice
```

- **Handles**: `Sandbox::user(name)` and `Session::user(name)` check the name against `[a-z_][a-z0-9_-]{0,31}` and send nothing; `User` has `name()`, `command()`, `fs()` and `home_dir()`, which looks the account up as a first call would and returns the home it found. `create_user(name)` runs `useradd --create-home --user-group --shell /bin/bash -- <name>` with `sudo`; exit 9 is `Error::UserExists` when `getent passwd <name>` then finds the account, since `useradd` also exits 9 for an existing group of that name, which is an `Error::Fs` with its message, as in vercel-py. The home keeps `useradd`'s mode: nothing writes into it as the default account, so vercel-py's `chmod 770` and group `chown` are not needed.
- **Target**: `Target` gains `User { inner, name }`, so `User::command` and `User::fs` reuse everything `Sandbox` and `Session` have, resuming included. Groups (TypeScript's `createGroup`, `addToGroup`) are left to `groupadd` and `usermod` run with `sudo`.
- **Lookup**: as in vercel-py, a `User` target runs `getent passwd <name>` (not as root) before its first call in each session, inside the same resume-and-replay, and keeps the home for that session, shared by every `Command` and `Fs` made from the handle. Exit 2 is `Error::NoSuchUser`, before anything else is sent; another failure is `Error::Fs`. Telling the helper's own failure from the program's by exit status and stderr was tried and dropped: any status is one a program can give, and a spawned child's stderr had to be read again from the logs.
- **Not carried over**: vercel-py's bash monitor scripts, its `base64` reads, and its HTTP writes followed by `chown`, which ignore the user's permissions.

#### Commands as a user

One Python helper, `user/run.py`, sets up the account in the sandbox and `exec`s the command, so the command is the process the API's `sudo` started, as for any `sudo` command.

- **Request**: `python3 -I -S -c <run.py> run <user> <cwd> <program> <args…>` with `sudo: true`, and the wire `env` and `timeout` as given. `env` survives `sudo` (observed live), so values stay out of argv, which every account can read in `/proc`. `sudo(true)` on a user's command sends a plain `sudo` command instead, under the `setpriv` wrapper ([[sandbox#Wire Protocol#Commands]]), as are `useradd`, `place` and the staging `rm`.
- **Helper**: `pwd.getpwnam`, `os.initgroups`, `setresgid`, `setresuid`; `HOME`, `USER`, `LOGNAME` and `SHELL` from the account; `chdir` as the user to `cwd`; a `cwd` it cannot enter, the home included, prints `vercel-sandbox: <dir>: <reason>` and exits 1, as vercel-py's and the TypeScript SDK's `cd || exit` do, with no fallback to `/` as `sudo -u` has, since a relative `Fs` path would then act under `/`; which a command-backed `Fs` call classifies as usual; `prctl(PR_SET_PDEATHSIG, SIGKILL)` through `ctypes`; `execvp`, or exit 127 (126 if found) with `vercel-sandbox: <program>: <reason>` as a shell would. `cwd` comes from `current_dir` or `with_current_dir`, resolved against the looked-up home per attempt into the helper's arguments, so it is always absolute; the wire `cwd` is not sent.
- **Account variables**: `sudo` resets `HOME`, `USER`, `LOGNAME` and `SHELL` whatever `env` says (observed live), so a command's own values for them are sent as `VERCEL_SANDBOX_USER_<NAME>`, which `sudo` keeps, and the helper puts them back.
- **Account gone after the lookup**: the helper still exits 2 with `vercel-sandbox: no user named <name>`, reported as the command's status.
- **Signals and kills**: `sudo` passes catchable signals on and the exit status back, so both match a plain command's. A kill or `timeout` ends `sudo`, and the parent-death signal kills the command. Its own children survive, as a plain command's do. `SIGSTOP` stops only `sudo`, as for any `sudo` command.
- **Info**: the helper's argv has a fixed layout, so `CommandInfo` read back is unwrapped to the user's program and arguments, and its `cwd` is the helper's absolute one, where the wire `cwd` is the session's. This works for `child(id)` and `children()`, where vercel-py's per-handle cache does not.
- **Why no monitor**: vercel-py's monitor forwards signals to a process group and kills the whole group when killed. Observed live, the API does neither for any command: every command is a child of `sandbox-init` in its process group 1, a signal reaches only the pid it started, and a kill leaves that pid's children running. A user's command now behaves as a plain one.
- **Why not `setpriv`**: `setpriv --reuid --regid --init-groups --pdeathsig KILL` followed by `env` and a `bash` `cd && exec` script does the same, as vercel-py's outer layer does, and was built and checked live. It came out longer: `--regid` and `env` need the gid, home and shell before the command runs, so the Rust side has to carry the whole `getent` entry and patch the arguments per attempt, where `run.py` calls `getpwnam` in the sandbox. `place` needs Python anyway, and `bash`'s errors are less clear.

#### Files as a user

`Fs` from a `User` runs every call as the account: the command-backed calls unchanged, the native ones through commands or a staged upload.

| Call | As a user |
|---|---|
| `try_exists`, `metadata`, `read_dir`, `remove_*`, `rename`, `copy`, `set_permissions` | unchanged: their commands run through the user target, and `classify` reads the same messages |
| `create_dir`, `create_dir_all` | `mkdir`, `mkdir -p` as the user, in place of `fs/mkdir` |
| `read`, `read_to_string` | `cat -- <path>` as the user, through `output()` with no cap; output is binary-exact, so no `base64` |
| `open`, `download` | a spawned `cat`; `File` reads its stdout as a stream that ends with `cat`'s failure, if it fails, and `open` waits for the first chunk, the end or the failure, so a missing file fails there as the native call does |
| `write`, `write_files`, `write_from`, `upload` | the usual archive through `fs/write` into a new `/tmp/vercel-upload-<random>/`, led by a `0o700` entry for that directory, then one `run.py` call that places it |

- **Private staging**: the archive's first entry is the staging directory with mode `0o700`. Observed live, `fs/write` keeps that mode and makes the directory the default account's (`ubuntu`), so other accounts cannot list it or read the staged files, which carry their own modes, before they are placed.
- **Destinations**: each path is resolved against the looked-up home and `with_current_dir` and normalised as a native write's archive name is, so `a/../b/` is `<home>/b` and `/` is `InvalidInput` before anything is sent; before the lookup, only an empty path is refused.
- **Placing an upload**: `run.py place <user> <cwd> <staging> <dest…>`, sent in the same session as the upload, inside the same resume-and-replay. As root, it gives the staged files and then the staging directory to the user and their primary group, following no link: with the directory given first, a process of the user's could swap a staged file for a link and have root `chown` its target. Then, as the user, it makes missing parents of each absolute destination, so a missing `with_current_dir` directory is made as a native write makes it, and `rename`s each file into place; then, as root, it removes the staging directory, also when the account is missing. A mover killed by a signal is reported as `write: killed by signal <n>`, exit 1. The user's permission on each destination directory is checked, the files are theirs, and modes come from the archive. A destination on another filesystem, such as a Drive mount, fails `rename` with `EXDEV`: the file is copied, through the descriptor `mkstemp` opened rather than by name (another account able to write the directory could swap the name for a link), to a name beside the destination and that is renamed over it, so the destination is replaced there too. Copying straight onto it followed a symlink and wrote through a hard link (observed live on `/dev/shm`). Replacing by `rename` matches native writes, observed live: `fs/write` also gives an existing destination a new inode, replacing a symlink rather than following it, splitting a hard link and resetting owner and mode; only the user's need to write the parent directory differs.
- **Unplaced uploads**: when the upload fails or the `place` request fails before the helper starts, `sudo rm -rf -- <staging>` is run in the same session, its own failure ignored, so no staged file is left in `/tmp`. Not after an interrupted helper, which removes it itself, nor once the session is gone.
- **Errors**: a failure to place prints `write: <dest>: <reason>` and is `Error::Fs`, classified as command-backed calls are; `cat` and `mkdir` failures are classified the same way.

#### Observed live

Probes and timings from 2026-12-09, run from a home connection against iad1 on the default image (Ubuntu 26.04, util-linux 2.41, sudo 1.9.17, Python 3.14).

- `/`, `/tmp` and `/home` are one XFS filesystem, so a placing `rename` never copies. `useradd` homes are `0750`; `setpriv` is on every managed image.
- A helper as above: `id`, `HOME`, `cwd` and `env` were the user's and the caller's; `exit 7`, a `SIGTERM` (143) and a `SIGKILL` (137) came back as for a plain command; TERM reached the command; `kill()` returned in about 330 ms and `kill_after` ended it, leaving no process.
- Writes, in ms (upload, then command): 1 MiB about 1,900 + 150; 8 MiB about 13,000 + 150; 64 MiB about 100,000 + 165. Writing in place and then `chown`ing cost the same. Stdin into a `cat` running as the user took twice as long (3,700, 22,000, 211,000 ms), at one 512 KiB acknowledged POST at a time, which rules it out.
- Reads: `cat` as the user took 250 to 1,400 ms for 1 MiB, 1,300 to 1,800 for 8 MiB and 11,800 for 64 MiB, as fast as `fs/read` or faster; `fs/read` also had two outliers of 15 and 48 s.
- Uploads ran at about 0.6 MiB/s and downloads at about 5 MiB/s, limited by this connection, so the ratios matter more than the absolute figures.
- End to end, on the default image, Amazon Linux 2023 (`node:al-22`) and Arch: identity, `env`, `current_dir`, `sudo(true)`, `NoSuchUser`, `UserExists`, unwrapped `children()`, a `kill()` that leaves nothing, every `Fs` call, ownership and modes of written files, `PermissionDenied` for another account's home, `/root` and `/etc/shadow`, and no staging directory left. On Amazon Linux a missing program is `Permission denied` (126): `sudo`'s `PATH` holds a directory the user cannot search.

### Internal Structure

Modules mirror vercel-drives where the concerns match, with one directory per subsystem. The first four groups, `network_policy` and `user/` exist, `fs/` in part; the rest is planned.

- `client`, `request` (credentials, scope, retries, decoding, as in vercel-drives; per-call retry modes, no-timeout long calls and the streamed open), `error`, `pages`, `types`, `mounts`.
- `ops`: request builders for lifecycle calls; `handle`: both handles, the resume lock and the replay-once wrapper.
- `process/`: `mod` (the `Target` and the `command`/`child`/`children` entry points), `command` (builder and run stream), `child`, `frames` (CBOR Sequence decoding), `types` (`CommandInfo`, `ExitStatus`, `Output`, `Signal`), `stdio` (`Stdio`, the demultiplexer and readers), `logs` (the logs stream, reconnecting by offsets), `stdin` (`ChildStdin` and its offset protocol).
- `fs/`: `mod` (the `Fs` surface and `WriteFiles`), `archive` (the streaming tar.gz encoder), `file` (`File`), `command` (running and classifying command-backed calls), `ops.py` (the Python helper), `metadata` (`Metadata`, `FileType`, `Permissions`, `ReadDir`, `DirEntry`).
- `network_policy` (public): policy input types, their checks and serialization, and readback decoding.
- `snapshots` (public): snapshot values, retention, the page and streams, and their wire format; the builders are in `ops`.
- `user/`: `mod` (the `User` handle, `create_user`, the helper's arguments and their unwrapping) and `run.py` (the helper). Planned `pty/` behind a `pty` feature.

### Dependencies

New dependencies, each subject to [[build-speed]] and [[portability]].

- CBOR: `ciborium`, decoding each item of the sequence to a `ciborium::Value` from the front of the buffer; an end-of-input error means the item is incomplete, anything else malformed. Items are bounded to 16 MiB and nesting to 16. Output items, the only large ones, are sized from their first headers with `ciborium-ll` and not parsed again until that many bytes arrive; other incomplete items are re-parsed per chunk.
- `bytes` (already built by reqwest) for the stream buffer and output chunks.
- Archive: `flate2` with the pure-Rust backend, and a hand-written ustar and PAX header writer (about 80 lines, where the `tar` crate brings a whole reader and filesystem layer). `tokio-util`'s `ReaderStream` reads uploaded files; both are already built for vercel-blob.
- `base64` for stdin (already in the workspace). tokio's I/O traits need no feature; `futures-util` (already built by reqwest) supplies `unfold` for the logs stream.
- PTY: a WebSocket client such as `tokio-tungstenite` on rustls, using vercel-core's TLS configuration, behind the `pty` feature.

## Plan

A stack of PRs, each usable and tested against a scripted local server like vercel-drives' `tests/api.rs`, with its specs added to [[tests]] and its behaviour recorded here.

| PR | Contents | Needs |
|---|---|---|
| 0a | vercel-core: hoist project credentials (token, team, project, provider, default chain) out of vercel-drives; Drives keeps its names as aliases (done) | |
| 0b | vercel-core: move Blob's streaming body and idle-timeout plumbing to core as `transfer` (done) | |
| 0c | vercel-core: no `TCP_USER_TIMEOUT` on the pool, so responses silent for 30 s survive (branch `sully/core-keepalive`) | |
| 1 | Crate, client, request path, errors; `Sandbox`/`Session` types and handles; create, get, get-or-create, resume, list, update, delete, fork; stop, extend timeout; sessions list; wait-for-running; shared resume; mounts via vercel-drives (done) | 0a |
| 2 | Network policy types, validation, readback; live update ordering (done) | 1 |
| 3 | Commands: frame decoder, `Command`, `output`, `status`, `spawn`, `wait`, `try_wait`, `kill`, `signal`, list and reattach (done) | 1 |
| 4 | Output streams: logs endpoint, demultiplexer, `ChildStdout`/`ChildStderr`, reconnect by offsets, `wait_with_output` (done) | 3 |
| 4.5 | Interrupted-run fallback: a run stream that breaks after its first record continues from the logs endpoint and a waiting GET; waits and logs reconnect in a loop across the server's 5-minute silence cut (done; branch `sully/sandbox-reconnect`) | 4 |
| 4.6 | Streaming `read_dir`, deferred: entries read as the listing arrives from the spawned helper's stdout, so a listing is never held whole and the 64 MiB cap goes. Built and measured no faster; deferred for its extra failure modes until a listing past the cap matters ([[sandbox#Rust Design#File API#Command-backed calls]]) | 4, 7 |
| 5 | Stdin: `ChildStdin`, offset protocol and retries, closing on `wait` (done) | 3 |
| 6 | Native files: `read`, `write`, `write_files`, `create_dir(_all)`, `open`, `write_from`, `upload`, `download`; archive encoder (done) | 1, 0b |
| 7 | Command-backed files: `try_exists`, `metadata`, `read_dir`, `remove_*`, `rename`, `copy`, `set_permissions`; `Error::Fs` and `io_error_kind` (done) | 3, 6 |
| 8 | Snapshots: `snapshot()`, list, get, delete, snapshot source, expiration and retention, `currentSnapshotId` on update (done) | 1 |
| 9 | PTY behind `pty` | 1 |
| 10 | Users: `user(name)`, `create_user`, commands through `run.py`, user file calls and staged uploads, `NoSuchUser` and `UserExists` ([[sandbox#Rust Design#Users]]) (done; branch `sully/sandbox-users`) | 5, 7 |
| 11 | Examples | all |

PRs 2, 3, 6, 8 and 9 are independent of each other once 1 lands. Out of scope unless asked: OAuth device login, Workflow serialization, the proxy JWT verifier, a mock crate, the TypeScript snapshot tree.

## Open Questions

Decisions to settle before or during the PRs they affect; each changes the public API or observable behaviour.

- Create (1, built): it waits for `running` as Python does. Add an opt-out matching TypeScript?
- Detached start (3, built): retries only connect failures and `429`, where Python also retries other transport errors and `5xx`. Settled unless the API gains an idempotency key.
- Paths (6): `AsRef<str>` as proposed, or `AsRef<Path>` for a closer tokio match?
- Stdio (4, 5): is omitting `inherit()` acceptable, or should `status()` copy output to the local process as Python's `run_command` does by default? `status()` discards it today.
- Unread output (4, built): unbounded buffering for a pipe that is not read while the other is. Add a bound with pipe-like backpressure?
- Users (10, built): give `CommandInfo` a `user` field from the unwrapped helper argv?
- API base: the sandbox API is `https://vercel.com/api` while Drives uses `https://api.vercel.com`; confirm both stay.
