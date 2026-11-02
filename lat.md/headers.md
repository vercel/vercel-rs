# Headers

vercel-headers exposes the Vercel request headers of the request being handled. Vercel passes request-scoped data, such as the deployment's OIDC token, in headers.

## Request Scope

[[crates/vercel-headers/src/request.rs#RequestContext]] carries the current request's headers through a tokio task-local, for code that cannot receive them as an argument.

The motivating case: a token provider inside an SDK client takes no request ([[crates/vercel-core/src/token.rs#TokenProvider]]), yet a deployment's OIDC token arrives in the request's `x-vercel-oidc-token` header (`header::OIDC_TOKEN`). This is the exception [[api-design#Rust Idioms]] allows for `task_local!`; explicit `&HeaderMap` parameters remain preferred.

- `RequestContext::new(headers).scope(future)` sets the context; `RequestContext::current()` reads the innermost one.
- Scopes nest, end with their future, and are not inherited by spawned tasks; scope a spawned future explicitly if it needs the context.
- There is no global setter: a context exists only inside its scope.
- `Debug` prints header names only, since values can be credentials.
