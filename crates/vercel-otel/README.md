# vercel-otel

OpenTelemetry for [Vercel Functions](https://vercel.com/docs/functions): spans of the application appear in [Vercel Tracing](https://vercel.com/docs/tracing), nested under the span of the request. The Rust counterpart of `@vercel/otel`.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

## Set up

```rust,no_run
# mod vercel_runtime { pub fn report_spans(_: u32, _: &str) {} }
use vercel_otel::opentelemetry::global;
use vercel_otel::vercel_core::Context;

fn main() -> Result<(), vercel_otel::vercel_core::Error> {
    let ctx = Context::from_env()?;
    let provider = vercel_otel::tracer_provider(&ctx)
        .service_name("my-app")
        .report_spans_with(vercel_runtime::report_spans)
        .build();

    // The app, not this crate, installs the OpenTelemetry globals.
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(vercel_otel::propagator());
    Ok(())
}
```

## Server span with `tracing`

Wire `tracing-opentelemetry` to a tracer of this provider, extract the parent
context from the request headers with `vercel_otel::propagator()`, and call
`set_parent` before the server span is entered:

```rust,ignore
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_http::HeaderExtractor;
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

// At startup, after building `provider`:
tracing_subscriber::registry()
    .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("my-app")))
    .init();

// Per-request Axum middleware:
async fn server_span(req: Request, next: Next) -> Response {
    let parent = vercel_otel::propagator().extract(&HeaderExtractor(req.headers()));
    let span = tracing::info_span!("http.request", otel.kind = "server");
    let _ = span.set_parent(parent);
    next.run(req).instrument(span).await
}
```

## When a span is not stored

Spans are sent synchronously when they end, with no buffer. A span is not
stored in Vercel Tracing in three cases:

- **No request in the `Context`**: a span started outside a request, a new root
  span inside a handler, or a `tracing` span entered before `set_parent`.
- **A span that ends in a task that nobody awaits**: it arrives after the
  request's `end` message (Lambda drops it and Hive marks it unstored). Await
  spawned tasks or run background work with `AppState::wait_until`.
- **With `tracing`, a span that a child in such a task holds open**: the child
  keeps the parent `tracing::Span` alive past `end`, so both arrive late.
