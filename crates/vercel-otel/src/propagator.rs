use opentelemetry::Context;
use opentelemetry::propagation::text_map_propagator::FieldIter;
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};

const TRACE_ID_HEADER: &str = "x-vercel-internal-trace-id";
const SPAN_ID_HEADER: &str = "x-vercel-internal-span-id";
const REQUEST_ID_HEADER: &str = "x-vercel-internal-request-id";

/// The Vercel request a [`Context`] belongs to: the `x-vercel-internal-request-id`
/// header, which tags the spans sent for that request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RequestId(pub(crate) u32);

/// Extracts the platform's span for the request as the sampled remote parent.
///
/// The Vercel runtime passes the request's span in the
/// `x-vercel-internal-trace-id` and `x-vercel-internal-span-id` headers. With
/// this propagator, an HTTP server span extracted from the request headers
/// becomes a child of that span in Vercel Tracing, instead of the root of a
/// new trace. It also records the request (`x-vercel-internal-request-id`) in
/// the context, so the spans of the request are sent for it.
///
/// Place it after the W3C propagators, as [`propagator`](crate::propagator)
/// does, so that the platform's span wins over a client's `traceparent`. It
/// injects nothing. Headers that are absent, all zeros or not hex of the
/// right length are ignored; the platform does not send them for a request
/// that it does not trace.
#[derive(Clone, Copy, Debug, Default)]
pub struct VercelRuntimePropagator {
    _private: (),
}

impl VercelRuntimePropagator {
    /// Creates the propagator.
    pub fn new() -> Self {
        Self::default()
    }
}

impl TextMapPropagator for VercelRuntimePropagator {
    fn inject_context(&self, _cx: &Context, _injector: &mut dyn Injector) {}

    fn extract_with_context(&self, cx: &Context, extractor: &dyn Extractor) -> Context {
        let mut cx = cx.clone();
        if let Some(id) = extractor
            .get(REQUEST_ID_HEADER)
            .and_then(|id| id.trim().parse().ok())
        {
            cx = cx.with_value(RequestId(id));
        }
        let trace_id = extractor.get(TRACE_ID_HEADER).and_then(parse_hex::<16>);
        let span_id = extractor.get(SPAN_ID_HEADER).and_then(parse_hex::<8>);
        if let (Some(trace_id), Some(span_id)) = (trace_id, span_id) {
            cx = cx.with_remote_span_context(SpanContext::new(
                TraceId::from_bytes(trace_id),
                SpanId::from_bytes(span_id),
                TraceFlags::SAMPLED,
                true,
                TraceState::default(),
            ));
        }
        cx
    }

    fn fields(&self) -> FieldIter<'_> {
        FieldIter::new(&[])
    }
}

/// Parses `N` bytes of hex (either case), refusing all zeros.
fn parse_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    let value = value.trim().as_bytes();
    if value.len() != 2 * N {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, &[high, low]) in bytes.iter_mut().zip(value.as_chunks::<2>().0) {
        *byte = (hex_digit(high)? << 4) | hex_digit(low)?;
    }
    bytes.iter().any(|&byte| byte != 0).then_some(bytes)
}

fn hex_digit(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

#[cfg(test)]
mod tests {
    use super::parse_hex;

    #[test]
    fn hex_ids_are_validated() {
        assert_eq!(parse_hex::<2>("0aF1"), Some([0x0a, 0xf1]));
        assert_eq!(parse_hex::<2>(" 0af1\t"), Some([0x0a, 0xf1]));
        for bad in ["0000", "0af", "0af11", "0ag1", "+af1", ""] {
            assert_eq!(parse_hex::<2>(bad), None, "{bad:?}");
        }
    }
}
