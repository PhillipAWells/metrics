//! Tests for spans through `Telemetry::tracer` and the span lanes (M2-4c).

#![cfg(feature = "testing")]

use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_metrics::{
    AlwaysOff, AlwaysOn, Context, EntropyIds, InMemorySpanExporter, ParentBased, Resource, Sampler,
    SpanData, Telemetry,
};

const SEC: Duration = Duration::from_secs(1);

fn telemetry(sampler: impl Sampler + 'static) -> (Telemetry, Arc<InMemorySpanExporter>) {
    let exporter = Arc::new(InMemorySpanExporter::new());
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(10)))
        .span_exporter(exporter.clone())
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(7))))
        .sampler(Arc::new(sampler))
        .build()
        .unwrap();
    (telemetry, exporter)
}

#[test]
fn spans_export_on_force_flush() {
    let (t, mem) = telemetry(ParentBased::new(AlwaysOn));
    t.tracer("scope").span("op").start().end();
    assert!(mem.spans().is_empty(), "nothing leaves before a flush");
    let report = t.force_flush(SEC);
    assert_eq!(mem.spans().len(), 1);
    assert_eq!(report.exporters()[0].exported(), 1);
}

#[test]
fn spans_export_in_end_order() {
    let (t, mem) = telemetry(ParentBased::new(AlwaysOn));
    let tracer = t.tracer("scope");
    let (a, b, c) = (
        tracer.span("a").start(),
        tracer.span("b").start(),
        tracer.span("c").start(),
    );
    b.end();
    c.end();
    a.end();
    let _ = t.force_flush(SEC);
    let names: Vec<String> = mem.spans().iter().map(|s| s.name().to_owned()).collect();
    assert_eq!(names, ["b", "c", "a"]);
}

#[test]
fn unsampled_spans_are_never_exported() {
    let (t, mem) = telemetry(AlwaysOff);
    let span = t.tracer("scope").span("op").start();
    assert!(!span.is_recording());
    span.end();
    let report = t.force_flush(SEC);
    assert!(mem.spans().is_empty());
    assert_eq!(report.exporters()[0].exported(), 0);
}

#[test]
fn child_and_parent_share_a_trace_id() {
    let (t, mem) = telemetry(ParentBased::new(AlwaysOn));
    let tracer = t.tracer("scope");
    let parent = tracer.span("parent").start();
    let ctx = Context::with_span(parent.context().clone());
    let child = tracer.span("child").parent(&ctx).start();
    let parent_id = parent.context().span_id;
    child.end();
    parent.end();
    let _ = t.force_flush(SEC);
    let spans = mem.spans();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].context().trace_id, spans[1].context().trace_id);
    let child = spans.iter().find(|s| s.name() == "child").unwrap();
    assert_eq!(child.parent_span_id(), Some(parent_id));
}

#[test]
fn tracer_and_meter_share_one_resource() {
    let (t, mem) = telemetry(ParentBased::new(AlwaysOn));
    let counter = t.meter("scope").counter::<u64>("jobs").build().unwrap();
    counter.add(1, &pawells_metrics::Attributes::new());
    t.tracer("scope").span("op").start().end();
    let _ = t.force_flush(SEC);
    let spans = mem.spans();
    let span: &SpanData = spans.first().unwrap();
    assert_eq!(span.resource(), t.collect().resource());
    assert_eq!(span.resource().service_name(), "svc");
}
