//! Tests for `force_flush`, `shutdown`, `ShutdownGuard` and the flush on the last drop.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::{
    Attributes, ExportError, MetricExporter, MetricSnapshot, NullExporter, Reason, Resource,
    ShutdownGuard, Signal, Telemetry,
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

/// A scripted exporter that counts its calls.
struct Script {
    name: &'static str,
    clock: Arc<ManualClock>,
    export: Behaviour,
    flush: Behaviour,
    shutdown: Behaviour,
    exports: AtomicU64,
    flushes: AtomicU64,
    shutdowns: AtomicU64,
    seen: Mutex<Vec<MetricSnapshot>>,
}

impl Script {
    fn new(name: &'static str, clock: &Arc<ManualClock>) -> Self {
        Self {
            name,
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

    fn act(&self, b: Behaviour) -> Result<(), ExportError> {
        match b {
            Behaviour::Ok => Ok(()),
            Behaviour::Panic => panic!("scripted exporter panic"),
            Behaviour::Fail(e) => Err(e),
            Behaviour::Slow(d) => {
                self.clock.advance(d);
                Ok(())
            }
        }
    }
}

impl MetricExporter for Script {
    fn export(&self, snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        self.exports.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(snapshot.clone());
        self.act(self.export)
    }
    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        self.act(self.flush)
    }
    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        self.act(self.shutdown)
    }
    fn name(&self) -> &str {
        self.name
    }
}

fn telemetry(clock: &Arc<ManualClock>, exporters: Vec<Arc<dyn MetricExporter>>) -> Telemetry {
    let mut b = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::clone(clock) as _)
        .metrics_pull(true);
    for e in exporters {
        b = b.exporter(e);
    }
    b.build().unwrap()
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(1_000))
}

#[test]
fn flush_collects_once_and_exports_to_every_exporter() {
    let clock = clock();
    let a = Arc::new(Script::new("a", &clock));
    let b = Arc::new(Script::new("b", &clock));
    let t = telemetry(&clock, vec![a.clone(), b.clone()]);
    let c = t.meter("t").counter::<u64>("jobs").build().unwrap();
    c.add(3, &Attributes::new());
    let report = t.force_flush(SEC);
    assert_eq!(report.exporters().len(), 2);
    assert_eq!(report.exporters()[0].name(), "a");
    assert_eq!(report.exporters()[1].name(), "b");
    assert_eq!(
        (report.exported(), report.dropped(), report.timed_out()),
        (2, 0, 0)
    );
    assert_eq!(a.flushes.load(Ordering::SeqCst), 1);
    assert_eq!(b.exports.load(Ordering::SeqCst), 1);
    assert_eq!(
        a.seen.lock().unwrap().first(),
        b.seen.lock().unwrap().first()
    );
    assert_eq!(t.diagnostics().total(), 0);
}

#[test]
fn pull_only_handle_reports_nothing() {
    let t = telemetry(&clock(), Vec::new());
    assert!(t.force_flush(SEC).exporters().is_empty());
    assert!(t.shutdown(SEC).exporters().is_empty());
}

#[test]
fn panicking_exporter_is_contained_and_reported() {
    let clock = clock();
    let mut bad = Script::new("bad", &clock);
    bad.export = Behaviour::Panic;
    bad.flush = Behaviour::Panic;
    let good = Arc::new(Script::new("good", &clock));
    let t = telemetry(&clock, vec![Arc::new(bad), good.clone()]);
    let report = t.force_flush(SEC);
    let bad_report = &report.exporters()[0];
    assert_eq!((bad_report.exported(), bad_report.dropped()), (0, 2));
    assert_eq!(report.exporters()[1].exported(), 1);
    assert_eq!(good.exports.load(Ordering::SeqCst), 1);
    assert_eq!(
        t.diagnostics().count(Signal::Metrics, Reason::ExportFailed),
        2
    );
}

#[test]
fn retryable_counts_as_dropped_and_is_not_retried() {
    let clock = clock();
    let mut e = Script::new("r", &clock);
    e.export = Behaviour::Fail(ExportError::Retryable { after: Some(SEC) });
    let e = Arc::new(e);
    let t = telemetry(&clock, vec![e.clone()]);
    let report = t.force_flush(SEC);
    assert_eq!(
        (report.exported(), report.dropped(), report.timed_out()),
        (0, 1, 0)
    );
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn exporter_passing_the_deadline_is_timed_out_and_later_exporters_are_skipped() {
    let clock = clock();
    let mut slow = Script::new("slow", &clock);
    slow.export = Behaviour::Slow(Duration::from_secs(2));
    let late = Arc::new(Script::new("late", &clock));
    let t = telemetry(&clock, vec![Arc::new(slow), late.clone()]);
    let report = t.force_flush(SEC);
    let first = &report.exporters()[0];
    assert_eq!((first.exported(), first.timed_out()), (0, 2));
    let second = &report.exporters()[1];
    assert_eq!((second.exported(), second.timed_out()), (0, 2));
    assert_eq!(late.exports.load(Ordering::SeqCst), 0);
    assert_eq!(
        t.diagnostics().count(Signal::Metrics, Reason::ExportFailed),
        4
    );
}

#[test]
fn exporter_timeout_error_counts_timed_out() {
    let clock = clock();
    let mut e = Script::new("t", &clock);
    e.flush = Behaviour::Fail(ExportError::Timeout);
    let t = telemetry(&clock, vec![Arc::new(e)]);
    let report = t.force_flush(SEC);
    assert_eq!(
        (report.exported(), report.dropped(), report.timed_out()),
        (1, 0, 1)
    );
}

#[test]
fn shutdown_exports_once_shuts_exporters_down_and_is_idempotent() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    let first = t.shutdown(SEC);
    assert_eq!(first.exported(), 1);
    assert_eq!(e.shutdowns.load(Ordering::SeqCst), 1);
    clock.advance(Duration::from_secs(10));
    assert_eq!(t.clone().shutdown(Duration::ZERO), first);
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
    assert_eq!(e.shutdowns.load(Ordering::SeqCst), 1);
}

#[test]
fn flush_after_shutdown_exports_nothing() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    let _ = t.shutdown(SEC);
    let report = t.force_flush(SEC);
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn recording_after_shutdown_never_panics() {
    let clock = clock();
    let t = telemetry(&clock, vec![Arc::new(NullExporter)]);
    let c = t.meter("t").counter::<u64>("jobs").build().unwrap();
    let _ = t.shutdown(SEC);
    c.add(1, &Attributes::new());
    let _ = t.collect();
}

#[test]
fn failing_shutdown_is_reported() {
    let clock = clock();
    let mut e = Script::new("e", &clock);
    e.shutdown = Behaviour::Panic;
    let t = telemetry(&clock, vec![Arc::new(e)]);
    let report = t.shutdown(SEC);
    assert_eq!((report.exported(), report.dropped()), (1, 1));
}

#[test]
fn guard_shuts_down_on_drop_and_is_idempotent_with_explicit_shutdown() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    {
        let guard = ShutdownGuard::new(t.clone());
        assert_eq!(format!("{guard:?}"), "ShutdownGuard { bound: 5s, .. }");
    }
    assert_eq!(e.shutdowns.load(Ordering::SeqCst), 1);

    let e2 = Arc::new(Script::new("e2", &clock));
    let t2 = telemetry(&clock, vec![e2.clone()]);
    {
        let _guard = ShutdownGuard::new(t2.clone()).with_bound(SEC);
        let _ = t2.shutdown(SEC);
    }
    assert_eq!(e2.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(e2.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn guard_drop_contains_a_panicking_exporter() {
    let clock = clock();
    let mut e = Script::new("e", &clock);
    e.export = Behaviour::Panic;
    e.shutdown = Behaviour::Panic;
    let t = telemetry(&clock, vec![Arc::new(e)]);
    drop(ShutdownGuard::new(t));
}

#[test]
fn dropping_the_last_handle_flushes_but_clones_do_not() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    let clone = t.clone();
    drop(t);
    assert_eq!(e.exports.load(Ordering::SeqCst), 0);
    drop(clone);
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
    assert_eq!(e.flushes.load(Ordering::SeqCst), 1);
    assert_eq!(e.shutdowns.load(Ordering::SeqCst), 0);
}

#[test]
fn dropping_after_shutdown_does_not_flush_again() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    let _ = t.shutdown(SEC);
    drop(t);
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn drop_flush_uses_a_one_second_bound() {
    let clock = clock();
    let mut e = Script::new("e", &clock);
    e.export = Behaviour::Slow(Duration::from_millis(1500));
    let e = Arc::new(e);
    let t = telemetry(&clock, vec![e.clone()]);
    drop(t);
    assert_eq!(e.exports.load(Ordering::SeqCst), 1);
    // The flush call itself is skipped: the bound had passed after the export.
    assert_eq!(e.flushes.load(Ordering::SeqCst), 0);
}

#[test]
fn drop_flush_contains_a_panicking_exporter() {
    let clock = clock();
    let mut e = Script::new("e", &clock);
    e.export = Behaviour::Panic;
    drop(telemetry(&clock, vec![Arc::new(e)]));
}

#[test]
fn concurrent_shutdowns_agree() {
    let clock = clock();
    let e = Arc::new(Script::new("e", &clock));
    let t = telemetry(&clock, vec![e.clone()]);
    let reports: Vec<_> = (0..4)
        .map(|_| {
            let t = t.clone();
            std::thread::spawn(move || t.shutdown(SEC))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    assert!(reports.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(e.shutdowns.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "testing")]
mod memory {
    use super::*;
    use pawells_metrics::InMemoryMetricExporter;

    #[test]
    fn flush_and_shutdown_reach_the_in_memory_exporter() {
        let clock = clock();
        let mem = Arc::new(InMemoryMetricExporter::new());
        let t = telemetry(&clock, vec![mem.clone()]);
        let c = t.meter("t").counter::<u64>("jobs").build().unwrap();
        c.add(2, &Attributes::new());
        assert_eq!(t.force_flush(SEC).exported(), 1);
        assert_eq!(mem.snapshots().len(), 1);
        assert_eq!(t.shutdown(SEC).exported(), 1);
        assert_eq!(mem.snapshots().len(), 2);
        assert!(mem.is_shut_down());
    }

    #[test]
    fn scripted_failure_is_dropped() {
        let clock = clock();
        let mem = Arc::new(InMemoryMetricExporter::new());
        mem.fail_with(ExportError::Permanent);
        let t = telemetry(&clock, vec![mem.clone()]);
        let report = t.force_flush(SEC);
        assert_eq!((report.exported(), report.dropped()), (0, 1));
        assert_eq!(mem.snapshots().len(), 0);
    }

    #[test]
    fn last_drop_flushes_into_the_exporter() {
        let clock = clock();
        let mem = Arc::new(InMemoryMetricExporter::new());
        drop(telemetry(&clock, vec![mem.clone()]));
        assert_eq!(mem.snapshots().len(), 1);
    }
}
