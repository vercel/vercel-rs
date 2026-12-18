# OpenTelemetry

vercel-otel is the Rust counterpart of `@vercel/otel` and Python's `vercel-otel`: spans of a Vercel Function appear in Vercel Tracing under the platform's span of the request.

Its scope is the Python port's: `service.name`, resource attributes from `VERCEL_*`, the Vercel propagator after W3C, export of ended sampled spans through the runtime, and the app's sampler and span processors. No OTLP export to other backends, logs, metrics or HTTP client instrumentation.

## Runtime Split

The Vercel Rust runtime (`vercel_runtime`) owns the only IPC connection and has no OpenTelemetry dependency; this crate owns OpenTelemetry and has no runtime dependency.

- The runtime adds one function, `vercel_runtime::report_spans(request_id: u32, resource_spans: &str)`. It writes one `otel-spans` IPC message for the request. It is a free function because spans end in spawned tasks too, where no `AppState` is at hand.
- The app joins the two once, at startup: `tracer_provider(&ctx).report_spans_with(vercel_runtime::report_spans)` ([[crates/vercel-otel/src/lib.rs#TracerProviderBuilder#report_spans_with]]). The function type uses only `u32` and `&str`, so neither crate names the other.
- Rejected: an optional `vercel_runtime` dependency behind a feature (a crate of another repository, with `hyper/full` and `tokio/full`, in this workspace's lock file); a trait (neither crate can implement it for the other's type); a closure per request taken from `AppState` (glue code in every app).

## Request Routing

A span must be sent for its request, but `SpanProcessor::on_end` gets no context. The request ID travels in the OpenTelemetry `Context`, from the request headers to `on_start`.

- [[crates/vercel-otel/src/propagator.rs#VercelRuntimePropagator]] reads `x-vercel-internal-request-id` from the carrier and stores it in the extracted context. It also makes `x-vercel-internal-trace-id` and `x-vercel-internal-span-id` the sampled remote parent when both are non-zero hex of the right length (either case, as Python lowercases).
- [[crates/vercel-otel/src/processor.rs#VercelSpanProcessor]] reads the ID from the parent context in `on_start`, keeps it by span ID, and takes it back in `on_end`. A span started from the request's context keeps its request in a spawned task or in `wait_until` work.
- A span started from a context without the ID (outside a request, or a new root) is not sent to Vercel; other processors still get it.
- Rejected: a task-local in the runtime ("No task-locals", [[architecture#Crates#vercel-core#Context]]), and a table by trace ID (concurrent requests of one trace on one instance would mix).

## Setup

[[crates/vercel-otel/src/lib.rs#tracer_provider]] returns a builder whose `build()` gives a plain `SdkTracerProvider`; [[crates/vercel-otel/src/lib.rs#propagator]] gives W3C Trace Context, Baggage, then the Vercel propagator.

The crate sets no global. The app calls `opentelemetry::global::set_tracer_provider` and `set_text_map_propagator`, as it installs any other default ([[api-design#Deviation Log]]). There is no error type: nothing in setup can fail.

Resource attributes, later rows winning: `service.name` (the builder's, else `app`) and `vercel.runtime = rust`; `env`, `vercel.region`, `vercel.sha`, `vercel.host`, `vercel.branch_host`, `vercel.deployment_id`, `service.version`, `vercel.project_id` from `VERCEL_*`; the builder's attributes; `OTEL_RESOURCE_ATTRIBUTES` (percent-decoded); `OTEL_SERVICE_NAME`. All are read from the context's environment.

## Tracing and Tower

The crate has no layer and no cargo feature for `tracing` or `tower`: an app already has its server instrumentation, and only the propagator and the provider are Vercel's.

- With the OpenTelemetry API, a middleware extracts the context from the headers with the global propagator and starts the server span from it.
- With `tracing`, `tracing-opentelemetry` uses a tracer of this provider; call `set_parent` with the extracted context before the request's span is entered, because the layer starts the OpenTelemetry span lazily.

## Timing

The platform drops spans that arrive after the request's `end` message, so each span is sent from `on_end`, in the task that ends it, with nothing buffered.

- `vercel_runtime` sends `end` when the handler has returned and the request's `wait_until` work has settled. A span that ends in the handler, in an awaited spawned task or in `wait_until` work arrives in time.
- A span that ends in a spawned task that nobody awaits can arrive after `end`; Lambda drops it and Hive stores it as not part of the request. The docs tell users to await such tasks or use `wait_until`.
- `force_flush` and `shutdown` have nothing to do. There is no batch processor and no hidden task, so a `current_thread` runtime is safe. The write is a short blocking write to a local socket, as the runtime's log and metric messages are.

## Wire Format

[[crates/vercel-otel/src/encode.rs#resource_spans]] writes one span per message, in the subset that the platform's strict deserializer accepts; one bad span would drop the whole message.

Lower-case hex IDs, `parentSpanId` absent for a root, numeric `kind` (1 to 5) and `status.code` (0 to 2), decimal-string times, `attributes` and `events` always present (links too), `intValue` as a JSON integer, a non-finite double as `stringValue`, and never `flags`, `schemaUrl` or `bytesValue`.
