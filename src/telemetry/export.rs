//! Export plumbing: a span exporter that keeps every request under the
//! Traceway body limit, and an id generator that can be told which ids the
//! next root span gets.

use std::cell::Cell;
use std::time::Duration;

use opentelemetry::trace::{SpanId, TraceId};
use opentelemetry::{Array, KeyValue, Value};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{IdGenerator, RandomIdGenerator, SpanData, SpanExporter};

/// Traceway rejects a body over 10 MB outright (413, nothing ingested), so
/// one request carries at most this many bytes of attribute data.
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Fixed cost assumed for a span's ids, timestamps and framing.
const SPAN_OVERHEAD: usize = 256;

fn value_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.as_str().len(),
        Value::Array(Array::String(items)) => items.iter().map(|s| s.as_str().len() + 2).sum(),
        Value::Array(_) => 64,
        _ => 8,
    }
}

fn attrs_bytes(attrs: &[KeyValue]) -> usize {
    attrs
        .iter()
        .map(|kv| kv.key.as_str().len() + value_bytes(&kv.value) + 8)
        .sum()
}

/// A cheap upper-ish estimate of the encoded size of one span.
pub fn span_bytes(span: &SpanData) -> usize {
    let events: usize = span
        .events
        .iter()
        .map(|e| e.name.len() + attrs_bytes(&e.attributes) + 24)
        .sum();
    SPAN_OVERHEAD + span.name.len() + attrs_bytes(&span.attributes) + events
}

/// Split a batch into chunks that each stay under `limit` bytes. A single
/// span over the limit still gets a chunk of its own.
pub fn split_by_size(batch: Vec<SpanData>, limit: usize) -> Vec<Vec<SpanData>> {
    let mut chunks: Vec<Vec<SpanData>> = Vec::new();
    let mut current: Vec<SpanData> = Vec::new();
    let mut size = 0;
    for span in batch {
        let bytes = span_bytes(&span);
        if !current.is_empty() && size + bytes > limit {
            chunks.push(std::mem::take(&mut current));
            size = 0;
        }
        size += bytes;
        current.push(span);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Wraps the OTLP exporter and sends oversized batches as several requests.
#[derive(Debug)]
pub struct SizeCappedExporter<E> {
    inner: E,
    limit: usize,
}

impl<E> SizeCappedExporter<E> {
    pub fn new(inner: E) -> Self {
        SizeCappedExporter {
            inner,
            limit: MAX_BATCH_BYTES,
        }
    }
}

impl<E: SpanExporter> SpanExporter for SizeCappedExporter<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let mut result = Ok(());
        for chunk in split_by_size(batch, self.limit) {
            // Keep going after a failed chunk: the next one may still fit.
            if let Err(err) = self.inner.export(chunk).await {
                result = Err(err);
            }
        }
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

thread_local! {
    static FORCED_IDS: Cell<Option<(TraceId, SpanId)>> = const { Cell::new(None) };
}

/// Random ids, except while `with_forced_ids` is active on this thread.
/// A poll cycle picks its ids up front (so its log lines carry them) but
/// only becomes a span at the end, if it turned out to be worth keeping.
#[derive(Debug, Default)]
pub struct ForcibleIdGenerator {
    random: RandomIdGenerator,
}

impl ForcibleIdGenerator {
    pub fn fresh_ids() -> (TraceId, SpanId) {
        let random = RandomIdGenerator::default();
        (random.new_trace_id(), random.new_span_id())
    }
}

impl IdGenerator for ForcibleIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        match FORCED_IDS.with(Cell::get) {
            Some((trace_id, _)) => trace_id,
            None => self.random.new_trace_id(),
        }
    }

    fn new_span_id(&self) -> SpanId {
        match FORCED_IDS.with(Cell::get) {
            Some((_, span_id)) => span_id,
            None => self.random.new_span_id(),
        }
    }
}

/// Run `f` (which starts exactly one root span) with fixed ids.
pub fn with_forced_ids<T>(trace_id: TraceId, span_id: SpanId, f: impl FnOnce() -> T) -> T {
    FORCED_IDS.with(|ids| ids.set(Some((trace_id, span_id))));
    let out = f();
    FORCED_IDS.with(|ids| ids.set(None));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::InstrumentationScope;
    use opentelemetry::trace::{SpanContext, SpanKind, Status, TraceFlags, TraceState};
    use opentelemetry_sdk::trace::{SpanEvents, SpanLinks};
    use std::time::SystemTime;

    fn span(payload: usize) -> SpanData {
        SpanData {
            span_context: SpanContext::new(
                TraceId::from(1u128),
                SpanId::from(1u64),
                TraceFlags::SAMPLED,
                false,
                TraceState::default(),
            ),
            parent_span_id: SpanId::INVALID,
            parent_span_is_remote: false,
            span_kind: SpanKind::Client,
            name: "chat test".into(),
            start_time: SystemTime::now(),
            end_time: SystemTime::now(),
            attributes: vec![KeyValue::new("gen_ai.prompt", "x".repeat(payload))],
            dropped_attributes_count: 0,
            events: SpanEvents::default(),
            links: SpanLinks::default(),
            status: Status::Unset,
            instrumentation_scope: InstrumentationScope::builder("test").build(),
        }
    }

    #[test]
    fn batches_are_split_under_the_limit() {
        let batch: Vec<SpanData> = (0..10).map(|_| span(300_000)).collect();
        let chunks = split_by_size(batch, 1_000_000);
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 10);
        assert!(chunks.len() >= 4);
        for chunk in &chunks {
            let bytes: usize = chunk.iter().map(span_bytes).sum();
            assert!(bytes <= 1_000_000, "chunk of {bytes} bytes");
        }
        // One oversized span is still sent, alone.
        let chunks = split_by_size(vec![span(10), span(2_000_000), span(10)], 1_000_000);
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
        assert!(split_by_size(Vec::new(), 10).is_empty());
    }

    #[test]
    fn ids_can_be_forced_for_one_span() {
        let ids = ForcibleIdGenerator::default();
        let (trace_id, span_id) = ForcibleIdGenerator::fresh_ids();
        let (got_trace, got_span) = with_forced_ids(trace_id, span_id, || {
            (ids.new_trace_id(), ids.new_span_id())
        });
        assert_eq!((got_trace, got_span), (trace_id, span_id));
        assert_ne!(ids.new_trace_id(), trace_id);
        assert_ne!(ids.new_span_id(), span_id);
    }
}
