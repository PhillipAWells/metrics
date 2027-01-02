//! Exemplars recorded inside a span carry that span's ids, and they match the exported span
//! (feature `testing`).

#![cfg(feature = "testing")]

use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_metrics::SpanData;
use pawells_metrics::{
    AlwaysOff, Attributes, EntropyIds, Exemplar, InMemorySpanExporter, Key, Point, Resource,
    Sampler, Telemetry, Value,
};

const FLUSH: Duration = Duration::from_secs(1);

fn telemetry(sampler: Option<Arc<dyn Sampler>>) -> (Telemetry, Arc<InMemorySpanExporter>) {
    let exporter = Arc::new(InMemorySpanExporter::new());
    let mut builder = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(5_000_000_000)))
        .metrics_pull(true)
        .span_exporter(exporter.clone())
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(7))));
    if let Some(sampler) = sampler {
        builder = builder.sampler(sampler);
    }
    (builder.build().unwrap(), exporter)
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

fn span_named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans
        .iter()
        .find(|s| s.name() == name)
        .unwrap_or_else(|| panic!("no span named {name}"))
}

#[test]
fn counter_add_inside_a_sampled_span_carries_the_span_ids_as_exemplar() {
    let (telemetry, _) = telemetry(None);
    let jobs = telemetry
        .meter("app")
        .counter::<u64>("jobs")
        .label_names(&["queue"])
        .build()
        .unwrap();
    let job = telemetry.tracer("app").span("job").start();
    let ids = job.context().clone();
    {
        let _guard = job.enter();
        jobs.add(4, &attrs(&[("queue", "a")]));
    }
    job.end();

    let found = exemplars(&telemetry, "jobs");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].value(), 4.0);
    assert_eq!(found[0].trace_id(), ids.trace_id);
    assert_eq!(found[0].span_id(), ids.span_id);
}

#[test]
fn unsampled_span_leaves_no_exemplar() {
    let (telemetry, _) = telemetry(Some(Arc::new(AlwaysOff)));
    let jobs = telemetry
        .meter("app")
        .counter::<u64>("jobs")
        .build()
        .unwrap();
    let job = telemetry.tracer("app").span("job").start();
    assert!(!job.is_recording());
    {
        let _guard = job.enter();
        jobs.add(1, &Attributes::new());
    }
    job.end();
    assert!(exemplars(&telemetry, "jobs").is_empty());
}

#[test]
fn exemplar_trace_id_matches_the_exported_span() {
    let (telemetry, exporter) = telemetry(None);
    let jobs = telemetry
        .meter("app")
        .counter::<u64>("jobs")
        .build()
        .unwrap();
    let job = telemetry.tracer("app").span("job").start();
    {
        let _guard = job.enter();
        jobs.add(1, &Attributes::new());
    }
    job.end();
    let report = telemetry.force_flush(FLUSH);
    assert_eq!(report.exported(), 1, "one span, no metric exporter");

    let spans = exporter.spans();
    let exported = span_named(&spans, "job");
    let found = exemplars(&telemetry, "jobs");
    assert_eq!(found[0].trace_id(), exported.context().trace_id);
    assert_eq!(found[0].span_id(), exported.context().span_id);
}

#[test]
fn histogram_record_inside_a_sampled_span_lands_in_the_right_bucket_with_ids() {
    let (telemetry, _) = telemetry(None);
    let latency = telemetry
        .meter("app")
        .histogram("latency")
        .buckets(&[1.0, 5.0])
        .build()
        .unwrap();
    let job = telemetry.tracer("app").span("job").start();
    let ids = job.context().clone();
    {
        let _guard = job.enter();
        latency.record(3.0, &Attributes::new());
    }
    job.end();

    let found = exemplars(&telemetry, "latency");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].value(), 3.0);
    assert_eq!(found[0].trace_id(), ids.trace_id);
    assert_eq!(found[0].span_id(), ids.span_id);
}
