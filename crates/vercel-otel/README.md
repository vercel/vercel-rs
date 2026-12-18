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

Then extract the context of each request from its headers with the global
propagator and start the server span from it, as OpenTelemetry HTTP server
instrumentation does. Spans started from that context are sent to Vercel
when they end. The platform drops spans that end after the request: await
spawned tasks, or run them with `wait_until`.

With `tracing`, use `tracing-opentelemetry` with a tracer of this provider,
and call `set_parent` with the extracted context on the request's span
before you enter it.
