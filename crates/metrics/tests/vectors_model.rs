//! The shared vectors in `testdata/vectors` that cover sampling, propagation and redaction.

use std::collections::BTreeMap;

use pawells_metrics::{
    Attributes, Carrier, Decision, Sampler, SpanKind, TraceContextPropagator, TraceId, TraceIdRatio,
};
use serde_json::Value;

fn vectors(name: &str) -> Value {
    let path = format!(
        "{}/../../testdata/vectors/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    let items = value[key].as_array().unwrap();
    assert!(!items.is_empty(), "{key} is empty");
    items
}

#[test]
fn sampling() {
    let file = vectors("sampling");
    let ratios = array(&file, "ratios");
    assert!(array(&file, "cases").len() >= 50);
    for case in array(&file, "cases") {
        let trace_id: TraceId = case["traceId"].as_str().unwrap().parse().unwrap();
        for (ratio, expected) in ratios.iter().zip(array(case, "decisions")) {
            let sampler = TraceIdRatio::new(ratio.as_f64().unwrap()).unwrap();
            let decision = sampler.should_sample(
                None,
                trace_id,
                "work",
                SpanKind::Internal,
                &Attributes::new(),
            );
            assert_eq!(
                decision == Decision::Sample,
                expected.as_bool().unwrap(),
                "{trace_id} at {ratio}"
            );
        }
    }
}

fn carrier(case: &Value) -> BTreeMap<String, String> {
    let mut carrier = BTreeMap::new();
    for key in ["traceparent", "tracestate"] {
        if let Some(value) = case[key].as_str() {
            carrier.set(key, value.to_owned());
        }
    }
    carrier
}

#[test]
fn traceparent() {
    let file = vectors("traceparent");
    let propagator = TraceContextPropagator::new();
    for case in array(&file, "valid") {
        let name = case["name"].as_str().unwrap();
        let context = propagator.extract(&carrier(case)).expect(name);
        let span = context.span_context().expect(name);
        let expected = &case["expected"];
        assert_eq!(span.trace_id.to_string(), expected["traceId"], "{name}");
        assert_eq!(span.span_id.to_string(), expected["spanId"], "{name}");
        assert_eq!(span.sampled, expected["sampled"], "{name}");
        assert!(span.remote, "{name}");
        let state = span.tracestate.to_string();
        assert_eq!(
            state,
            expected["tracestate"].as_str().unwrap_or_default(),
            "{name}"
        );
    }
    for case in array(&file, "rejected") {
        assert!(
            propagator.extract(&carrier(case)).is_none(),
            "{}",
            case["name"]
        );
    }
}

#[cfg(feature = "redaction")]
#[test]
fn sensitive_keys() {
    let file = vectors("sensitive-keys");
    for case in array(&file, "cases") {
        let key = case["key"].as_str().unwrap();
        assert_eq!(
            pawells_metrics::redaction::is_label_name_allowed(key),
            !case["sensitive"].as_bool().unwrap(),
            "{key}"
        );
    }
}
