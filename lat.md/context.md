# Context

vercel-context gathers where a Vercel application runs into one dependency: the deployment's configuration ([[env]]) and the request it is handling ([[headers]]).

SDK crates that act for a deployment need both: vercel-oidc, for example, reads the token variables from an `Env` and the `x-vercel-oidc-token` header from the current `RequestContext`. Depending on vercel-context gives them, and applications, one crate and one import path for both halves.

The crate has no code of its own. It re-exports vercel-env as `env` and vercel-headers as `headers`, plus their types at the root (`Env`, `EnvBuilder`, `RequestContext`, `header`), so the two halves stay separately usable and versioned while consumers see a single surface.
