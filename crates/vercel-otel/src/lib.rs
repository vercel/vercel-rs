//! OpenTelemetry for Vercel Functions: spans of the application appear in
//! Vercel Tracing, nested under the span of the request. The Rust
//! counterpart of `@vercel/otel`.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! ```no_run
//! # mod vercel_runtime { pub fn report_spans(_: u32, _: &str) {} }
//! # fn main() -> Result<(), vercel_otel::vercel_core::Error> {
//! use vercel_otel::opentelemetry::global;
//! use vercel_otel::vercel_core::Context;
//!
//! let ctx = Context::from_env()?;
//! let provider = vercel_otel::tracer_provider(&ctx)
//!     .service_name("my-app")
//!     .report_spans_with(vercel_runtime::report_spans)
//!     .build();
//!
//! // The app, not this crate, installs the OpenTelemetry globals.
//! global::set_tracer_provider(provider.clone());
//! global::set_text_map_propagator(vercel_otel::propagator());
//! # Ok(()) }
//! ```
//!
//! # Server span with `tracing`
//!
//! With `tracing` and `tracing-opentelemetry`, attach the layer to a tracer of
//! this provider, extract the parent with [`propagator`], and call `set_parent`
//! before the span is entered:
//!
//! ```rust,ignore
//! use axum::extract::Request;
//! use axum::middleware::Next;
//! use axum::response::Response;
//! use opentelemetry::propagation::TextMapPropagator as _;
//! use opentelemetry::trace::TracerProvider as _;
//! use opentelemetry_http::HeaderExtractor;
//! use tracing::Instrument as _;
//! use tracing_opentelemetry::OpenTelemetrySpanExt as _;
//! use tracing_subscriber::layer::SubscriberExt as _;
//! use tracing_subscriber::util::SubscriberInitExt as _;
//!
//! // At startup, after building `provider`:
//! tracing_subscriber::registry()
//!     .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("my-app")))
//!     .init();
//!
//! // Per-request Axum middleware:
//! async fn server_span(req: Request, next: Next) -> Response {
//!     let parent = vercel_otel::propagator().extract(&HeaderExtractor(req.headers()));
//!     let span = tracing::info_span!("http.request", otel.kind = "server");
//!     let _ = span.set_parent(parent);
//!     next.run(req).instrument(span).await
//! }
//! ```
//!
//! # How spans reach Vercel Tracing
//!
//! - The HTTP server span of a request is extracted from the request headers
//!   with [`propagator`], as OpenTelemetry server instrumentation does. The
//!   [`VercelRuntimePropagator`] in it makes the platform's span of the
//!   request the parent, and records the request in the context.
//! - Each span started from that context, in the handler, a spawned task or
//!   `wait_until` work, is sent when it ends, if it is sampled, through the
//!   function given to [`report_spans_with`](TracerProviderBuilder::report_spans_with)
//!   (`vercel_runtime::report_spans` on the Vercel Rust runtime).
//!
//! Nothing is buffered, so there is nothing to flush. When no report function
//! is set (outside Vercel), no span is sent to Vercel, but other span
//! processors still get them.
//!
//! A span is not stored in Vercel Tracing in three cases:
//!
//! - **No request in the `Context`**: a span started outside a request, a new
//!   root span inside a handler, or a `tracing` span entered before
//!   `set_parent`.
//! - **A span that ends in a task that nobody awaits**: it arrives after the
//!   request's `end` message (Lambda drops it and Hive marks it unstored).
//!   Await spawned tasks or run them with `wait_until`.
//! - **With `tracing`, a span that a child in such a task holds open**: the
//!   child keeps the parent `tracing` span alive past `end`, so both arrive
//!   late.
//!
//! # Index
//!
//! | | |
//! |---|---|
//! | Setup | [`tracer_provider`] and its [`TracerProviderBuilder`] |
//! | Propagation | [`propagator`] and [`VercelRuntimePropagator`] |
//! | Re-exports | [`opentelemetry`], [`opentelemetry_sdk`], [`vercel_core`] |
#![cfg_attr(docsrs, feature(doc_cfg))]

mod encode;
mod processor;
mod propagator;

use std::fmt;
use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use opentelemetry_sdk::trace::{SdkTracerProvider, ShouldSample, SpanProcessor};
use percent_encoding::percent_decode_str;
use vercel_core::Context;
use vercel_core::env::Env;

pub use propagator::VercelRuntimePropagator;

pub use opentelemetry;
pub use opentelemetry_sdk;
pub use vercel_core;

/// Starts a tracer provider that sends spans to Vercel Tracing.
///
/// The resource attributes come from `ctx`'s environment when
/// [`build`](TracerProviderBuilder::build) runs.
pub fn tracer_provider(ctx: &Context) -> TracerProviderBuilder {
    TracerProviderBuilder {
        env: ctx.env().clone(),
        service_name: None,
        attributes: Vec::new(),
        report: None,
        inner: SdkTracerProvider::builder(),
    }
}

/// The global propagator for a Vercel Function: W3C Trace Context and
/// Baggage, then [`VercelRuntimePropagator`], so that the platform's span
/// wins over a client's `traceparent`.
pub fn propagator() -> TextMapCompositePropagator {
    TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
        Box::new(BaggagePropagator::new()),
        Box::new(VercelRuntimePropagator::new()),
    ])
}

/// Configures an OpenTelemetry [`SdkTracerProvider`] for a Vercel Function.
/// Made by [`tracer_provider`].
pub struct TracerProviderBuilder {
    env: Env,
    service_name: Option<String>,
    attributes: Vec<KeyValue>,
    report: Option<processor::Report>,
    inner: opentelemetry_sdk::trace::TracerProviderBuilder,
}

impl TracerProviderBuilder {
    /// The `service.name` resource attribute. `OTEL_SERVICE_NAME` wins over
    /// it; without either it is `app`.
    pub fn service_name(mut self, name: impl Into<String>) -> Self {
        self.service_name = Some(name.into());
        self
    }

    /// Adds resource attributes. They win over the `VERCEL_*` ones, and
    /// `OTEL_RESOURCE_ATTRIBUTES` wins over them.
    pub fn resource_attributes(mut self, attributes: impl IntoIterator<Item = KeyValue>) -> Self {
        self.attributes.extend(attributes);
        self
    }

    /// The sampler. The default is OpenTelemetry's: sample a span when its
    /// parent is sampled, and every root span. The platform's span of a
    /// request is always sampled.
    pub fn sampler(mut self, sampler: impl ShouldSample + 'static) -> Self {
        self.inner = self.inner.with_sampler(sampler);
        self
    }

    /// Adds a span processor, for example a batch processor with an OTLP
    /// exporter to send the spans to another backend too.
    pub fn span_processor(mut self, processor: impl SpanProcessor + 'static) -> Self {
        self.inner = self.inner.with_span_processor(processor);
        self
    }

    /// The function that sends the spans of a request: on the Vercel Rust
    /// runtime, `vercel_runtime::report_spans`.
    ///
    /// It gets the request ID and an OTLP/JSON `resourceSpans` array with one
    /// span, and runs in the task that ends the span. Without it, no span is
    /// sent to Vercel.
    pub fn report_spans_with(mut self, report: impl Fn(u32, &str) + Send + Sync + 'static) -> Self {
        self.report = Some(Arc::new(report));
        self
    }

    /// Builds the tracer provider. It sets no global; the app passes it to
    /// `opentelemetry::global::set_tracer_provider` if it wants one.
    pub fn build(self) -> SdkTracerProvider {
        let resource = resource(&self.env, self.service_name, self.attributes);
        let mut inner = self.inner.with_resource(resource);
        if let Some(report) = self.report {
            inner = inner.with_span_processor(processor::VercelSpanProcessor::new(report));
        }
        inner.build()
    }
}

impl fmt::Debug for TracerProviderBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TracerProviderBuilder")
            .field("service_name", &self.service_name)
            .field("attributes", &self.attributes)
            .field("report", &self.report.is_some())
            .finish_non_exhaustive()
    }
}

/// The resource attributes of `@vercel/otel` that the Python port keeps.
/// Later entries win: defaults, `VERCEL_*`, the builder's attributes,
/// `OTEL_RESOURCE_ATTRIBUTES`, then `OTEL_SERVICE_NAME`.
fn resource(env: &Env, service_name: Option<String>, attributes: Vec<KeyValue>) -> Resource {
    const FROM_ENV: [(&str, &str); 8] = [
        ("env", "VERCEL_ENV"),
        ("vercel.region", "VERCEL_REGION"),
        ("vercel.sha", "VERCEL_GIT_COMMIT_SHA"),
        ("vercel.host", "VERCEL_URL"),
        ("vercel.branch_host", "VERCEL_BRANCH_URL"),
        ("vercel.deployment_id", "VERCEL_DEPLOYMENT_ID"),
        ("service.version", "VERCEL_DEPLOYMENT_ID"),
        ("vercel.project_id", "VERCEL_PROJECT_ID"),
    ];
    let mut all = vec![
        KeyValue::new("service.name", service_name.unwrap_or_else(|| "app".into())),
        KeyValue::new("vercel.runtime", "rust"),
    ];
    all.extend(FROM_ENV.iter().filter_map(|&(key, var)| {
        env.get(var)
            .map(|value| KeyValue::new(key, value.to_owned()))
    }));
    all.extend(attributes);
    all.extend(
        env.get("OTEL_RESOURCE_ATTRIBUTES")
            .into_iter()
            .flat_map(|list| list.split(','))
            .filter_map(parse_resource_attribute),
    );
    if let Some(name) = env.get("OTEL_SERVICE_NAME") {
        all.push(KeyValue::new("service.name", name.to_owned()));
    }
    Resource::builder_empty().with_attributes(all).build()
}

/// One `key=value` of `OTEL_RESOURCE_ATTRIBUTES`, the value percent-encoded.
fn parse_resource_attribute(entry: &str) -> Option<KeyValue> {
    let (key, value) = entry.split_once('=')?;
    let key = key.trim();
    let value = percent_decode_str(value.trim()).decode_utf8().ok()?;
    (!key.is_empty()).then(|| KeyValue::new(key.to_owned(), value.into_owned()))
}

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
