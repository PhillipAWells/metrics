//! Runs the exporter contract suite against the shipped exporters and against broken ones.

#![cfg(feature = "testing")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::testing::{
    ExporterHarness, ExporterUnderTest, FixedIds, exporter_case_names, run_exporter_contract,
};
use pawells_metrics::{
    ExportError, IdGenerator, InMemoryMetricExporter, MetricExporter, MetricSnapshot, NullExporter,
};

struct Memory;

impl ExporterHarness for Memory {
    fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
        let exporter = Arc::new(InMemoryMetricExporter::new());
        let reader = Arc::clone(&exporter);
        let script = Arc::clone(&exporter);
        ExporterUnderTest::new(exporter)
            .with_received(move || reader.snapshots())
            .with_scripted_failures(move |error| script.fail_with(error))
    }
}

struct Null;

impl ExporterHarness for Null {
    fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
        ExporterUnderTest::new(Arc::new(NullExporter)).accepts_after_shutdown()
    }
}

/// Which contract rule the broken exporter violates.
#[derive(Clone, Copy)]
enum Fault {
    /// `shutdown` fails the second time.
    ShutdownNotIdempotent,
    /// `export` succeeds after `shutdown`.
    AcceptsAfterShutdown,
    /// An empty name.
    EmptyName,
    /// `force_flush` fails once something was exported.
    FlushFailsAfterExport,
    /// Stores nothing it is given, so read-back finds no data.
    Forgets,
    /// Panics in `export`.
    Panics,
}

struct Broken {
    fault: Fault,
    state: Mutex<(bool, bool)>,
    seen: Mutex<Vec<MetricSnapshot>>,
}

impl Broken {
    fn new(fault: Fault) -> Self {
        Self {
            fault,
            state: Mutex::new((false, false)),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl MetricExporter for Broken {
    fn export(&self, snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        if matches!(self.fault, Fault::Panics) {
            panic!("broken exporter");
        }
        let mut state = self.state.lock().unwrap();
        if state.1 && !matches!(self.fault, Fault::AcceptsAfterShutdown) {
            return Err(ExportError::Shutdown);
        }
        state.0 = true;
        if !matches!(self.fault, Fault::Forgets) {
            self.seen.lock().unwrap().push(snapshot.clone());
        }
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        if matches!(self.fault, Fault::FlushFailsAfterExport) && self.state.lock().unwrap().0 {
            return Err(ExportError::Permanent);
        }
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        let mut state = self.state.lock().unwrap();
        if matches!(self.fault, Fault::ShutdownNotIdempotent) && state.1 {
            return Err(ExportError::Shutdown);
        }
        state.1 = true;
        Ok(())
    }

    fn name(&self) -> &str {
        if matches!(self.fault, Fault::EmptyName) {
            ""
        } else {
            "broken"
        }
    }
}

struct BrokenHarness(Fault);

impl ExporterHarness for BrokenHarness {
    fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
        let exporter = Arc::new(Broken::new(self.0));
        let reader = Arc::clone(&exporter);
        ExporterUnderTest::new(exporter).with_received(move || reader.seen.lock().unwrap().clone())
    }
}

fn failed(fault: Fault) -> Vec<String> {
    run_exporter_contract(&BrokenHarness(fault))
        .failures()
        .map(|o| o.name.clone())
        .collect()
}

#[test]
fn in_memory_exporter_passes_every_case() {
    let report = run_exporter_contract(&Memory);
    report.assert_success();
    assert_eq!(report.len(), exporter_case_names().len());
}

#[test]
fn null_exporter_passes_every_case() {
    let report = run_exporter_contract(&Null);
    report.assert_success();
    assert_eq!(report.len(), exporter_case_names().len());
}

#[test]
fn an_exporter_without_read_back_reports_skipped_not_passed() {
    let report = run_exporter_contract(&Null);
    let expected = [
        "exporter_accepts_a_large_snapshot",
        "exporter_receives_a_registered_and_recorded_instrument",
        "exporter_never_receives_an_undeclared_label",
        "exporter_receives_the_cardinality_overflow_series",
        "exporter_surfaces_a_scripted_failure_class",
        "exporter_failure_is_counted_by_the_pipeline",
    ];
    assert_eq!(report.skipped(), expected);
    let ran: Vec<&str> = report
        .report()
        .outcomes()
        .iter()
        .map(|o| o.name.as_str())
        .collect();
    assert!(expected.iter().all(|case| !ran.contains(case)));
    assert_eq!(
        report.report().passed(),
        exporter_case_names().len() - expected.len()
    );
    // The in-memory exporter reads back and scripts failures, so it skips nothing.
    assert!(run_exporter_contract(&Memory).skipped().is_empty());
}

#[test]
fn case_names_are_unique_and_prefixed() {
    let mut names = exporter_case_names();
    assert!(names.iter().all(|n| n.starts_with("exporter_")));
    let total = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), total);
}

#[test]
fn a_non_idempotent_shutdown_is_reported_by_name() {
    assert_eq!(
        failed(Fault::ShutdownNotIdempotent),
        ["exporter_shutdown_is_idempotent"]
    );
}

#[test]
fn accepting_after_shutdown_is_reported_by_name() {
    assert_eq!(
        failed(Fault::AcceptsAfterShutdown),
        ["exporter_rejects_export_after_shutdown"]
    );
}

#[test]
fn an_empty_name_is_reported_by_name() {
    assert_eq!(failed(Fault::EmptyName), ["exporter_name_is_non_empty"]);
}

#[test]
fn a_flush_that_fails_after_an_export_is_reported() {
    let names = failed(Fault::FlushFailsAfterExport);
    assert!(names.contains(&"exporter_force_flush_succeeds_after_an_export".to_owned()));
}

#[test]
fn an_exporter_that_forgets_data_is_reported() {
    let names = failed(Fault::Forgets);
    assert!(names.contains(&"exporter_receives_a_registered_and_recorded_instrument".to_owned()));
}

#[test]
fn a_panicking_exporter_fails_cases_without_panicking_the_suite() {
    let report = run_exporter_contract(&BrokenHarness(Fault::Panics));
    assert!(!report.is_success());
    assert!(
        report
            .failures()
            .any(|o| o.name == "exporter_accepts_an_empty_snapshot")
    );
}

#[test]
fn a_broken_report_names_the_failing_case() {
    let report = run_exporter_contract(&BrokenHarness(Fault::EmptyName));
    assert!(
        report
            .to_string()
            .contains("FAIL exporter_name_is_non_empty")
    );
}

#[test]
fn fixed_ids_repeat_for_a_seed_and_differ_between_seeds() {
    let (a, b, c) = (FixedIds::new(1), FixedIds::new(1), FixedIds::new(2));
    for _ in 0..8 {
        assert_eq!(a.new_trace_id(), b.new_trace_id());
        assert_eq!(a.new_span_id(), b.new_span_id());
    }
    assert_ne!(FixedIds::new(1).new_trace_id(), c.new_trace_id());
    assert_eq!(FixedIds::new(0).new_trace_id().to_string().len(), 32);
    assert_eq!(format!("{a:?}"), "FixedIds { .. }");
}

#[test]
fn public_types_are_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FixedIds>();
}
