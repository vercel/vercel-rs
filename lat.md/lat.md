This directory defines the high-level concepts, business logic, and architecture of this project using markdown. It is managed by [lat.md](https://www.npmjs.com/package/lat.md) — a tool that anchors source code to these definitions. Install the `lat` command with `npm i -g lat.md` and run `lat --help`.

- [[dev-process]] — principles, workflow, commands, coding and testing conventions, license
- [[review]] — self-review method: contracts, execution paths, counterexamples and evidence
- [[api-design]] — Rusty interfaces: behaviour parity, not interface parity; deviation log
- [[architecture]] — workspace layout, crates and scope
- [[runtime]] — tokio-only async, blocking facade, axum compatibility rules
- [[portability]] — static musl builds, Rust-native deps, TLS/DNS/allocator policy
- [[build-speed]] — dependency policy, crate splitting, profiles, CI and release
- [[blob]] — Vercel Blob behaviour: auth, endpoints, headers, retries, multipart, errors
- [[standards]] — lints, secrets handling, input validation, docs, commit conventions
- [[tests]] — test specifications enforced via `@lat:` comments in test code
