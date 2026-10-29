This directory defines the high-level concepts, business logic, and architecture of this project using markdown. It is managed by [lat.md](https://www.npmjs.com/package/lat.md) — a tool that anchors source code to these definitions. Install the `lat` command with `npm i -g lat.md` and run `lat --help`.

- [[dev-process]] — principles, workflow, commands, coding and testing conventions, license
- [[api-design]] — Rusty interfaces: behaviour parity, not interface parity; deviation log
- [[architecture]] — workspace layout, crates and scope
- [[runtime]] — tokio-only async, blocking facade, axum compatibility rules
- [[portability]] — static musl builds, Rust-native deps, TLS/DNS/allocator policy
- [[build-speed]] — dependency policy, crate splitting, profiles, CI and release
- [[releases]] — release-plz automation, Cargo alpha/stable versions, release review and tool-native cancellation/retry
- [[pr-policy-tests]] — small workflow checks for migration notes and explicit release acknowledgment
- [[oidc]] — OIDC tokens: lookup order, development refresh, exchange cache, fail-closed verification, signing-key cache, identity
- [[context]] — one dependency gathering deployment configuration and the request scope
- [[env]] — deployment configuration as an `Env` value: snapshotting, secrets, accessors
- [[headers]] — the request scope: the current request's headers for code that cannot receive them
- [[blob]] — Vercel Blob behaviour: auth, endpoints, headers, retries, multipart, errors
- [[sandbox]] — planning notes for a future Sandbox crate: wire protocol, SDK divergences, proposed shape
- [[standards]] — lints, secrets handling, input validation, docs, commit conventions
- [[tests]] — test specifications enforced via `@lat:` comments in test code
