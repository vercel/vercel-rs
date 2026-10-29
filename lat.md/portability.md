# Portability

Applications using vercel-rs must be able to ship fully static binaries (e.g. musl targets, `FROM scratch` images) with no dynamic system library dependencies.

## Static musl Builds

Every crate must build for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, producing statically linked binaries.

Note on "no libc": Rust `std` on Linux always uses a libc, so the goal is no *dynamic* libc — musl is linked statically (the default for Rust musl targets). This is what lets binaries run in `scratch`/distroless images.

## Rust-Native Dependencies

Prefer pure-Rust crates over C libraries; never link a system dynamic library.

- Banned in the default graph: `openssl-sys`, `openssl`, `native-tls`, `libz-sys`, `zstd-sys`, `curl`.
- Statically compiled C/asm is tolerated only without a production-ready Rust alternative. Today that is just crypto: `aws-lc-rs` (default) or `ring` (opt-in). Both need only a C compiler, so they build natively on musl and cross-compile from glibc with `musl-tools` or `cargo zigbuild`; no cmake, Go or NASM.
- vercel-oidc reuses the same provider for RS256 verification and SHA-256 instead of adding a crypto crate ([[oidc#Crypto]]).
- Watch list: pure-Rust rustls crypto providers (`rustls-rustcrypto`, `graviola`) could replace the C crypto once production-ready.
- Compression uses pure-Rust backends only: `miniz_oxide` (via `flate2`) for gzip/deflate and `brotli`/`brotli-decompressor`; `zstd` stays out because `zstd-sys` is C.

## TLS

TLS uses rustls, configured by vercel-core, and trusts the host's certificate store first so the SDK works behind enterprise TLS-terminating proxies. Its crypto providers statically build C/assembly.

[[crates/vercel-core/src/tls.rs#configure]] hands reqwest a preconfigured `ClientConfig`. Crypto provider precedence: an app-installed process default, then aws-lc-rs (default), then `ring` (opt-in). We never install a global provider.

### Crypto Provider

The default provider is aws-lc-rs: secure out of the box, no setup for users, and still statically buildable for musl.

- **Secure**: rustls' and reqwest's own default. Maintained by AWS, FIPS-capable, and prefers the X25519MLKEM768 post-quantum hybrid key exchange ([[tests#vercel-core#Negotiates post-quantum key exchange]]); `ring` has no ML-KEM.
- **No setup**: reqwest's `rustls` feature is on, so reqwest has a built-in provider. Cargo unifies features across the build, and with `ring` via `rustls-no-provider` instead, any plain `reqwest::Client::new()` in the application panicked ([[tests#vercel-core#Plain reqwest clients need no provider setup]]). A library cannot install a provider early enough to prevent that.
- **Portable**: aws-lc-sys ships pre-generated bindings for x86_64/aarch64 Linux glibc and musl, macOS and Windows, so it builds with just a C compiler. Verified: native Alpine (arm64, amd64), glibc to musl cross builds with `musl-tools` (no cmake), and static binaries running in `scratch`.
- **Cost**: about 6 s more on a cold build of vercel-core (11 s vs 5 s, measured); incremental builds are unaffected. `ring` stays opt-in for targets aws-lc-rs does not support.

### Trust Roots

Roots come from the host store (`native-roots`, default), with bundled Mozilla roots (`webpki-roots`, default) used only when the host store is empty.

| Host | Source | `SSL_CERT_FILE` / `SSL_CERT_DIR` |
|---|---|---|
| macOS / iOS | OS verifier (Keychain, MDM roots, trust settings) via rustls-platform-verifier | added to the OS store |
| Windows | OS verifier (system store, Group Policy roots) | added to the OS store |
| Linux / BSD (glibc and musl) | system CA bundle via rustls-native-certs (pure-Rust file reads) | replace the system bundle (OpenSSL semantics) |
| other | bundled roots | ignored |

- Extra roots from [[crates/vercel-core/src/tls.rs#TlsConfig]] (PEM or DER) are always trusted on top.
- Verification is never weakened: no `danger_accept_invalid_certs` or custom always-accept verifiers.
- Empty host store (e.g. `FROM scratch` without a CA bundle): bundled roots plus a `tracing` warning. Disabling `webpki-roots` turns that into a hard error, for deployments that must trust only the host.
- No `native-tls` feature; users needing it can inject their own `reqwest::Client`.

### Proxies

HTTP(S) proxies are honoured so enterprise egress works without code changes.

reqwest always reads `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`; SDK code must never call `.no_proxy()`. The opt-in `system-proxy` feature also reads macOS/Windows system proxy settings. A TLS-intercepting proxy additionally needs its CA trusted, see [[portability#TLS#Trust Roots]].

## DNS

Name resolution uses the system resolver by default, with a pure-Rust resolver available as an opt-in feature.

musl's resolver differs from glibc (no NSS/mDNS, different fallback behaviour). The `hickory-dns` feature switches reqwest to the pure-Rust hickory resolver; it is opt-in because it adds noticeable compile time ([[build-speed]]).

## Allocator

Library crates never set a `#[global_allocator]`; allocator choice belongs to the application.

musl's default allocator is slow under multi-threaded contention. Docs should suggest a Rust-native allocator choice for apps that care, but the SDK stays neutral.

## Verification In CI

CI proves portability on every change instead of trusting it. The `musl` job runs `scripts/ci-musl.sh`, which also works locally with Docker.

- Build and test the workspace in `rust:<pinned>-alpine` (native musl), as a non-root user.
- Assert test binaries are statically linked (`file`).
- Run them in an empty `scratch` image: the private-CA tests, plus a real public TLS handshake that must succeed via the bundled-roots fallback.
- Planned: `cargo deny` banning the crates listed in [[portability#Rust-Native Dependencies]].
