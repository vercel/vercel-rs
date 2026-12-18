//! vercel-otel through its public API: propagation from request headers,
//! the spans sent for a request, and their OTLP/JSON.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{
    Span as _, SpanContext, SpanKind, Status, TraceContextExt, TraceFlags, TraceState, Tracer,
    TracerProvider as _,
};
use opentelemetry::{Context as OtelContext, KeyValue};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Sampler, Span, SpanData, SpanProcessor};
use serde_json::{Value, json};
use vercel_otel::Builder;
use vercel_otel::vercel_core::Context;

const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const SPAN_ID: &str = "b7ad6b7169203331";
const TRACEPARENT: &str = "00-11111111111111111111111111111111-2222222222222222-01";

type Frames = Arc<Mutex<Vec<(u32, Value)>>>;

fn builder(env: &[(&str, &str)], frames: &Frames) -> Builder {
    let env = env.iter().copied().collect();
    let frames = frames.clone();
    vercel_otel::tracer_provider(
        &Context::builder().env(env).build().unwrap(),
        move |id, json| {
            frames
                .lock()
                .unwrap()
                .push((id, serde_json::from_str(json).unwrap()));
        },
    )
}

fn extract(headers: &[(&str, &str)]) -> OtelContext {
    let headers: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    vercel_otel::propagator().extract(&headers)
}

fn request_headers(request_id: &str) -> Vec<(&str, &str)> {
    vec![
        ("x-vercel-internal-trace-id", TRACE_ID),
        ("x-vercel-internal-span-id", SPAN_ID),
        ("x-vercel-internal-request-id", request_id),
    ]
}

fn span(frame: &Value) -> &Value {
    &frame[0]["scopeSpans"][0]["spans"][0]
}

// @lat: [[tests#vercel-otel#Spans of a request are sent for it]]
#[tokio::test]
async fn spans_of_a_request_are_sent_for_it() {
    let frames = Frames::default();
    let provider = builder(&[], &frames).build();
    let tracer = provider.tracer("test");

    let cx = extract(&request_headers("7"));
    let server = tracer
        .span_builder("GET /")
        .with_kind(SpanKind::Server)
        .start_with_context(&tracer, &cx);
    let cx = cx.with_span(server);
    let (task_tracer, task_cx) = (tracer.clone(), cx.clone());
    tokio::spawn(async move { task_tracer.start_with_context("child", &task_cx).end() })
        .await
        .unwrap();
    tracer.start("outside a request").end();
    cx.span().end();

    let frames = frames.lock().unwrap();
    assert_eq!(frames.len(), 2, "{frames:?}");
    let (child, server) = (span(&frames[0].1), span(&frames[1].1));
    assert_eq!((frames[0].0, frames[1].0), (7, 7));
    assert_eq!(server["name"], "GET /");
    assert_eq!(server["kind"], 2);
    assert_eq!(server["traceId"], TRACE_ID);
    assert_eq!(server["parentSpanId"], SPAN_ID);
    assert_eq!(child["traceId"], TRACE_ID);
    assert_eq!(child["parentSpanId"], server["spanId"]);
    assert_eq!(child["kind"], 1);
}

// @lat: [[tests#vercel-otel#The platform span wins over traceparent]]
#[test]
fn the_platform_span_wins_over_traceparent() {
    let mut headers = request_headers("7");
    headers.push(("traceparent", TRACEPARENT));
    let parent = extract(&headers).span().span_context().clone();
    assert_eq!(parent.trace_id().to_string(), TRACE_ID);
    assert_eq!(parent.span_id().to_string(), SPAN_ID);
    assert!(parent.is_sampled() && parent.is_remote());

    let upper = TRACE_ID.to_uppercase();
    let parent = extract(&[
        ("x-vercel-internal-trace-id", &upper),
        ("x-vercel-internal-span-id", SPAN_ID),
    ]);
    assert_eq!(
        parent.span().span_context().trace_id().to_string(),
        TRACE_ID
    );

    // Invalid platform IDs leave the client's parent in place.
    for (trace_id, span_id) in [
        ("00000000000000000000000000000000", SPAN_ID),
        (TRACE_ID, "b7ad6b716920333"),
        (TRACE_ID, "b7ad6b716920333g"),
    ] {
        let parent = extract(&[
            ("traceparent", TRACEPARENT),
            ("x-vercel-internal-trace-id", trace_id),
            ("x-vercel-internal-span-id", span_id),
        ]);
        let parent = parent.span().span_context().clone();
        assert_eq!(
            parent.span_id().to_string(),
            "2222222222222222",
            "{trace_id} {span_id}"
        );
    }
}

// @lat: [[tests#vercel-otel#Resource attributes follow the environment]]
#[test]
fn resource_attributes_follow_the_environment() {
    let resource = |env: &[(&str, &str)], configure: fn(Builder) -> Builder| {
        let frames = Frames::default();
        let tracer = configure(builder(env, &frames)).build().tracer("test");
        tracer
            .start_with_context("op", &extract(&request_headers("1")))
            .end();
        let frames = frames.lock().unwrap();
        let attributes = frames[0].1[0]["resource"]["attributes"].as_array().unwrap();
        let keys: Vec<&str> = attributes
            .iter()
            .map(|kv| kv["key"].as_str().unwrap())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "resource attributes must be sorted by key");
        attributes
            .iter()
            .map(|kv| (kv["key"].as_str().unwrap().to_owned(), kv["value"].clone()))
            .collect::<HashMap<_, _>>()
    };

    let all = resource(
        &[
            ("VERCEL_ENV", "preview"),
            ("VERCEL_REGION", "iad1"),
            ("VERCEL_DEPLOYMENT_ID", "dpl_1"),
            ("VERCEL_URL", ""),
            (
                "OTEL_RESOURCE_ATTRIBUTES",
                "vercel.region=sfo1, team=a%20b,bad",
            ),
            ("OTEL_SERVICE_NAME", "from-env"),
        ],
        |b| {
            b.service_name("from-code")
                .resource_attributes([KeyValue::new("env", "custom")])
        },
    );
    let s = |v: &str| json!({ "stringValue": v });
    assert_eq!(all["service.name"], s("from-env"));
    assert_eq!(all["env"], s("custom"));
    assert_eq!(all["vercel.region"], s("sfo1"));
    assert_eq!(all["team"], s("a b"));
    assert_eq!(all["vercel.deployment_id"], s("dpl_1"));
    assert_eq!(all["service.version"], s("dpl_1"));
    assert_eq!(all["vercel.runtime"], s("rust"));
    assert!(!all.contains_key("vercel.host"));

    assert_eq!(
        resource(&[], |b| b.service_name("from-code"))["service.name"],
        s("from-code")
    );
    assert_eq!(resource(&[], |b| b)["service.name"], s("app"));
}

// @lat: [[tests#vercel-otel#Spans encode in the subset the platform accepts]]
#[test]
fn spans_encode_in_the_subset_the_platform_accepts() {
    let frames = Frames::default();
    let tracer = builder(&[], &frames).build().tracer("test");
    let link = SpanContext::new(
        opentelemetry::trace::TraceId::from_hex(TRACE_ID).unwrap(),
        opentelemetry::trace::SpanId::from_bytes([1; 8]),
        TraceFlags::SAMPLED,
        false,
        TraceState::default(),
    );
    let mut op = tracer
        .span_builder("op")
        .with_kind(SpanKind::Client)
        .with_links(vec![opentelemetry::trace::Link::with_context(link)])
        .start_with_context(&tracer, &extract(&request_headers("4294967295")));
    op.set_attributes([
        KeyValue::new("int", 5_i64),
        KeyValue::new("nan", f64::NAN),
        KeyValue::new("double", 1.5),
        KeyValue::new("bool", true),
        KeyValue::new("list", opentelemetry::Value::Array(vec![1_i64, 2].into())),
    ]);
    op.add_event("event", vec![]);
    op.set_status(Status::error("boom"));
    op.end();

    let frames = frames.lock().unwrap();
    assert_eq!(frames[0].0, u32::MAX);
    let span = span(&frames[0].1);
    assert_eq!(span["kind"], 3);
    assert_eq!(span["status"], json!({ "code": 2, "message": "boom" }));
    assert_eq!(
        span["attributes"],
        json!([
            { "key": "int", "value": { "intValue": 5 } },
            { "key": "nan", "value": { "stringValue": "NaN" } },
            { "key": "double", "value": { "doubleValue": 1.5 } },
            { "key": "bool", "value": { "boolValue": true } },
            { "key": "list", "value": { "arrayValue": { "values": [{ "intValue": 1 }, { "intValue": 2 }] } } },
        ])
    );
    assert_eq!(span["events"][0]["attributes"], json!([]));
    assert_eq!(
        span["links"],
        json!([{ "traceId": TRACE_ID, "spanId": "0101010101010101", "attributes": [] }])
    );
    for time in [
        &span["startTimeUnixNano"],
        &span["endTimeUnixNano"],
        &span["events"][0]["timeUnixNano"],
    ] {
        time.as_str().unwrap().parse::<u64>().unwrap();
    }
    let text = frames[0].1.to_string();
    assert!(
        !text.contains("flags") && !text.contains("schemaUrl"),
        "{text}"
    );

    // An empty scope version is omitted; a non-empty one is kept.
    let scope_frames = Frames::default();
    let provider = builder(&[], &scope_frames).build();
    let empty_version = provider.tracer_with_scope(
        opentelemetry::InstrumentationScope::builder("empty-ver")
            .with_version("")
            .build(),
    );
    empty_version
        .start_with_context("op", &extract(&request_headers("2")))
        .end();
    let with_version = provider.tracer_with_scope(
        opentelemetry::InstrumentationScope::builder("with-ver")
            .with_version("1.2.3")
            .build(),
    );
    with_version
        .start_with_context("op", &extract(&request_headers("2")))
        .end();
    let scope_frames = scope_frames.lock().unwrap();
    assert!(
        scope_frames[0].1[0]["scopeSpans"][0]["scope"]
            .get("version")
            .is_none()
    );
    assert_eq!(
        scope_frames[1].1[0]["scopeSpans"][0]["scope"]["version"],
        "1.2.3"
    );
}

#[derive(Debug, Default)]
struct Counter(Arc<AtomicUsize>);

impl SpanProcessor for Counter {
    fn on_start(&self, _span: &mut Span, _cx: &OtelContext) {}
    fn on_end(&self, _span: SpanData) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }
    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
}

// @lat: [[tests#vercel-otel#The sampler and span processors pass through]]
#[test]
fn the_sampler_and_span_processors_pass_through() {
    let cx = extract(&request_headers("1"));

    let ended = Arc::new(AtomicUsize::new(0));
    let frames = Frames::default();
    let tracer = builder(&[], &frames)
        .span_processor(Counter(ended.clone()))
        .build()
        .tracer("test");
    tracer.start_with_context("op", &cx).end();
    assert_eq!(frames.lock().unwrap().len(), 1);
    assert_eq!(
        ended.load(Ordering::SeqCst),
        1,
        "app span processor receives ended spans"
    );

    let frames = Frames::default();
    let tracer = builder(&[], &frames)
        .sampler(Sampler::AlwaysOff)
        .span_processor(Counter(ended.clone()))
        .build()
        .tracer("test");
    tracer.start_with_context("op", &cx).end();
    assert!(frames.lock().unwrap().is_empty());
    assert_eq!(
        ended.load(Ordering::SeqCst),
        1,
        "unsampled spans do not record, so on_end is not called"
    );
}
