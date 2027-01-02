//! Runs the span exporter contract suite against the shipped span exporters and against broken ones.

#![cfg(feature = "testing")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::testing::{
    SpanExporterHarness, SpanExporterUnderTest, run_span_exporter_contract,
    span_exporter_case_names,
};
use pawells_metrics::{
    ExportError, ExporterStats, InMemorySpanExporter, NullSpanExporter, SpanData, SpanExporter,
};

const T: Duration = Duration::from_secs(1);

struct Memory;

impl SpanExporterHarness for Memory {
    fn create(&self, _clock: Arc<ManualClock>) -> SpanExporterUnderTest {
        let exporter = Arc::new(InMemorySpanExporter::new());
        let reader = Arc::clone(&exporter);
        let script = Arc::clone(&exporter);
        SpanExporterUnderTest::new(exporter)
            .with_received(move || reader.spans())
            .with_scripted_failures(move |error| script.fail_with(error))
    }
}

struct Null;

impl SpanExporterHarness for Null {
    fn create(&self, _clock: Arc<ManualClock>) -> SpanExporterUnderTest {
        SpanExporterUnderTest::new(Arc::new(NullSpanExporter)).accepts_after_shutdown()
    }
}

/// Which contract rule the broken exporter violates.
#[derive(Clone, Copy)]
enum Fault {
    /// `shutdown` fails the second time.
    ShutdownNotIdempotent,
    /// `export` succeeds after `shutdown`.
    AcceptsAfterShutdown,
    /// `force_flush` fails once a span was exported.
    FlushFailsAfterExport,
    /// Stores nothing it is given, so read-back finds no data.
    Forgets,
    /// Panics in `export`.
    Panics,
}

struct Broken {
    fault: Fault,
    shut_down: Mutex<bool>,
    exported: Mutex<bool>,
    seen: Mutex<Vec<SpanData>>,
}

impl Broken {
    fn new(fault: Fault) -> Self {
        Self {
            fault,
            shut_down: Mutex::new(false),
            exported: Mutex::new(false),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl SpanExporter for Broken {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        if matches!(self.fault, Fault::Panics) {
            panic!("broken exporter");
        }
        if *self.shut_down.lock().unwrap() && !matches!(self.fault, Fault::AcceptsAfterShutdown) {
            return Err(ExportError::Shutdown);
        }
        if !matches!(self.fault, Fault::Forgets) {
            self.seen.lock().unwrap().extend_from_slice(spans);
        }
        *self.exported.lock().unwrap() = true;
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        if matches!(self.fault, Fault::FlushFailsAfterExport) && *self.exported.lock().unwrap() {
            return Err(ExportError::Permanent);
        }
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        let mut shut_down = self.shut_down.lock().unwrap();
        if matches!(self.fault, Fault::ShutdownNotIdempotent) && *shut_down {
            return Err(ExportError::Permanent);
        }
        *shut_down = true;
        Ok(())
    }
}

struct BrokenHarness(Fault);

impl SpanExporterHarness for BrokenHarness {
    fn create(&self, _clock: Arc<ManualClock>) -> SpanExporterUnderTest {
        let exporter = Arc::new(Broken::new(self.0));
        let reader = Arc::clone(&exporter);
        SpanExporterUnderTest::new(exporter)
            .with_received(move || reader.seen.lock().unwrap().clone())
    }
}

#[test]
fn in_memory_span_exporter_passes_the_suite() {
    let report = run_span_exporter_contract(&Memory);
    report.assert_success();
    assert_eq!(report.len(), span_exporter_case_names().len());
}

#[test]
fn null_exporter_passes_the_applicable_cases() {
    let report = run_span_exporter_contract(&Null);
    report.assert_success();
    // Without read-back or scripted failures those cases are skipped, never passed.
    for case in [
        "export_then_read",
        "limits_counts_visible",
        "error_classification",
        "unsampled_never_exported",
        "concurrent_export_is_lossless",
    ] {
        assert!(report.skipped().contains(&case), "{case} was not skipped");
        assert!(report.report().outcomes().iter().all(|o| o.name != case));
    }
    assert_eq!(report.len(), span_exporter_case_names().len());
    assert!(report.to_string().contains("SKIP export_then_read"));
    let rejection = report
        .report()
        .outcomes()
        .iter()
        .find(|o| o.name == "export_after_shutdown_is_shutdown_error")
        .expect("the case is run");
    assert!(rejection.passed());
}

#[test]
fn broken_exporter_fails_and_the_report_names_the_case() {
    let cases = [
        (Fault::ShutdownNotIdempotent, "shutdown_is_idempotent"),
        (
            Fault::AcceptsAfterShutdown,
            "export_after_shutdown_is_shutdown_error",
        ),
        (Fault::FlushFailsAfterExport, "flush_is_idempotent"),
        (Fault::Forgets, "export_then_read"),
        (Fault::Panics, "export_then_read"),
    ];
    for (fault, expected) in cases {
        let report = run_span_exporter_contract(&BrokenHarness(fault));
        assert!(!report.is_success(), "a broken exporter passed the suite");
        assert!(
            report.failures().any(|o| o.name == expected),
            "the report does not name {expected}"
        );
    }
}

#[test]
fn in_memory_exporter_stats_match_what_it_accepted() {
    let exporter = InMemorySpanExporter::new();
    assert_eq!(exporter.stats(), ExporterStats::default());
    assert!(exporter.export(&[]).is_ok());
    assert!(exporter.force_flush(T).is_ok());
    assert_eq!(exporter.stats().sent(), 0);
}
