//! Tests for `force_flush`, `shutdown` and the last-drop flush over the span lanes (M2-4c).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_metrics::{
    AlwaysOn, Attributes, DiagnosticHandler, EntropyIds, ExportError, MetricExporter,
    MetricSnapshot, ParentBased, Reason, Resource, Signal, SpanData, SpanExporter, Telemetry,
};

const SEC: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
enum Behaviour {
    Ok,
    Panic,
    Fail(ExportError),
    /// Succeeds, but moves the monotonic clock by this much while doing so.
    Slow(Duration),
}

/// A span exporter that records what it receives and counts its calls.
struct Scripted {
    clock: Arc<ManualClock>,
    export: Behaviour,
    flush: Behaviour,
    shutdown: Behaviour,
    exports: AtomicU64,
    flushes: AtomicU64,
    shutdowns: AtomicU64,
    seen: Mutex<Vec<SpanData>>,
}

impl Scripted {
    fn new(clock: &Arc<ManualClock>) -> Self {
        Self {
            clock: Arc::clone(clock),
            export: Behaviour::Ok,
            flush: Behaviour::Ok,
            shutdown: Behaviour::Ok,
            exports: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            shutdowns: AtomicU64::new(0),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn act(&self, behaviour: Behaviour) -> Result<(), ExportError> {
        match behaviour {
            Behaviour::Ok => Ok(()),
            Behaviour::Panic => panic!("scripted span exporter panic"),
            Behaviour::Fail(error) => Err(error),
            Behaviour::Slow(by) => {
                self.clock.advance(by);
                Ok(())
            }
        }
    }

    fn names(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("lock")
            .iter()
            .map(|s| s.name().to_owned())
            .collect()
    }
}

impl SpanExporter for Scripted {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        self.exports.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .expect("lock")
            .extend(spans.iter().cloned());
        self.act(self.export)
    }
    fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        self.act(self.flush)
    }
    fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        self.act(self.shutdown)
    }
    fn name(&self) -> &str {
        "scripted_span"
    }
}

/// A metric exporter with a fixed name, so report order can be checked.
struct Named(&'static str);

impl MetricExporter for Named {
    fn export(&self, _: &MetricSnapshot) -> Result<(), ExportError> {
        Ok(())
    }
    fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }
    fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }
    fn name(&self) -> &str {
        self.0
    }
}

fn new_clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(1_000))
}

fn telemetry(clock: &Arc<ManualClock>, span: Arc<Scripted>) -> Telemetry {
    Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::clone(clock) as _)
        .span_exporter(span)
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(3))))
        .sampler(Arc::new(ParentBased::new(AlwaysOn)))
        .build()
        .unwrap()
}

#[test]
fn shutdown_exports_pending_spans_then_is_idempotent() {
    let clock = new_clock();
    let span = Arc::new(Scripted::new(&clock));
    let t = telemetry(&clock, span.clone());
    let tracer = t.tracer("scope");
    tracer.span("a").start().end();
    tracer.span("b").start().end();
    let first = t.shutdown(SEC);
    assert_eq!(first.exporters()[0].exported(), 2);
    assert_eq!(span.names(), ["a", "b"]);
    assert_eq!(span.shutdowns.load(Ordering::SeqCst), 1);
    tracer.span("late").start().end();
    assert_eq!(t.shutdown(SEC), first);
    assert_eq!(span.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(span.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn panicking_span_exporter_is_contained_and_reported() {
    let clock = new_clock();
    let mut scripted = Scripted::new(&clock);
    scripted.export = Behaviour::Panic;
    scripted.flush = Behaviour::Panic;
    let span = Arc::new(scripted);
    let t = telemetry(&clock, span.clone());
    t.tracer("scope").span("op").start().end();
    let report = t.force_flush(SEC);
    let lane = &report.exporters()[0];
    assert_eq!((lane.exported(), lane.dropped()), (0, 2));
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        2
    );
    // The handle keeps working after the contained panic.
    let again = t.force_flush(SEC);
    assert_eq!(again.exporters().len(), 1);
}

#[test]
fn slow_span_exporter_is_reported_timed_out() {
    let clock = new_clock();
    let mut scripted = Scripted::new(&clock);
    scripted.export = Behaviour::Slow(Duration::from_secs(2));
    let span = Arc::new(scripted);
    let t = telemetry(&clock, span.clone());
    t.tracer("scope").span("op").start().end();
    let report = t.force_flush(SEC);
    let lane = &report.exporters()[0];
    // The batch returns past the deadline (one timeout) and the flush step is skipped (another).
    assert_eq!((lane.exported(), lane.timed_out()), (0, 2));
    assert_eq!(span.flushes.load(Ordering::SeqCst), 0);
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        2
    );
}

#[test]
fn span_after_shutdown_is_dropped_and_counted() {
    let clock = new_clock();
    let span = Arc::new(Scripted::new(&clock));
    let t = telemetry(&clock, span.clone());
    let _ = t.shutdown(SEC);
    let late = t.tracer("scope").span("late").start();
    assert!(late.is_recording());
    late.end();
    assert!(span.names().is_empty());
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::Rejected), 1);
    let report = t.force_flush(SEC);
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    assert_eq!(span.exports.load(Ordering::SeqCst), 0);
}

#[test]
fn drop_of_last_handle_flushes_spans_within_one_second() {
    let clock = new_clock();
    let span = Arc::new(Scripted::new(&clock));
    let t = telemetry(&clock, span.clone());
    t.tracer("scope").span("op").start().end();
    let clone = t.clone();
    drop(t);
    assert!(span.names().is_empty(), "a clone keeps the lanes open");
    drop(clone);
    assert_eq!(span.names(), ["op"]);
    assert_eq!(span.flushes.load(Ordering::SeqCst), 1);
    assert_eq!(span.shutdowns.load(Ordering::SeqCst), 0);

    // A slow export uses up the one-second bound, so the flush step is not called.
    let clock = new_clock();
    let mut scripted = Scripted::new(&clock);
    scripted.export = Behaviour::Slow(Duration::from_millis(1500));
    let slow = Arc::new(scripted);
    let t = telemetry(&clock, slow.clone());
    t.tracer("scope").span("op").start().end();
    drop(t);
    assert_eq!(slow.exports.load(Ordering::SeqCst), 1);
    assert_eq!(slow.flushes.load(Ordering::SeqCst), 0);
}

#[test]
fn reports_list_metric_then_span_exporters() {
    let clock = new_clock();
    let span = Arc::new(Scripted::new(&clock));
    let t = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::clone(&clock) as _)
        .exporter(Arc::new(Named("metric_one")))
        .span_exporter(span.clone())
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(3))))
        .build()
        .unwrap();
    let counter = t.meter("scope").counter::<u64>("jobs").build().unwrap();
    counter.add(1, &Attributes::new());
    t.tracer("scope").span("op").start().end();
    let report = t.force_flush(SEC);
    let names: Vec<&str> = report.exporters().iter().map(|r| r.name()).collect();
    assert_eq!(names, ["metric_one", "scripted_span"]);
    assert_eq!(report.exporters()[1].exported(), 1);
    let shutdown = t.shutdown(SEC);
    let names: Vec<&str> = shutdown.exporters().iter().map(|r| r.name()).collect();
    assert_eq!(names, ["metric_one", "scripted_span"]);
}

#[test]
fn export_errors_map_to_reasons() {
    let clock = new_clock();
    let mut retry = Scripted::new(&clock);
    retry.export = Behaviour::Fail(ExportError::Retryable { after: None });
    let retry = Arc::new(retry);
    let t = telemetry(&clock, retry.clone());
    t.tracer("scope").span("op").start().end();
    let report = t.force_flush(SEC);
    // The batch is dropped once and the flush step succeeds.
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    assert_eq!(retry.exports.load(Ordering::SeqCst), 1, "not retried");
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        1
    );
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::Rejected), 0);

    let mut refused = Scripted::new(&clock);
    refused.export = Behaviour::Fail(ExportError::Shutdown);
    let t = telemetry(&clock, Arc::new(refused));
    t.tracer("scope").span("op").start().end();
    let _ = t.force_flush(SEC);
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::Rejected), 1);
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        0
    );
}

/// A metric exporter whose every call answers `Shutdown`.
struct RefusingMetric;

impl MetricExporter for RefusingMetric {
    fn export(&self, _: &MetricSnapshot) -> Result<(), ExportError> {
        Err(ExportError::Shutdown)
    }
    fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
        Err(ExportError::Shutdown)
    }
    fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
        Err(ExportError::Shutdown)
    }
    fn name(&self) -> &str {
        "refusing_metric"
    }
}

/// Counts the `traces` / `rejected` drops it observes, so the count outlives every handle.
#[derive(Default)]
struct RejectedSpans(AtomicU64);

impl DiagnosticHandler for RejectedSpans {
    fn on_drop(&self, signal: Signal, reason: Reason, count: u64) {
        if matches!((signal, reason), (Signal::Traces, Reason::Rejected)) {
            self.0.fetch_add(count, Ordering::SeqCst);
        }
    }
}

#[test]
fn shutdown_answer_is_export_failed_on_metrics_and_rejected_on_spans() {
    let clock = new_clock();
    let t = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::clone(&clock) as _)
        .exporter(Arc::new(RefusingMetric))
        .build()
        .unwrap();
    let counter = t.meter("scope").counter::<u64>("jobs").build().unwrap();
    counter.add(1, &Attributes::new());
    let report = t.force_flush(SEC);
    // The export and the flush step both answer Shutdown: two drops, two export_failed.
    assert_eq!(
        (
            report.exporters()[0].exported(),
            report.exporters()[0].dropped()
        ),
        (0, 2)
    );
    assert_eq!(
        t.diagnostics().count(Signal::Metrics, Reason::ExportFailed),
        2
    );
    assert_eq!(t.diagnostics().count(Signal::Metrics, Reason::Rejected), 0);

    let mut refused = Scripted::new(&clock);
    refused.export = Behaviour::Fail(ExportError::Shutdown);
    let t = telemetry(&clock, Arc::new(refused));
    t.tracer("scope").span("op").start().end();
    let _ = t.force_flush(SEC);
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::Rejected), 1);
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        0
    );
}

#[test]
fn span_ended_after_last_handle_drop_is_refused() {
    let clock = new_clock();
    let span = Arc::new(Scripted::new(&clock));
    let rejected = Arc::new(RejectedSpans::default());
    let t = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::clone(&clock) as _)
        .span_exporter(span.clone())
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(3))))
        .sampler(Arc::new(ParentBased::new(AlwaysOn)))
        .diagnostic_handler(rejected.clone())
        .build()
        .unwrap();
    let tracer = t.tracer("scope");
    let held = tracer.span("held").start();
    assert!(held.is_recording());
    // The last handle goes away: the drop flush runs, then the lanes close.
    drop(t);
    assert_eq!(span.flushes.load(Ordering::SeqCst), 1);
    assert_eq!(span.shutdowns.load(Ordering::SeqCst), 0);

    held.end();
    tracer.span("late").start().end();
    assert!(
        span.names().is_empty(),
        "no span is exported after the drop"
    );
    assert_eq!(rejected.0.load(Ordering::SeqCst), 2);
}
