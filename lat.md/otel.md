# OpenTelemetry

vercel-otel is the Rust counterpart of `@vercel/otel` and Python's `vercel-otel`: spans of a Vercel Function appear in Vercel Tracing under the platform's span of the request.

Its scope is the Python port's: `service.name`, resource attributes from `VERCEL_*`, the Vercel propagator after W3C, export of ended sampled spans through the runtime, and the app's sampler and span processors. No OTLP export to other backends, logs, metrics or HTTP client instrumentation.

## Runtime Split

The Vercel Rust runtime (`vercel_runtime`) owns the only IPC connection and has no OpenTelemetry dependency; this crate owns OpenTelemetry and has no runtime dependency.

- The runtime adds one function, `vercel_runtime::report_spans(request_id: u32, resource_spans: &str)`. It writes one `otel-spans` IPC message for the request. It is a free function because spans end in spawned tasks too, where no `AppState` is at hand.
- The app joins the two once, at startup: `tracer_provider(&ctx, vercel_runtime::report_spans)` ([[crates/vercel-otel/src/lib.rs#tracer_provider]]). The function type uses only `u32` and `&str`, so neither crate names the other.
- Rejected: an optional `vercel_runtime` dependency behind a feature (a crate of another repository, with `hyper/full` and `tokio/full`, in this workspace's lock file); a trait (neither crate can implement it for the other's type); a closure per request taken from `AppState` (glue code in every app).

## Request Routing

A span must be sent for its request, but `SpanProcessor::on_end` gets no context. The request ID travels in the OpenTelemetry `Context`, from the request headers to `on_start`.

- [[crates/vercel-otel/src/propagator.rs#VercelRuntimePropagator]] reads `x-vercel-internal-request-id` from the carrier and stores it in the extracted context. It also makes `x-vercel-internal-trace-id` and `x-vercel-internal-span-id` the sampled remote parent when both are non-zero hex of the right length (either case, as Python lowercases).
- [[crates/vercel-otel/src/processor.rs#VercelSpanProcessor]] reads the ID from the parent context in `on_start`, keeps it by span ID, and takes it back in `on_end`. A span started from the request's context keeps its request in a spawned task or in `wait_until` work.
- A span started from a context without the ID (outside a request, or a new root) is not sent to Vercel; other processors still get it.
- Rejected: a task-local in the runtime ("No task-locals", [[architecture#Crates#vercel-core#Context]]), and a table by trace ID (concurrent requests of one trace on one instance would mix).

## Setup

[[crates/vercel-otel/src/lib.rs#tracer_provider]] returns a [[crates/vercel-otel/src/lib.rs#Builder]] whose `build()` gives a plain `SdkTracerProvider`; [[crates/vercel-otel/src/lib.rs#propagator]] gives W3C Trace Context, Baggage, then the Vercel propagator.

The crate sets no global. The app calls `opentelemetry::global::set_tracer_provider` and `set_text_map_propagator`, as it installs any other default ([[api-design#Deviation Log]]). There is no error type: nothing in setup can fail.

Resource attributes, later rows winning: `service.name` (the builder's, else `app`) and `vercel.runtime = rust`; `env`, `vercel.region`, `vercel.sha`, `vercel.host`, `vercel.branch_host`, `vercel.deployment_id`, `service.version`, `vercel.project_id` from `VERCEL_*`; the builder's attributes; `OTEL_RESOURCE_ATTRIBUTES` (percent-decoded); `OTEL_SERVICE_NAME`. All are read from the context's environment.

The default sampler is OpenTelemetry's `ParentBased(AlwaysOn)` (as in the Python port; `@vercel/otel` uses `always_on`), so an unsampled client `traceparent` without platform headers is not sampled unless `.sampler(..)` overrides it. `SdkTracerProvider::builder()` also reads `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG`, and the `OTEL_SPAN_*_COUNT_LIMIT` span limit variables from the process environment rather than `Context` ([[api-design#Deviation Log]]).

## Tracing and Tower

The crate has no layer and no cargo feature for `tracing` or `tower`: an app already has its server instrumentation, and only the propagator and the provider are Vercel's.

- With the OpenTelemetry API, a middleware extracts the context from the headers with the global propagator and starts the server span from it.
- With `tracing` and `tracing-opentelemetry`, attach the layer to `provider.tracer("my-app")`, extract the parent context with `vercel_otel::propagator().extract(&HeaderExtractor(req.headers()))`, create the server span (`tracing::info_span!("http.request", otel.kind = "server")`), call `span.set_parent(parent)` before the span is entered (the layer starts the OpenTelemetry span lazily), and run `next.run(req).instrument(span).await`.

## Timing

The platform drops spans that arrive after the request's `end` message, so each span is sent from `on_end`, in the task that ends it, with nothing buffered.

- `vercel_runtime` sends `end` when the handler has returned and the request's `wait_until` work has settled. A span that ends in the handler, in an awaited spawned task or in `wait_until` work arrives in time.
- A span is not stored in three cases:
  - No request in the `Context` (outside a request, a new root inside a handler, or a `tracing` span entered before `set_parent`).
  - A span that ends in a task that nobody awaits (the platform does not store a span that arrives after the request's `end` message; await the task or use `wait_until`).
  - With `tracing`, a span that a child in such a task holds open (the child keeps the parent `tracing` span alive past `end`, so both arrive late).
- `force_flush` and `shutdown` have nothing to do. There is no batch processor and no hidden task, so a `current_thread` runtime is safe. The write is a short blocking write to a local socket, as the runtime's log and metric messages are.

## Wire Format

[[crates/vercel-otel/src/encode.rs#resource_spans]] writes one span per message, in the subset that the platform's strict deserializer accepts; one bad span would drop the whole message.

Resource attributes are sorted by key, empty `scope.version` is omitted, IDs are lower-case hex, `parentSpanId` is absent for a root, `kind` (1 to 5) and `status.code` (0 to 2) are numeric, times are decimal strings, `attributes` and `events` are always present (links too), `intValue` is a JSON integer, a non-finite double is a `stringValue`, and `flags`, `schemaUrl` and `bytesValue` are never emitted.
