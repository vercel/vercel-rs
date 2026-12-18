use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use opentelemetry::trace::{Span as _, SpanId};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};

use crate::encode;
use crate::propagator::RequestId;

/// Sends one `resourceSpans` JSON array for a request id.
pub(crate) type Report = Arc<dyn Fn(u32, &str) + Send + Sync>;

/// Sends each ended, sampled span of a Vercel request to the runtime, at once.
///
/// `on_end` gets no context, so `on_start` records the request of each span
/// from its parent context (see [`RequestId`]) by span ID. Sending from
/// `on_end` runs in the task that ends the span, so a span that ends in the
/// handler or in `wait_until` work arrives before the request ends.
pub(crate) struct VercelSpanProcessor {
    report: Report,
    resource: Vec<KeyValue>,
    requests: Mutex<HashMap<SpanId, u32>>,
}

impl VercelSpanProcessor {
    pub(crate) fn new(report: Report) -> Self {
        Self {
            report,
            resource: Vec::new(),
            requests: Mutex::default(),
        }
    }

    fn requests(&self) -> std::sync::MutexGuard<'_, HashMap<SpanId, u32>> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for VercelSpanProcessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VercelSpanProcessor")
            .finish_non_exhaustive()
    }
}

impl SpanProcessor for VercelSpanProcessor {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        let context = span.span_context();
        if let Some(&RequestId(id)) = cx.get::<RequestId>()
            && context.is_sampled()
        {
            let span_id = context.span_id();
            self.requests().insert(span_id, id);
        }
    }

    fn on_end(&self, span: SpanData) {
        let Some(id) = self.requests().remove(&span.span_context.span_id()) else {
            return;
        };
        if let Ok(json) = encode::resource_spans(&self.resource, &span) {
            (self.report)(id, &json);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        self.requests().clear();
        Ok(())
    }

    fn set_resource(&mut self, resource: &Resource) {
        let mut attributes: Vec<KeyValue> = resource
            .iter()
            .map(|(key, value)| KeyValue::new(key.clone(), value.clone()))
            .collect();
        attributes.sort_by(|a, b| a.key.as_str().cmp(b.key.as_str()));
        self.resource = attributes;
    }
}
