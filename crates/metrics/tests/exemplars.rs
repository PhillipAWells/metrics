//! End-to-end exemplar capture through `Telemetry`.

use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::{
    Attributes, Context, Exemplar, Key, Point, Resource, SpanContext, SpanId, Telemetry, TraceId,
    Value,
};

const SECOND: Duration = Duration::from_secs(1);

fn telemetry_with(
    configure: impl FnOnce(pawells_metrics::TelemetryBuilder) -> pawells_metrics::TelemetryBuilder,
) -> (Telemetry, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(5_000_000_000));
    let builder = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(clock.clone())
        .metrics_pull(true);
    (configure(builder).build().unwrap(), clock)
}

fn fixture() -> (Telemetry, Arc<ManualClock>) {
    telemetry_with(|b| b)
}

fn span(n: u8, sampled: bool) -> Context {
    let trace = TraceId::from_bytes([n; 16]).unwrap();
    let span = SpanId::from_bytes([n; 8]).unwrap();
    Context::with_span(SpanContext::new(trace, span, sampled))
}

fn attrs(pairs: &[(&str, &str)]) -> Attributes {
    Attributes::from_pairs(
        pairs
            .iter()
            .map(|(k, v)| (Key::new(*k).unwrap(), Value::from(*v))),
    )
}

/// Exemplars of the only series of family `name`.
fn exemplars(telemetry: &Telemetry, name: &str) -> Vec<Exemplar> {
    let snapshot = telemetry.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == name)
        .unwrap();
    assert_eq!(family.points().len(), 1);
    match family.points().first().unwrap() {
        Point::Sum(p) => p.exemplars().to_vec(),
        Point::Histogram(p) => p.exemplars().to_vec(),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn sampled_span_gives_a_counter_exemplar_with_its_ids_and_value() {
    let (telemetry, _) = fixture();
    let jobs = telemetry
        .meter("t")
        .counter::<u64>("jobs")
        .label_names(&["queue"])
        .build()
        .unwrap();
    {
        let _guard = span(3, true).attach();
        jobs.add(7, &attrs(&[("queue", "a"), ("user", "bob")]));
    }
    let found = exemplars(&telemetry, "jobs");
    assert_eq!(found.len(), 1);
    let e = &found[0];
    assert_eq!(e.value(), 7.0);
    assert_eq!(e.trace_id(), TraceId::from_bytes([3; 16]).unwrap());
    assert_eq!(e.span_id(), SpanId::from_bytes([3; 8]).unwrap());
    assert_eq!(e.time_unix_nano(), 5_000_000_000);
    // Only the attribute the series key drops is filtered.
    assert_eq!(e.filtered_attributes(), &attrs(&[("user", "bob")]));
}

#[test]
fn unsampled_span_no_span_and_a_dropped_guard_give_none() {
    let (telemetry, _) = fixture();
    let jobs = telemetry.meter("t").counter::<u64>("jobs").build().unwrap();
    let none = Attributes::new();
    {
        let _guard = span(1, false).attach();
        jobs.add(1, &none);
    }
    jobs.add(1, &none);
    {
        let _guard = span(2, true).attach();
    }
    jobs.add(1, &none);
    jobs.bind(&none).add(1);
    assert!(exemplars(&telemetry, "jobs").is_empty());
}

#[test]
fn replacement_waits_a_second_on_the_injected_clock() {
    let (telemetry, clock) = fixture();
    let jobs = telemetry.meter("t").counter::<u64>("jobs").build().unwrap();
    let none = Attributes::new();
    {
        let _guard = span(1, true).attach();
        jobs.add(1, &none);
        clock.advance(Duration::from_millis(999));
        jobs.add(2, &none);
    }
    assert_eq!(exemplars(&telemetry, "jobs")[0].value(), 1.0);
    clock.advance(Duration::from_millis(1));
    {
        let _guard = span(4, true).attach();
        jobs.add(3, &none);
    }
    let found = exemplars(&telemetry, "jobs");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].value(), 3.0);
    assert_eq!(found[0].trace_id(), TraceId::from_bytes([4; 16]).unwrap());
    clock.advance(SECOND);
    {
        let _guard = span(5, true).attach();
        jobs.bind(&none).add(9);
    }
    assert_eq!(exemplars(&telemetry, "jobs")[0].value(), 9.0);
}

#[test]
fn histogram_exemplars_land_in_the_bucket_of_the_value() {
    let (telemetry, _) = fixture();
    let latency = telemetry
        .meter("t")
        .histogram("latency")
        .buckets(&[1.0, 5.0])
        .build()
        .unwrap();
    let none = Attributes::new();
    {
        let _guard = span(1, true).attach();
        latency.record(0.5, &none);
        latency.bind(&none).record(5.0);
        latency.record(9.0, &none);
        // Second record into an occupied slot within the second is limited.
        latency.record(0.25, &none);
    }
    let found = exemplars(&telemetry, "latency");
    // Empty slots fill whatever the rate limit; the fourth record hits an occupied slot within
    // the second and is dropped.
    let values: Vec<f64> = found.iter().map(Exemplar::value).collect();
    assert_eq!(values, vec![0.5, 5.0, 9.0]);
}

#[test]
fn exemplar_attributes_are_bounded() {
    let (telemetry, _) = fixture();
    let jobs = telemetry.meter("t").counter::<u64>("jobs").build().unwrap();
    let keys: Vec<String> = (0..20).map(|i| format!("key{i:02}")).collect();
    let pairs: Vec<(&str, &str)> = keys.iter().map(|k| (k.as_str(), "v")).collect();
    {
        let _guard = span(1, true).attach();
        jobs.add(1, &attrs(&pairs));
    }
    let found = exemplars(&telemetry, "jobs");
    assert_eq!(found[0].filtered_attributes().len(), 8);
}

#[cfg(feature = "redaction")]
#[test]
fn a_secret_in_the_filtered_attributes_is_redacted() {
    use pawells_metrics::redaction::AttributePolicy;

    const SENTINEL: &str = "sk-abcdefghijklmnopqrstuvwx";
    let (telemetry, _) = telemetry_with(|b| b.attribute_policy(AttributePolicy::default()));
    let jobs = telemetry.meter("t").counter::<u64>("jobs").build().unwrap();
    let with_secret = Attributes::from_pairs([
        (Key::new("note").unwrap(), Value::from(SENTINEL)),
        (Key::new("password").unwrap(), Value::from("hunter2")),
    ]);
    {
        let _guard = span(1, true).attach();
        jobs.add(1, &with_secret);
    }
    let found = exemplars(&telemetry, "jobs");
    let text = format!("{:?}", found[0].filtered_attributes());
    assert!(!text.contains(SENTINEL), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    assert!(!found[0].filtered_attributes().is_empty());
}
