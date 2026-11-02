# Env

vercel-env holds a deployment's configuration from the environment as an explicit value. It is the configuration source the other SDK crates build on, and holds only what they consume.

## Configuration As A Value

Configuration comes from the environment, 12-factor style, but is read once at the application's edge and then passed around as an explicit [[crates/vercel-env/src/env.rs#Env]].

SDK client builders accept an `Env` instead of reading the process environment themselves. This keeps configuration visible at construction, lets tests and hosts that configure applications differently supply a map, and avoids mutating the process environment: `std::env::set_var` is `unsafe` in edition 2024 and the workspace forbids `unsafe` code.

- [[crates/vercel-env/src/env.rs#Env#from_env]] snapshots only the variables the SDKs use: every `VERCEL_*`, the per-user data directory variables (`XDG_*`, `APPDATA`, `LOCALAPPDATA`) and the home directory. Skipped values are wiped as they are read; values that are not UTF-8 count as unset.
- [[crates/vercel-env/src/env.rs#EnvBuilder]] and `FromIterator` build snapshots by hand. Empty values count as unset everywhere.
- Snapshots are immutable and shared through an `Arc`, so clones are cheap and every client built from one sees the same values.
- Moving vercel-blob's own variable reads onto `Env` is planned.

### Secrets

Variables that hold credentials are stored as [[crates/vercel-core/src/token.rs#Token]]s, so they are redacted and zeroized like every other secret ([[standards#Secrets Handling]]).

A name holds a credential when it contains `TOKEN`, `SECRET`, `KEY` or `PASSWORD`, unless it ends in `_FILE`: a path to a credential file is not itself a credential. Secrets are read only through `Env::secret` and typed accessors returning `&Token`; `Env::get` returns `None` for them. `Debug` prints variable names, never values, so a misclassified credential cannot leak through logs either.

### Accessors

Typed accessors cover the deployment identity SDK crates consume; `get` and `secret` read any other snapshotted variable.

- `project_id` (`VERCEL_PROJECT_ID`) and `target_env` (`VERCEL_TARGET_ENV`, which names custom environments, else `VERCEL_ENV`).
- `oidc_token` (`VERCEL_OIDC_TOKEN`, a secret) and `oidc_token_file` (`VERCEL_OIDC_TOKEN_FILE`, a path).
- `home_dir`, captured by `from_env` or set on the builder.
