//! Tests for the OTLP/JSON metrics encoder.
//!
//! The golden files in `tests/golden/otlp_metrics_*.json` are asserted byte for byte.
#![cfg(feature = "otlp")]

use pawells_core::testing::{assert_no_sentinel, property};
use pawells_metrics::redaction::AttributePolicy;
use pawells_metrics::{
    Attributes, Descriptor, Exemplar, Family, GaugePoint, HistogramPoint, InstrumentKind, Key,
    MetricSnapshot, NumberValue, OtlpOptions, Resource, SpanId, SumPoint, TraceId, Value,
    encode_metrics, parse_metrics_export_response,
};
use serde_json::Value as Json;

const SENTINEL: &str = "sentinel-secret-value";
const T0: u64 = 1_700_000_000_000_000_000;
const T1: u64 = 1_700_000_060_000_000_000;

fn attrs(pairs: &[(&str, Value)]) -> Attributes {
    Attributes::from_pairs(
        pairs
            .iter()
            .filter_map(|(k, v)| Some((Key::new(*k).ok()?, v.clone()))),
    )
}

fn resource() -> Resource {
    Resource::builder("checkout")
        .service_version("1.4.2")
        .build()
        .unwrap()
}

fn descriptor(name: &str, kind: InstrumentKind, unit: &str, description: &str) -> Descriptor {
    Descriptor::builder(name, kind)
        .unit(unit)
        .description(description)
        .build()
        .unwrap()
}

fn snapshot(families: Vec<Family>) -> MetricSnapshot {
    MetricSnapshot::new(resource(), families)
}

fn text(snapshot: &MetricSnapshot, options: &OtlpOptions) -> String {
    String::from_utf8(encode_metrics(snapshot, options)).unwrap()
}

fn json(snapshot: &MetricSnapshot, options: &OtlpOptions) -> Json {
    serde_json::from_slice(&encode_metrics(snapshot, options)).unwrap()
}

fn golden(name: &str, actual: &str) {
    let path = format!(
        "{}/tests/golden/otlp_metrics_{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    pawells_core_native::testing::golden::assert_str(path, &format!("{actual}\n"));
}

fn sum_family(kind: InstrumentKind, monotonic: bool, value: NumberValue) -> Family {
    let name = if monotonic { "jobs" } else { "queue.depth" };
    let point = SumPoint::new(
        attrs(&[("route", Value::from("/cart"))]),
        T0,
        T1,
        monotonic,
        value,
    );
    Family::new(
        "worker",
        descriptor(name, kind, "{job}", "Jobs seen"),
        vec![point.into()],
    )
}

fn exemplar(value: f64) -> Exemplar {
    Exemplar::new(
        value,
        T1,
        TraceId::from_bytes([0xAB; 16]).unwrap(),
        SpanId::from_bytes([0x01; 8]).unwrap(),
        attrs(&[("user", Value::from("anon"))]),
    )
}

fn histogram_family(exemplars: Vec<Exemplar>) -> Family {
    let point = HistogramPoint::new(
        attrs(&[("route", Value::from("/cart"))]),
        T0,
        T1,
        vec![0.1, 0.5, 1.0],
        vec![1, 2, 0, 1],
        3.25,
        4,
    )
    .unwrap()
    .with_exemplars(exemplars);
    Family::new(
        "http",
        descriptor("request.duration", InstrumentKind::Histogram, "s", ""),
        vec![point.into()],
    )
}

#[test]
fn golden_counter() {
    let s = snapshot(vec![sum_family(
        InstrumentKind::Counter,
        true,
        NumberValue::Int(42),
    )]);
    golden("counter", &text(&s, &OtlpOptions::new()));
}

#[test]
fn golden_up_down_counter() {
    let s = snapshot(vec![sum_family(
        InstrumentKind::UpDownCounter,
        false,
        NumberValue::Int(-3),
    )]);
    let request = json(&s, &OtlpOptions::new());
    let sum = &request["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["sum"];
    assert_eq!(sum["isMonotonic"], false);
    assert_eq!(sum["aggregationTemporality"], 2);
    golden("up_down_counter", &text(&s, &OtlpOptions::new()));
}

#[test]
fn golden_gauge() {
    let point = GaugePoint::new(Attributes::new(), T0, T1, NumberValue::Float(0.75));
    let family = Family::new(
        "host",
        descriptor("cpu.ratio", InstrumentKind::Gauge, "1", "CPU load"),
        vec![point.into()],
    );
    golden("gauge", &text(&snapshot(vec![family]), &OtlpOptions::new()));
}

#[test]
fn golden_histogram_with_exemplar() {
    let s = snapshot(vec![histogram_family(vec![exemplar(0.25)])]);
    golden("histogram_exemplar", &text(&s, &OtlpOptions::new()));
}

#[test]
fn golden_empty_snapshot() {
    let out = text(&snapshot(vec![]), &OtlpOptions::new());
    assert_eq!(out, r#"{"resourceMetrics":[]}"#);
    golden("empty", &out);
}

#[test]
fn bucket_counts_have_one_more_entry_than_bounds() {
    let request = json(
        &snapshot(vec![histogram_family(vec![])]),
        &OtlpOptions::new(),
    );
    let histogram = &request["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["histogram"];
    let point = &histogram["dataPoints"][0];
    let bounds = point["explicitBounds"].as_array().unwrap();
    let counts = point["bucketCounts"].as_array().unwrap();
    assert_eq!(counts.len(), bounds.len() + 1);
    assert!(counts.iter().all(Json::is_string));
    assert_eq!(point["count"], "4");
    assert_eq!(histogram["aggregationTemporality"], 2);
    assert!(point.get("exemplars").is_none());
}

#[test]
fn counter_value_above_i64_max_is_not_produced() {
    // Snapshot values are `i64`, so the largest integer on the wire is `i64::MAX`, as a string.
    let s = snapshot(vec![sum_family(
        InstrumentKind::Counter,
        true,
        NumberValue::Int(i64::MAX),
    )]);
    let out = text(&s, &OtlpOptions::new());
    assert!(out.contains(r#""asInt":"9223372036854775807""#), "{out}");
    let request: Json = serde_json::from_str(&out).unwrap();
    let value = &request["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["sum"]["dataPoints"]
        [0]["asInt"];
    assert!(value.as_str().unwrap().parse::<i64>().is_ok());
    assert!(value.as_str().unwrap().parse::<u64>().unwrap() <= i64::MAX as u64);
}

#[test]
fn exemplar_ids_are_hex() {
    let s = snapshot(vec![histogram_family(vec![exemplar(0.25)])]);
    let request = json(&s, &OtlpOptions::new());
    let point = &request["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["histogram"]["dataPoints"]
        [0];
    let e = &point["exemplars"][0];
    assert_eq!(e["traceId"], "abababababababababababababababab");
    assert_eq!(e["spanId"], "0101010101010101");
    assert_eq!(e["asDouble"], 0.25);
    assert_eq!(e["timeUnixNano"], T1.to_string());
    assert_eq!(e["filteredAttributes"][0]["key"], "user");
}

#[test]
fn injection_and_sentinel_tests() {
    let hostile = "\"}],\"forged\":[{\"x\":\"\n\r\t\\";
    let secret = attrs(&[
        ("password", Value::from(SENTINEL)),
        ("note", Value::from("key is sk-abcdefghijklmnopqrstuvwx")),
        ("ok", Value::from("fine")),
        ("hostile", Value::from(hostile)),
    ]);
    let ex = Exemplar::new(
        1.0,
        T1,
        TraceId::from_bytes([1; 16]).unwrap(),
        SpanId::from_bytes([1; 8]).unwrap(),
        secret.clone(),
    );
    let sum = SumPoint::new(secret.clone(), T0, T1, true, NumberValue::Int(1))
        .with_exemplars(vec![ex.clone()]);
    let gauge = GaugePoint::new(secret.clone(), T0, T1, NumberValue::Int(1));
    let histogram = HistogramPoint::new(secret, T0, T1, vec![1.0], vec![1, 0], 0.5, 1)
        .unwrap()
        .with_exemplars(vec![ex]);
    let families = vec![
        Family::new(
            "s",
            descriptor("a", InstrumentKind::Counter, "", ""),
            vec![sum.into()],
        ),
        Family::new(
            "s",
            descriptor("b", InstrumentKind::Gauge, "", ""),
            vec![gauge.into()],
        ),
        Family::new(
            "s",
            descriptor("c", InstrumentKind::Histogram, "", ""),
            vec![histogram.into()],
        ),
    ];
    let s = snapshot(families);

    let options = OtlpOptions::new().with_policy(AttributePolicy::new());
    let out = text(&s, &options);
    assert_no_sentinel(&out, SENTINEL);
    assert_no_sentinel(&out, "sk-abcdefghijklmnopqrstuvwx");
    assert!(out.contains("fine"));

    // Without a policy the values are encoded as given, and still cannot forge fields.
    let plain = text(&s, &OtlpOptions::new());
    assert!(plain.contains(SENTINEL));
    let request: Json = serde_json::from_str(&plain).unwrap();
    let metric = &request["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
    assert!(metric.get("forged").is_none());
    assert!(metric["sum"].get("forged").is_none());
    let point = &metric["sum"]["dataPoints"][0];
    assert!(point.get("forged").is_none());
    assert_eq!(point["attributes"].as_array().unwrap().len(), 4);
}

#[test]
fn partial_success_is_parsed() {
    let number = parse_metrics_export_response(br#"{"partialSuccess":{"rejectedDataPoints":7}}"#);
    assert_eq!(number.map(|p| p.rejected_data_points), Some(7));
    let string = parse_metrics_export_response(
        br#"{"partialSuccess":{"rejectedDataPoints":"18446744073709551615","errorMessage":"x"}}"#,
    );
    assert_eq!(string.map(|p| p.rejected_data_points), Some(u64::MAX));
    assert_eq!(parse_metrics_export_response(b"{}"), None);
    assert_eq!(
        parse_metrics_export_response(br#"{"partialSuccess":{}}"#),
        None
    );
    assert_eq!(
        parse_metrics_export_response(br#"{"partialSuccess":{"rejectedSpans":4}}"#),
        None
    );
    assert_eq!(
        parse_metrics_export_response(br#"{"partialSuccess":{"rejectedDataPoints":0}}"#),
        None
    );
    assert_eq!(
        parse_metrics_export_response(br#"{"partialSuccess":{"rejectedDataPoints":-1}}"#),
        None
    );

    let mut big = br#"{"partialSuccess":{"rejectedDataPoints":5,"errorMessage":""#.to_vec();
    big.extend(std::iter::repeat_n(b'a', 64 * 1024));
    big.extend_from_slice(br#""}}"#);
    assert_eq!(parse_metrics_export_response(&big), None);

    property::check(0x5EED_0123, 500, |rng| {
        let len = rng.below(200) as usize;
        let _ = parse_metrics_export_response(&rng.bytes(len));
        Ok(())
    });
}

#[test]
fn scopes_group_and_empty_families_are_skipped() {
    let g = |name: &str, scope: &str| {
        Family::new(
            scope,
            descriptor(name, InstrumentKind::Gauge, "", ""),
            vec![GaugePoint::new(Attributes::new(), 0, 1, NumberValue::Int(1)).into()],
        )
    };
    let empty = Family::new(
        "zz",
        descriptor("e", InstrumentKind::Counter, "", ""),
        vec![],
    );
    let mismatched = Family::new(
        "zz",
        descriptor("m", InstrumentKind::Counter, "", ""),
        vec![GaugePoint::new(Attributes::new(), 0, 1, NumberValue::Int(1)).into()],
    );
    let s = snapshot(vec![
        g("a", "zeta"),
        g("b", "alpha"),
        g("c", "zeta"),
        empty,
        mismatched,
    ]);
    let request = json(&s, &OtlpOptions::new());
    let scopes = request["resourceMetrics"][0]["scopeMetrics"]
        .as_array()
        .unwrap();
    let names: Vec<_> = scopes
        .iter()
        .map(|s| s["scope"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "zeta"]);
    assert_eq!(scopes[1]["metrics"].as_array().unwrap().len(), 2);
}

#[test]
fn policy_applies_to_resource_attributes() {
    let host = Resource::builder("checkout")
        .service_instance_id(SENTINEL)
        .build()
        .unwrap();
    let s = MetricSnapshot::new(
        host,
        vec![sum_family(
            InstrumentKind::Counter,
            true,
            NumberValue::Int(1),
        )],
    );
    let plain = text(&s, &OtlpOptions::new());
    assert!(plain.contains(SENTINEL), "no policy keeps the resource");
    let strict = OtlpOptions::new().with_policy(AttributePolicy::allow_only(["service.name"]));
    let out = text(&s, &strict);
    assert_no_sentinel(&out, SENTINEL);
    let request: Json = serde_json::from_str(&out).unwrap();
    let resource = request["resourceMetrics"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    assert_eq!(resource.len(), 1);
    assert_eq!(resource[0]["key"], "service.name");
}
