//! The shared vectors in `testdata/vectors` that cover names, retry and the wire encoders.
#![cfg(all(feature = "prometheus", feature = "otlp", feature = "testing"))]

use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::resilience::{Backoff, BackoffStrategy};
use pawells_metrics::prometheus::{TextOptions, encode_text, translate_label, translate_name};
use pawells_metrics::{
    Attributes, Descriptor, Family, GaugePoint, HistogramPoint, InstrumentKind, Key,
    MetricSnapshot, NumberValue, OtlpOptions, Point, Resource, SpanContext, SpanData, SpanEvent,
    SpanKind, SpanLink, Status, SumPoint, Telemetry, TraceState, Value as Attr, ValueType, Verdict,
    classify_status, encode_metrics, encode_traces,
};
use serde_json::Value;

/// Every number as a float, so that `1` and `1.0` compare equal.
fn numbers(value: &Value) -> Value {
    match value {
        Value::Number(n) => Value::from(n.as_f64().unwrap()),
        Value::Array(items) => items.iter().map(numbers).collect(),
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), numbers(v))).collect(),
        other => other.clone(),
    }
}

fn vectors(name: &str) -> Value {
    let path = format!(
        "{}/../../testdata/vectors/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// A number, with `NaN`, `+Inf` and `-Inf` written as strings.
fn float(value: &Value) -> f64 {
    match value.as_str() {
        Some(word) => word.parse().unwrap(),
        None => value.as_f64().unwrap(),
    }
}

fn number(value: &Value) -> NumberValue {
    value
        .as_i64()
        .map_or_else(|| NumberValue::Float(float(value)), NumberValue::Int)
}

fn nanos(value: &Value) -> u64 {
    text(value).parse().unwrap()
}

fn attribute(value: &Value) -> Attr {
    match value {
        Value::Bool(b) => Attr::from(*b),
        Value::String(s) => Attr::from(s.as_str()),
        other => other
            .as_i64()
            .map_or_else(|| Attr::from(other.as_f64().unwrap()), Attr::from),
    }
}

fn attributes(value: &Value) -> Attributes {
    Attributes::from_pairs(
        value
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (Key::new(k.as_str()).unwrap(), attribute(v))),
    )
}

fn resource(value: &Value) -> Resource {
    let attributes = value["attributes"].as_object().unwrap();
    let mut builder = Resource::builder(text(&attributes["service.name"]));
    if let Some(version) = attributes.get("service.version") {
        builder = builder.service_version(text(version));
    }
    builder.build().unwrap()
}

fn kind(value: &Value) -> InstrumentKind {
    match text(value) {
        "counter" => InstrumentKind::Counter,
        "up_down_counter" => InstrumentKind::UpDownCounter,
        "gauge" => InstrumentKind::Gauge,
        "histogram" => InstrumentKind::Histogram,
        "observable_gauge" => InstrumentKind::ObservableGauge,
        "observable_counter" => InstrumentKind::ObservableCounter,
        other => panic!("unknown kind {other}"),
    }
}

fn point(kind: InstrumentKind, value: &Value) -> Point {
    let attributes = attributes(&value["attributes"]);
    let start = nanos(&value["startTimeUnixNano"]);
    let time = nanos(&value["timeUnixNano"]);
    match kind {
        InstrumentKind::Histogram => {
            let bounds: Vec<f64> = array(value, "bounds").iter().map(float).collect();
            let counts = array(value, "bucketCounts")
                .iter()
                .map(|n| n.as_u64().unwrap())
                .collect();
            Point::Histogram(
                HistogramPoint::new(
                    attributes,
                    start,
                    time,
                    bounds,
                    counts,
                    float(&value["sum"]),
                    value["count"].as_u64().unwrap(),
                )
                .unwrap(),
            )
        }
        InstrumentKind::Gauge => Point::Gauge(GaugePoint::new(
            attributes,
            start,
            time,
            number(&value["value"]),
        )),
        _ => Point::Sum(SumPoint::new(
            attributes,
            start,
            time,
            kind == InstrumentKind::Counter,
            number(&value["value"]),
        )),
    }
}

fn snapshot(input: &Value) -> MetricSnapshot {
    let families = array(input, "families")
        .iter()
        .map(|family| {
            let kind = kind(&family["kind"]);
            let points: Vec<Point> = array(family, "points")
                .iter()
                .map(|p| point(kind, p))
                .collect();
            let whole = array(family, "points").iter().all(|p| p["value"].is_i64());
            let mut descriptor = Descriptor::builder(text(&family["name"]), kind)
                .description(text(&family["description"]))
                .unit(text(&family["unit"]));
            if whole && kind != InstrumentKind::Histogram {
                descriptor = descriptor.value_type(ValueType::Int);
            }
            Family::new(text(&family["scope"]), descriptor.build().unwrap(), points)
        })
        .collect();
    MetricSnapshot::new(resource(&input["resource"]), families)
}

#[test]
fn instrument_and_label_names() {
    let file = vectors("names");
    let telemetry = Telemetry::builder(Resource::builder("names").build().unwrap())
        .clock(Arc::new(ManualClock::new(0)))
        .metrics_pull(true)
        .build()
        .unwrap();
    let meter = telemetry.meter("vectors");
    // A gauge adds no Prometheus suffix, so the longest name stays registrable.
    for name in array(&file["instrumentNames"], "valid") {
        assert!(meter.gauge(text(name)).build().is_ok(), "{name}");
    }
    for name in array(&file["instrumentNames"], "invalid") {
        assert!(meter.gauge(text(name)).build().is_err(), "{name}");
    }
    for (group, valid) in [("valid", true), ("invalid", false)] {
        for (index, label) in array(&file["labelNames"], group).iter().enumerate() {
            let built = meter
                .counter::<u64>(&format!("labels.{group}.n{index}"))
                .label_names(&[text(label)])
                .build();
            assert_eq!(built.is_ok(), valid, "{label}");
        }
    }
    let _ = telemetry.shutdown(Duration::from_secs(1));
}

#[test]
fn prometheus_name_translation() {
    let file = vectors("names");
    for case in array(&file, "prometheusNames") {
        let descriptor = Descriptor::builder(text(&case["name"]), kind(&case["kind"]))
            .unit(text(&case["unit"]))
            .build()
            .unwrap();
        let name = translate_name(&descriptor).unwrap();
        assert_eq!(name.family(), case["family"], "{case}");
        assert_eq!(name.sample(), case["sample"], "{case}");
    }
    for case in array(&file, "prometheusLabels") {
        let translated = translate_label(text(&case["input"])).ok();
        assert_eq!(translated.as_deref(), case["expected"].as_str(), "{case}");
    }
}

#[test]
fn retry_status() {
    for case in array(&vectors("retry-status"), "cases") {
        let status = u16::try_from(case["status"].as_u64().unwrap()).unwrap();
        let verdict = classify_status(status, case["retryAfter"].as_str());
        let expected = text(&case["verdict"]);
        match verdict {
            Verdict::Success => assert_eq!(expected, "success", "{case}"),
            Verdict::Permanent => assert_eq!(expected, "permanent", "{case}"),
            Verdict::Retryable { after } => {
                assert_eq!(expected, "retry", "{case}");
                assert_eq!(
                    after.map(|d| d.as_secs()),
                    case["retryAfterSeconds"].as_u64(),
                    "{case}"
                );
            }
            other => panic!("unexpected verdict {other:?} for {case}"),
        }
    }
}

#[test]
fn backoff() {
    for case in array(&vectors("backoff"), "cases") {
        let strategy = match text(&case["strategy"]) {
            "exponential" => BackoffStrategy::Exponential,
            "linear" => BackoffStrategy::Linear,
            other => panic!("unknown strategy {other}"),
        };
        let backoff = Backoff::default()
            .with_strategy(strategy)
            .with_initial_delay(Duration::from_millis(case["initialMs"].as_u64().unwrap()))
            .with_max_delay(Duration::from_millis(case["maxMs"].as_u64().unwrap()))
            .with_multiplier(float(&case["multiplier"]))
            .with_jitter(float(&case["jitter"]));
        let attempt = u32::try_from(case["attempt"].as_u64().unwrap()).unwrap();
        let random = float(&case["random"]);
        let delay = backoff.delay(attempt, || random);
        let expected = float(&case["expectedMs"]);
        assert!(
            (delay.as_secs_f64() * 1000.0 - expected).abs() < 0.001,
            "{}: {delay:?}",
            case["name"]
        );
    }
}

/// The delta case is for the TypeScript implementation only: this crate is cumulative.
#[test]
fn otlp_metrics() {
    let mut checked = 0;
    for case in array(&vectors("otlp-metrics"), "cases") {
        if case["temporality"] != "cumulative" {
            continue;
        }
        let body = encode_metrics(&snapshot(&case["input"]), &OtlpOptions::new());
        let actual: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            numbers(&actual),
            numbers(&case["expected"]),
            "{}",
            case["name"]
        );
        checked += 1;
    }
    assert!(checked >= 5);
}

#[test]
fn prometheus_text() {
    for case in array(&vectors("prometheus"), "cases") {
        let options = TextOptions::new().target_info(case["targetInfo"].as_bool().unwrap());
        assert_eq!(
            encode_text(&snapshot(&case["input"]), &options),
            text(&case["expected"]),
            "{}",
            case["name"]
        );
    }
}

fn context(value: &Value) -> SpanContext {
    let context = SpanContext::new(
        text(&value["traceId"]).parse().unwrap(),
        text(&value["spanId"]).parse().unwrap(),
        true,
    );
    match value["traceState"].as_str() {
        Some(state) => context.with_tracestate(
            TraceState::from_members(state.split(',').filter_map(|m| m.split_once('='))).unwrap(),
        ),
        None => context,
    }
}

fn span(value: &Value, resource: &Resource) -> SpanData {
    let kind = match text(&value["kind"]) {
        "internal" => SpanKind::Internal,
        "server" => SpanKind::Server,
        "client" => SpanKind::Client,
        "producer" => SpanKind::Producer,
        "consumer" => SpanKind::Consumer,
        other => panic!("unknown kind {other}"),
    };
    let status = match text(&value["status"]["code"]) {
        "unset" => Status::Unset,
        "ok" => Status::Ok,
        "error" => Status::Error(value["status"]["message"].as_str().map(str::to_owned)),
        other => panic!("unknown status {other}"),
    };
    let events = array(value, "events")
        .iter()
        .map(|e| {
            SpanEvent::new(
                text(&e["name"]),
                nanos(&e["timeUnixNano"]),
                attributes(&e["attributes"]),
            )
        })
        .collect();
    let links = array(value, "links")
        .iter()
        .map(|l| SpanLink::new(context(l), attributes(&l["attributes"])))
        .collect();
    SpanData::new(
        text(&value["scope"]),
        context(value),
        text(&value["name"]),
        kind,
        nanos(&value["startTimeUnixNano"]),
        nanos(&value["endTimeUnixNano"]),
        resource.clone(),
    )
    .with_parent_span_id(value["parentSpanId"].as_str().map(|id| id.parse().unwrap()))
    .with_attributes(attributes(&value["attributes"]))
    .with_events(events)
    .with_links(links)
    .with_status(status)
}

#[test]
fn otlp_traces() {
    for case in array(&vectors("otlp-traces"), "cases") {
        let resource = resource(&case["input"]["resource"]);
        let spans: Vec<SpanData> = array(&case["input"], "spans")
            .iter()
            .map(|s| span(s, &resource))
            .collect();
        let actual: Value =
            serde_json::from_slice(&encode_traces(&spans, &OtlpOptions::new())).unwrap();
        assert_eq!(
            numbers(&actual),
            numbers(&case["expected"]),
            "{}",
            case["name"]
        );
    }
}
