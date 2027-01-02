//! Tests for the `Telemetry` handle, its builder and the self-metrics.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pawells_core::clock::ManualClock;
use pawells_metrics::{
    Attributes, DiagnosticHandler, ExportError, Key, NullExporter, Reason, Resource, Signal,
    Telemetry, TelemetryBuilder, TelemetryError, Value,
};

fn resource() -> Resource {
    Resource::builder("svc").build().unwrap()
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(1_000))
}

fn pull() -> Telemetry {
    Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .build()
        .unwrap()
}

fn attrs(key: &str, value: &str) -> Attributes {
    Attributes::from_pairs([(Key::new(key).unwrap(), Value::from(value))])
}

#[test]
fn handles_are_send_sync_clone() {
    fn check<T: Send + Sync + Clone + 'static>() {}
    fn send_sync<T: Send + Sync>() {}
    check::<Telemetry>();
    send_sync::<TelemetryBuilder>();
    send_sync::<pawells_metrics::Meter>();
}

#[test]
fn missing_clock_is_reported() {
    let err = Telemetry::builder(resource()).metrics_pull(true).build();
    assert_eq!(err.err(), Some(TelemetryError::MissingClock));
}

#[test]
fn neither_exporter_nor_pull_is_no_exporter() {
    let err = Telemetry::builder(resource()).clock(clock()).build();
    assert_eq!(err.err(), Some(TelemetryError::NoExporter));
    let err = Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(false)
        .build();
    assert_eq!(err.err(), Some(TelemetryError::NoExporter));
}

#[test]
fn an_exporter_or_pull_each_suffice() {
    assert!(
        Telemetry::builder(resource())
            .clock(clock())
            .exporter(Arc::new(NullExporter))
            .build()
            .is_ok()
    );
    assert!(
        Telemetry::builder(resource())
            .clock(clock())
            .metrics_pull(true)
            .build()
            .is_ok()
    );
}

#[test]
fn clones_share_one_registry() {
    let a = pull();
    let b = a.clone();
    let counter = a.meter("one").counter::<u64>("jobs").build().unwrap();
    // The same descriptor through the other clone is the same instrument.
    let again = b.meter("two").counter::<u64>("jobs").build().unwrap();
    counter.add(2, &Attributes::new());
    again.add(3, &Attributes::new());
    let snapshot = b.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == "jobs")
        .unwrap();
    assert_eq!(family.scope(), "one");
    assert_eq!(family.points().len(), 1);
}

#[test]
fn collect_attaches_the_resource_and_orders_families() {
    let telemetry = pull();
    let meter = telemetry.meter("s");
    for name in ["zeta", "alpha", "mid"] {
        meter.gauge(name).build().unwrap();
    }
    let snapshot = telemetry.collect();
    assert_eq!(snapshot.resource().service_name(), "svc");
    let names: Vec<_> = snapshot
        .families()
        .iter()
        .map(|f| f.descriptor().name())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);
    for name in ["zeta", "alpha", "mid"] {
        assert!(names.contains(&name));
    }
}

#[test]
fn collect_is_deterministic_without_recording() {
    let telemetry = pull();
    let c = telemetry.meter("s").counter::<u64>("jobs").build().unwrap();
    c.add(1, &attrs("k", "b"));
    c.add(1, &attrs("k", "a"));
    assert_eq!(telemetry.collect(), telemetry.collect());
}

#[test]
fn self_metrics_are_registered_instruments() {
    let telemetry = pull();
    let snapshot = telemetry.collect();
    let names: Vec<_> = snapshot
        .families()
        .iter()
        .map(|f| f.descriptor().name())
        .collect();
    assert!(names.contains(&"pawells.telemetry.records.dropped"));
    assert!(names.contains(&"pawells.telemetry.series.overflow"));
    // The names belong to the registry: registering them again with another shape conflicts.
    let err = telemetry
        .meter("x")
        .gauge("pawells.telemetry.records.dropped")
        .build();
    assert_eq!(err.err(), Some(TelemetryError::ConflictingDescriptor));
}

#[test]
fn dropped_self_metric_mirrors_diagnostics() {
    let telemetry = pull();
    let counter = telemetry.meter("s").counter::<f64>("jobs").build().unwrap();
    counter.add(-1.0, &Attributes::new());
    counter.add(f64::NAN, &Attributes::new());
    assert_eq!(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::InvalidValue),
        2
    );
    let snapshot = telemetry.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == "pawells.telemetry.records.dropped")
        .unwrap();
    assert_eq!(family.points().len(), 1);
    let point = family.points().first().unwrap();
    assert_eq!(
        point.attributes().get("signal"),
        Some(&Value::from("metrics"))
    );
    assert_eq!(
        point.attributes().get("reason"),
        Some(&Value::from("invalid_value"))
    );
    match point {
        pawells_metrics::Point::Sum(sum) => assert_eq!(sum.value().as_f64(), 2.0),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn overflow_self_metric_names_the_folding_instrument() {
    let telemetry = pull();
    let meter = telemetry.meter("s");
    let folding = meter
        .counter::<u64>("busy")
        .label_names(&["id"])
        .series_limit(1)
        .build()
        .unwrap();
    meter
        .counter::<u64>("calm")
        .label_names(&["id"])
        .build()
        .unwrap()
        .add(1, &attrs("id", "x"));
    folding.add(1, &attrs("id", "a"));
    folding.add(1, &attrs("id", "b"));
    let snapshot = telemetry.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == "pawells.telemetry.series.overflow")
        .unwrap();
    let instruments: Vec<_> = family
        .points()
        .iter()
        .map(|p| p.attributes().get("instrument").cloned())
        .collect();
    assert_eq!(instruments, [Some(Value::from("busy"))]);
}

struct Counting(AtomicU64);

impl DiagnosticHandler for Counting {
    fn on_drop(&self, _: Signal, _: Reason, count: u64) {
        self.0.fetch_add(count, Ordering::Relaxed);
    }
}

#[test]
fn diagnostic_handler_sees_each_drop() {
    let handler = Arc::new(Counting(AtomicU64::new(0)));
    let telemetry = Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .diagnostic_handler(handler.clone())
        .build()
        .unwrap();
    let c = telemetry.meter("s").counter::<f64>("jobs").build().unwrap();
    c.add(-1.0, &Attributes::new());
    assert_eq!(handler.0.load(Ordering::Relaxed), 1);
    assert_eq!(telemetry.diagnostics().total(), 1);
}

#[test]
fn attribute_limits_are_reported() {
    let limits = pawells_metrics::AttributeLimits {
        max_attributes: 3,
        ..pawells_metrics::AttributeLimits::default()
    };
    let telemetry = Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .attribute_limits(limits)
        .build()
        .unwrap();
    assert_eq!(telemetry.attribute_limits(), limits);
    assert_eq!(
        pull().attribute_limits(),
        pawells_metrics::AttributeLimits::default()
    );
}

fn limited(limits: pawells_metrics::AttributeLimits) -> Telemetry {
    Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .attribute_limits(limits)
        .build()
        .unwrap()
}

fn first_point_attrs(telemetry: &Telemetry, name: &str) -> Attributes {
    let snapshot = telemetry.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == name)
        .unwrap();
    family.points().first().unwrap().attributes().clone()
}

#[test]
fn attribute_limits_truncate_values_without_a_policy() {
    let telemetry = limited(pawells_metrics::AttributeLimits {
        max_value_len: 8,
        ..pawells_metrics::AttributeLimits::default()
    });
    let c = telemetry
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["k"])
        .build()
        .unwrap();
    c.add(1, &attrs("k", "abcdefghijklmnop"));
    let stored = first_point_attrs(&telemetry, "jobs");
    match stored.get("k") {
        Some(Value::Str(text)) => assert!(text.len() <= 8),
        other => panic!("unexpected {other:?}"),
    }
    assert!(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::Limits)
            > 0
    );
}

#[test]
fn attribute_limits_fold_the_key_count_without_a_policy() {
    let telemetry = limited(pawells_metrics::AttributeLimits {
        max_attributes: 1,
        ..pawells_metrics::AttributeLimits::default()
    });
    let c = telemetry
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["a", "b"])
        .build()
        .unwrap();
    let both = Attributes::from_pairs([
        (Key::new("a").unwrap(), Value::from("1")),
        (Key::new("b").unwrap(), Value::from("2")),
    ]);
    c.add(1, &both);
    assert_eq!(first_point_attrs(&telemetry, "jobs").len(), 1);
    assert!(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::Limits)
            > 0
    );
}

#[cfg(feature = "redaction")]
#[test]
fn attribute_limits_apply_with_a_policy() {
    use pawells_metrics::redaction::AttributePolicy;

    let telemetry = Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .attribute_policy(AttributePolicy::new())
        .attribute_limits(pawells_metrics::AttributeLimits {
            max_value_len: 8,
            ..pawells_metrics::AttributeLimits::default()
        })
        .build()
        .unwrap();
    let c = telemetry
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["k"])
        .build()
        .unwrap();
    c.add(1, &attrs("k", "abcdefghijklmnop"));
    match first_point_attrs(&telemetry, "jobs").get("k") {
        Some(Value::Str(text)) => assert!(text.len() <= 8),
        other => panic!("unexpected {other:?}"),
    }
    assert!(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::Limits)
            > 0
    );
}

#[cfg(feature = "redaction")]
#[test]
fn attribute_policy_redacts_at_series_creation() {
    use pawells_metrics::redaction::AttributePolicy;

    let telemetry = Telemetry::builder(resource())
        .clock(clock())
        .metrics_pull(true)
        .attribute_policy(AttributePolicy::new())
        .build()
        .unwrap();
    let c = telemetry
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["detail"])
        .build()
        .unwrap();
    c.add(1, &attrs("detail", "sk-abcdefghijklmnopqrstuvwx"));
    let text = format!("{:?}", telemetry.collect());
    assert!(!text.contains("sk-abcdefghijklmnopqrstuvwx"));
    let snapshot = telemetry.collect();
    let family = snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == "jobs")
        .unwrap();
    assert_eq!(
        family
            .points()
            .first()
            .and_then(|p| p.attributes().get("detail")),
        Some(&Value::from("[REDACTED_OPENAI_KEY]"))
    );
}

const SENTINEL: &str = "sk-SENTINELsentinelSENTINEL0123";

#[test]
fn debug_of_handle_builder_and_errors_carries_no_value() {
    let resource = Resource::builder(SENTINEL).build().unwrap();
    let builder = Telemetry::builder(resource)
        .clock(clock())
        .metrics_pull(true);
    let builder_text = format!("{builder:?}");
    let telemetry = builder.build().unwrap();
    let c = telemetry
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["k"])
        .build()
        .unwrap();
    c.add(1, &attrs("k", SENTINEL));
    let mut texts = vec![
        builder_text,
        format!("{telemetry:?}"),
        format!("{:?}", telemetry.meter("s")),
        format!("{:?}", telemetry.diagnostics()),
    ];
    for err in [
        TelemetryError::InvalidName,
        TelemetryError::InvalidLabel,
        TelemetryError::InvalidBuckets,
        TelemetryError::ConflictingDescriptor,
        TelemetryError::LimitExceeded,
        TelemetryError::MissingClock,
        TelemetryError::NoExporter,
        TelemetryError::MissingIdGenerator,
        TelemetryError::SpanOptionsWithoutExporter,
        TelemetryError::InvalidEndpoint,
        TelemetryError::Config,
        TelemetryError::AlreadyInstalled,
    ] {
        texts.push(format!("{err:?} {err}"));
    }
    for err in [
        ExportError::Permanent,
        ExportError::Timeout,
        ExportError::Shutdown,
    ] {
        texts.push(format!("{err:?} {err}"));
    }
    for text in texts {
        assert!(!text.contains(SENTINEL), "{text}");
        assert!(!text.contains("SENTINEL"), "{text}");
    }
}
