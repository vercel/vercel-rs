//! OTLP/JSON for the `otel-spans` IPC message.
//!
//! The platform's deserializer is strict and drops a whole message for one
//! bad span, so these types can only express the subset it accepts:
//! lower-case hex IDs, numeric span kinds and status codes, decimal-string
//! times, `attributes` and `events` always present, `intValue` as a JSON
//! integer, finite `doubleValue`s, and no `flags`, `schemaUrl` or
//! `bytesValue`. See `lat.md/otel.md#Wire Format`.

use std::time::{SystemTime, UNIX_EPOCH};

use opentelemetry::trace::{SpanId, SpanKind, Status as OtelStatus, TraceState};
use opentelemetry::{Array, KeyValue, Value};
use opentelemetry_sdk::trace::SpanData;
use serde::Serialize;
use serde::ser::{SerializeSeq, SerializeStruct, Serializer};

/// Encodes one span with its resource as a `resourceSpans` JSON array.
pub(crate) fn resource_spans(resource: &[KeyValue], span: &SpanData) -> serde_json::Result<String> {
    let mut resource_attributes: Vec<&KeyValue> = resource.iter().collect();
    resource_attributes.sort_by(|a, b| a.key.as_str().cmp(b.key.as_str()));
    let scope = &span.instrumentation_scope;
    serde_json::to_string(&[ResourceSpans {
        resource: Resource {
            attributes: SortedAttributes(&resource_attributes),
        },
        scope_spans: [ScopeSpans {
            scope: Scope {
                name: scope.name(),
                version: scope.version().filter(|version| !version.is_empty()),
            },
            spans: [Span::new(span)],
        }],
    }])
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSpans<'a> {
    resource: Resource<'a>,
    scope_spans: [ScopeSpans<'a>; 1],
}

#[derive(Serialize)]
struct Resource<'a> {
    attributes: SortedAttributes<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeSpans<'a> {
    scope: Scope<'a>,
    spans: [Span<'a>; 1],
}

#[derive(Serialize)]
struct Scope<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Span<'a> {
    trace_id: String,
    span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_state: Option<String>,
    name: &'a str,
    kind: u8,
    start_time_unix_nano: String,
    end_time_unix_nano: String,
    attributes: Attributes<'a>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped_attributes_count: u32,
    events: Vec<Event<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped_events_count: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    links: Vec<Link<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped_links_count: u32,
    status: Status<'a>,
}

impl<'a> Span<'a> {
    fn new(span: &'a SpanData) -> Self {
        let context = &span.span_context;
        Self {
            trace_id: context.trace_id().to_string(),
            span_id: context.span_id().to_string(),
            parent_span_id: (span.parent_span_id != SpanId::INVALID)
                .then(|| span.parent_span_id.to_string()),
            trace_state: trace_state(context.trace_state()),
            name: &span.name,
            // OTLP numbers kinds from 1; 0 is "unspecified".
            kind: match span.span_kind {
                SpanKind::Internal => 1,
                SpanKind::Server => 2,
                SpanKind::Client => 3,
                SpanKind::Producer => 4,
                SpanKind::Consumer => 5,
            },
            start_time_unix_nano: unix_nanos(span.start_time),
            end_time_unix_nano: unix_nanos(span.end_time),
            attributes: Attributes(&span.attributes),
            dropped_attributes_count: span.dropped_attributes_count,
            events: span
                .events
                .iter()
                .map(|event| Event {
                    time_unix_nano: unix_nanos(event.timestamp),
                    name: &event.name,
                    attributes: Attributes(&event.attributes),
                })
                .collect(),
            dropped_events_count: span.events.dropped_count,
            links: span
                .links
                .iter()
                .map(|link| Link {
                    trace_id: link.span_context.trace_id().to_string(),
                    span_id: link.span_context.span_id().to_string(),
                    trace_state: trace_state(link.span_context.trace_state()),
                    attributes: Attributes(&link.attributes),
                    dropped_attributes_count: link.dropped_attributes_count,
                })
                .collect(),
            dropped_links_count: span.links.dropped_count,
            status: match &span.status {
                OtelStatus::Unset => Status::new(0, ""),
                OtelStatus::Ok => Status::new(1, ""),
                OtelStatus::Error { description } => Status::new(2, description),
            },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Event<'a> {
    time_unix_nano: String,
    name: &'a str,
    attributes: Attributes<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Link<'a> {
    trace_id: String,
    span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_state: Option<String>,
    attributes: Attributes<'a>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped_attributes_count: u32,
}

/// `code` is 0 (unset), 1 (ok) or 2 (error): a string code silently becomes
/// unset on the platform, which loses an error.
#[derive(Serialize)]
struct Status<'a> {
    code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

impl<'a> Status<'a> {
    fn new(code: u8, message: &'a str) -> Self {
        let message = (!message.is_empty()).then_some(message);
        Self { code, message }
    }
}

/// OTLP `KeyValue`s in a fixed order: `[{"key": .., "value": AnyValue}]`.
struct SortedAttributes<'a>(&'a [&'a KeyValue]);

impl Serialize for SortedAttributes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for attribute in self.0 {
            seq.serialize_element(&KeyValueJson(attribute))?;
        }
        seq.end()
    }
}

/// OTLP `KeyValue`s: `[{"key": .., "value": AnyValue}]`.
struct Attributes<'a>(&'a [KeyValue]);

impl Serialize for Attributes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for attribute in self.0 {
            seq.serialize_element(&KeyValueJson(attribute))?;
        }
        seq.end()
    }
}

struct KeyValueJson<'a>(&'a KeyValue);

impl Serialize for KeyValueJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut kv = serializer.serialize_struct("KeyValue", 2)?;
        kv.serialize_field("key", self.0.key.as_str())?;
        kv.serialize_field("value", &AnyValue::from(&self.0.value))?;
        kv.end()
    }
}

/// An OTLP `AnyValue` with exactly one key.
#[derive(Serialize)]
enum AnyValue<'a> {
    #[serde(rename = "stringValue")]
    String(std::borrow::Cow<'a, str>),
    #[serde(rename = "boolValue")]
    Bool(bool),
    #[serde(rename = "intValue")]
    Int(i64),
    #[serde(rename = "doubleValue")]
    Double(f64),
    #[serde(rename = "arrayValue")]
    Array { values: Vec<AnyValue<'a>> },
}

impl<'a> AnyValue<'a> {
    /// JSON has no NaN or infinity, and the platform rejects them.
    fn double(value: f64) -> Self {
        if value.is_finite() {
            Self::Double(value)
        } else {
            Self::String(value.to_string().into())
        }
    }
}

impl<'a> From<&'a Value> for AnyValue<'a> {
    fn from(value: &'a Value) -> Self {
        match value {
            Value::Bool(value) => Self::Bool(*value),
            Value::I64(value) => Self::Int(*value),
            Value::F64(value) => Self::double(*value),
            Value::String(value) => Self::String(value.as_str().into()),
            Value::Array(array) => Self::Array {
                values: match array {
                    Array::Bool(values) => values.iter().map(|v| Self::Bool(*v)).collect(),
                    Array::I64(values) => values.iter().map(|v| Self::Int(*v)).collect(),
                    Array::F64(values) => values.iter().map(|v| Self::double(*v)).collect(),
                    Array::String(values) => values
                        .iter()
                        .map(|v| Self::String(v.as_str().into()))
                        .collect(),
                    other => vec![Self::String(other.to_string().into())],
                },
            },
            other => Self::String(other.to_string().into()),
        }
    }
}

fn trace_state(state: &TraceState) -> Option<String> {
    let header = state.header();
    (!header.is_empty()).then_some(header)
}

fn unix_nanos(time: SystemTime) -> String {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
        .to_string()
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}
