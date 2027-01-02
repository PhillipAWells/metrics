//! Tests for the exporter traits, `NullExporter`, the reports and the in-memory exporter.

use std::time::Duration;

use pawells_metrics::{
    ExportError, ExporterReport, FlushReport, MetricExporter, MetricSnapshot, NullExporter,
    Resource, ShutdownReport,
};

fn assert_send_sync<T: Send + Sync>() {}

fn snapshot(service: &str) -> MetricSnapshot {
    let resource = Resource::builder(service).build().unwrap();
    MetricSnapshot::new(resource, Vec::new())
}

const T: Duration = Duration::from_secs(1);

#[test]
fn public_types_are_send_sync() {
    assert_send_sync::<ExportError>();
    assert_send_sync::<NullExporter>();
    assert_send_sync::<ExporterReport>();
    assert_send_sync::<FlushReport>();
    assert_send_sync::<ShutdownReport>();
    let _: &dyn MetricExporter = &NullExporter;
}

#[test]
fn null_exporter_accepts_everything_and_is_idempotent() {
    let e = NullExporter;
    assert_eq!(e.export(&snapshot("a")), Ok(()));
    assert_eq!(e.force_flush(T), Ok(()));
    assert_eq!(e.shutdown(T), Ok(()));
    assert_eq!(e.shutdown(T), Ok(()));
    assert_eq!(e.name(), "null");
}

#[test]
fn default_name() {
    struct Bare;
    impl MetricExporter for Bare {
        fn export(&self, _: &MetricSnapshot) -> Result<(), ExportError> {
            Ok(())
        }
        fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
        fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
    }
    assert_eq!(Bare.name(), "exporter");
}

#[test]
fn export_error_classification_and_text_are_value_free() {
    assert!(ExportError::Retryable { after: None }.is_retryable());
    assert!(ExportError::Timeout.is_retryable());
    assert!(!ExportError::Permanent.is_retryable());
    assert!(!ExportError::Shutdown.is_retryable());
    for e in [
        ExportError::Retryable {
            after: Some(Duration::from_millis(4242)),
        },
        ExportError::Permanent,
        ExportError::Timeout,
        ExportError::Shutdown,
    ] {
        assert!(!e.to_string().contains("4242"));
        assert!(!e.to_string().is_empty());
    }
}

#[test]
fn reports_sum_and_debug_prints_counts_only() {
    let secret = "SENTINEL-exporter-name-7f3a";
    let report = FlushReport::new(vec![
        ExporterReport::new(secret, 2, 1, 0),
        ExporterReport::new("b", u64::MAX, 4, 1),
    ]);
    assert_eq!(report.exporters().len(), 2);
    assert_eq!(report.exported(), u64::MAX);
    assert_eq!(report.dropped(), 5);
    assert_eq!(report.timed_out(), 1);
    assert!(!format!("{report:?}").contains(secret));
    assert!(!format!("{:?}", report.exporters()).contains(secret));
    let shutdown = ShutdownReport::new(vec![ExporterReport::new("x", 1, 2, 3)]);
    assert_eq!(
        (
            shutdown.exported(),
            shutdown.dropped(),
            shutdown.timed_out()
        ),
        (1, 2, 3)
    );
    assert_eq!(FlushReport::default().exporters().len(), 0);
}

#[cfg(feature = "testing")]
mod memory {
    use super::*;
    use pawells_metrics::InMemoryMetricExporter;
    use std::sync::Arc;

    fn names(e: &InMemoryMetricExporter) -> Vec<String> {
        e.snapshots()
            .iter()
            .map(|s| s.resource().service_name().to_owned())
            .collect()
    }

    #[test]
    fn send_sync_and_name() {
        assert_send_sync::<InMemoryMetricExporter>();
        assert_eq!(InMemoryMetricExporter::new().name(), "in_memory");
        assert_eq!(InMemoryMetricExporter::DEFAULT_CAPACITY, 1024);
    }

    #[test]
    fn stores_in_order_and_clones() {
        let e = InMemoryMetricExporter::new();
        e.export(&snapshot("a")).unwrap();
        e.export(&snapshot("b")).unwrap();
        assert_eq!(names(&e), ["a", "b"]);
        assert_eq!(names(&e), ["a", "b"]);
        assert_eq!(e.exported_count(), 2);
        assert_eq!(e.take_snapshots().len(), 2);
        assert!(e.snapshots().is_empty());
    }

    #[test]
    fn oldest_is_dropped_and_counted() {
        let e = InMemoryMetricExporter::with_capacity(2);
        for s in ["a", "b", "c", "d"] {
            e.export(&snapshot(s)).unwrap();
        }
        assert_eq!(names(&e), ["c", "d"]);
        assert_eq!(e.dropped_count(), 2);
        let zero = InMemoryMetricExporter::with_capacity(0);
        zero.export(&snapshot("a")).unwrap();
        zero.export(&snapshot("b")).unwrap();
        assert_eq!(names(&zero), ["b"]);
    }

    #[test]
    fn scripted_failures_are_consumed_in_order() {
        let e = InMemoryMetricExporter::new();
        e.fail_with(ExportError::Permanent);
        e.fail_with(ExportError::Timeout);
        assert_eq!(e.export(&snapshot("a")), Err(ExportError::Permanent));
        assert_eq!(e.export(&snapshot("a")), Err(ExportError::Timeout));
        assert_eq!(e.export(&snapshot("kept")), Ok(()));
        assert_eq!(names(&e), ["kept"]);
        assert_eq!(e.dropped_count(), 2);
    }

    #[test]
    fn shutdown_is_idempotent_and_rejects_later_calls() {
        let e = InMemoryMetricExporter::new();
        assert_eq!(e.force_flush(T), Ok(()));
        assert_eq!(e.shutdown(T), Ok(()));
        assert_eq!(e.shutdown(T), Ok(()));
        assert!(e.is_shut_down());
        assert_eq!(e.export(&snapshot("a")), Err(ExportError::Shutdown));
        assert_eq!(e.force_flush(T), Err(ExportError::Shutdown));
    }

    #[test]
    fn concurrent_exports_are_all_counted() {
        let e = Arc::new(InMemoryMetricExporter::with_capacity(10));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let e = Arc::clone(&e);
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        e.export(&snapshot("x")).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(e.exported_count(), 400);
        assert_eq!(e.dropped_count(), 390);
        assert_eq!(e.snapshots().len(), 10);
    }

    #[test]
    fn debug_prints_counts_only() {
        let e = InMemoryMetricExporter::with_capacity(3);
        e.export(&snapshot("SENTINEL-service-91c2")).unwrap();
        let text = format!("{e:?}");
        assert!(text.contains("retained: 1"));
        assert!(!text.contains("SENTINEL"));
    }
}
