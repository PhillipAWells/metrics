#![cfg(all(feature = "http", feature = "testing"))]
//! The periodic metric reader (`TelemetryBuilder::periodic_reader`).
//!
//! The telemetry runs on a `ManualClock`, so the reader's backoff and interval arithmetic reads
//! a paused clock; the reader thread parks for the interval it computes (a few milliseconds
//! here) and every wait in a test ends on a channel message, bounded by a hang guard that a
//! passing run never reaches. No test sleeps.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::{
    Attributes, ExportError, MetricExporter, MetricSnapshot, Resource, RetryPolicy, Telemetry,
    TelemetryError,
};

const WAIT: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_millis(5);

/// Reports each export on a channel, returns scripted results, and reports its own drop.
struct Probe {
    exports: Mutex<Sender<usize>>,
    dropped: Mutex<Sender<()>>,
    script: Mutex<Vec<Result<(), ExportError>>>,
    seen: Mutex<usize>,
}

impl Probe {
    fn new(script: Vec<Result<(), ExportError>>) -> (Arc<Self>, Receiver<usize>, Receiver<()>) {
        let (exports, rx) = channel();
        let (dropped, gone) = channel();
        let probe = Arc::new(Self {
            exports: Mutex::new(exports),
            dropped: Mutex::new(dropped),
            script: Mutex::new(script),
            seen: Mutex::new(0),
        });
        (probe, rx, gone)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self
            .dropped
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .send(());
    }
}

impl MetricExporter for Probe {
    fn export(&self, _snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        let n = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            *seen += 1;
            *seen
        };
        let result = {
            let mut script = self.script.lock().unwrap_or_else(PoisonError::into_inner);
            if script.is_empty() {
                Ok(())
            } else {
                script.remove(0)
            }
        };
        let _ = self
            .exports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(n);
        result
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }
}

fn build(probe: &Arc<Probe>, interval: Duration) -> Result<Telemetry, TelemetryError> {
    Telemetry::builder(Resource::builder("svc").build()?)
        .clock(Arc::new(ManualClock::new(0)))
        .exporter(probe.clone())
        .periodic_reader(interval)
        .build()
}

#[test]
fn pushes_every_interval_without_a_flush() {
    let (probe, exports, _gone) = Probe::new(Vec::new());
    let telemetry = build(&probe, INTERVAL).unwrap();
    let counter = telemetry.meter("t").counter::<u64>("jobs").build().unwrap();
    counter.add(1, &Attributes::new());
    for expected in 1..=3 {
        assert_eq!(exports.recv_timeout(WAIT), Ok(expected));
    }
    drop(telemetry);
}

#[test]
fn shutdown_makes_the_final_push_before_the_first_interval() {
    let (probe, exports, _gone) = Probe::new(Vec::new());
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(0)))
        .exporter(probe.clone())
        .periodic_reader(Duration::from_secs(3600))
        .periodic_reader_retry(RetryPolicy::default())
        .build()
        .unwrap();
    // The first push is an hour away: nothing is exported yet, and shutdown does the final one.
    assert!(exports.try_recv().is_err());
    let report = telemetry.shutdown(Duration::from_secs(1));
    assert_eq!(report.exporters().len(), 1);
    assert_eq!(exports.recv_timeout(WAIT), Ok(1));
}

#[test]
fn retryable_then_success_pushes_again_within_the_interval() {
    let retry = ExportError::Retryable {
        after: Some(Duration::from_millis(1)),
    };
    let (probe, exports, _gone) = Probe::new(vec![Err(retry)]);
    let telemetry = build(&probe, Duration::from_millis(200)).unwrap();
    assert_eq!(exports.recv_timeout(WAIT), Ok(1));
    assert_eq!(exports.recv_timeout(WAIT), Ok(2));
    // Without a loss: the failure was retried, not dropped.
    assert_eq!(telemetry.diagnostics().total(), 0);
    drop(telemetry);
}

#[test]
fn a_permanent_failure_is_counted_and_the_reader_continues() {
    let (probe, exports, _gone) = Probe::new(vec![Err(ExportError::Permanent)]);
    let telemetry = build(&probe, INTERVAL).unwrap();
    assert_eq!(exports.recv_timeout(WAIT), Ok(1));
    assert_eq!(exports.recv_timeout(WAIT), Ok(2));
    assert!(telemetry.diagnostics().total() >= 1);
    drop(telemetry);
}

#[test]
fn dropping_the_handle_ends_the_reader_and_releases_the_exporter() {
    let (probe, exports, gone) = Probe::new(Vec::new());
    let telemetry = build(&probe, INTERVAL).unwrap();
    assert_eq!(exports.recv_timeout(WAIT), Ok(1));
    drop(probe);
    drop(telemetry);
    assert_eq!(gone.recv_timeout(WAIT), Ok(()));
}

#[test]
fn shutdown_stops_the_reader_and_is_idempotent() {
    let (probe, _exports, _gone) = Probe::new(Vec::new());
    let telemetry = build(&probe, INTERVAL).unwrap();
    let first = telemetry.shutdown(Duration::from_secs(1));
    assert_eq!(telemetry.shutdown(Duration::from_secs(1)), first);
}

#[test]
fn a_zero_interval_is_a_config_error() {
    let (probe, _exports, _gone) = Probe::new(Vec::new());
    assert!(matches!(
        build(&probe, Duration::ZERO),
        Err(TelemetryError::Config)
    ));
}

#[test]
fn a_reader_without_a_metric_exporter_starts_nothing() {
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(0)))
        .metrics_pull(true)
        .periodic_reader(INTERVAL)
        .build();
    assert!(telemetry.is_ok());
}
