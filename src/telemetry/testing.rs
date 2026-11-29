//! Test support: a pipeline that keeps finished spans in memory.

use std::sync::Arc;

use opentelemetry::Value;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};

use super::Pipeline;
use super::export::ForcibleIdGenerator;

/// The token the redaction tests look for. Process-wide, like the real one.
pub const TEST_TOKEN: &str = "tw-test-telemetry-token-0123456789";

pub fn pipeline(capture_content: bool) -> (Arc<Pipeline>, InMemorySpanExporter) {
    let _ = super::SECRET.set(TEST_TOKEN.to_string());
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .with_id_generator(ForcibleIdGenerator::default())
        .build();
    (
        Arc::new(Pipeline::new(provider, None, capture_content)),
        exporter,
    )
}

pub fn attr(span: &SpanData, key: &str) -> Option<Value> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.clone())
}

pub fn text(span: &SpanData, key: &str) -> String {
    match attr(span, key) {
        Some(Value::String(s)) => s.as_str().to_string(),
        Some(other) => panic!("{key} on `{}` is not a string: {other:?}", span.name),
        None => panic!("`{}` has no {key}", span.name),
    }
}

pub fn int(span: &SpanData, key: &str) -> i64 {
    match attr(span, key) {
        Some(Value::I64(n)) => n,
        Some(other) => panic!("{key} on `{}` is not an integer: {other:?}", span.name),
        None => panic!("`{}` has no {key}", span.name),
    }
}

pub fn float(span: &SpanData, key: &str) -> f64 {
    match attr(span, key) {
        Some(Value::F64(n)) => n,
        Some(other) => panic!("{key} on `{}` is not a double: {other:?}", span.name),
        None => panic!("`{}` has no {key}", span.name),
    }
}

/// Keys starting with `gen_ai.` on a span.
pub fn gen_ai_keys(span: &SpanData) -> Vec<String> {
    span.attributes
        .iter()
        .map(|kv| kv.key.as_str().to_string())
        .filter(|key| key.starts_with("gen_ai."))
        .collect()
}
