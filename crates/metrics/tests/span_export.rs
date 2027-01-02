//! Tests for `SpanExporter`, `NullSpanExporter` and `InMemorySpanExporter` (M2-4a).

use std::time::Duration;

use pawells_metrics::{
    ExportError, ExporterStats, NullSpanExporter, Resource, SpanContext, SpanData, SpanExporter,
    SpanId, SpanKind, TraceId,
};

const T: Duration = Duration::from_secs(1);

fn span(n: u8) -> SpanData {
    let cx = SpanContext::new(
        TraceId::from_bytes([n; 16]).unwrap(),
        SpanId::from_bytes([n; 8]).unwrap(),
        true,
    );
    SpanData::new(
        "scope",
        cx,
        format!("span{n}"),
        SpanKind::Internal,
        1,
        2,
        Resource::builder("svc").build().unwrap(),
    )
}

#[test]
fn null_exporter_accepts_and_discards() {
    let e = NullSpanExporter;
    assert_eq!(e.export(&[span(1), span(2)]), Ok(()));
    assert_eq!(e.force_flush(T), Ok(()));
    assert_eq!(e.shutdown(T), Ok(()));
    assert_eq!(e.shutdown(T), Ok(()));
    assert_eq!(e.name(), "null_span");
    assert_eq!(e.stats(), ExporterStats::default());
}

#[test]
fn stats_default_is_zero() {
    struct Bare;
    impl SpanExporter for Bare {
        fn export(&self, _: &[SpanData]) -> Result<(), ExportError> {
            Ok(())
        }
        fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
        fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
    }
    let stats = Bare.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (0, 0, 0));
    assert_eq!(Bare.name(), "span_exporter");
}

#[test]
fn exporters_are_send_sync_and_dyn_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<NullSpanExporter>();
    assert_send_sync::<ExporterStats>();
    let _: &dyn SpanExporter = &NullSpanExporter;
    let boxed: Box<dyn SpanExporter> = Box::new(NullSpanExporter);
    assert_eq!(boxed.name(), "null_span");
}

#[cfg(feature = "testing")]
mod in_memory {
    use super::*;
    use pawells_metrics::InMemorySpanExporter;

    #[test]
    fn exporters_are_send_sync_and_dyn_safe() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InMemorySpanExporter>();
        let _: &dyn SpanExporter = &InMemorySpanExporter::new();
    }

    #[test]
    fn in_memory_keeps_spans_in_order() {
        let e = InMemorySpanExporter::new();
        e.export(&[span(1), span(2)]).unwrap();
        e.export(&[span(3)]).unwrap();
        let names: Vec<String> = e.spans().iter().map(|s| s.name().to_owned()).collect();
        assert_eq!(names, ["span1", "span2", "span3"]);
        assert_eq!(e.spans().len(), 3);
        assert_eq!(e.take_spans().len(), 3);
        assert!(e.spans().is_empty());
        assert_eq!(e.exported_count(), 3);
        assert_eq!(e.stats().sent(), 3);
    }

    #[test]
    fn in_memory_evicts_the_oldest_and_counts() {
        let e = InMemorySpanExporter::with_capacity(2);
        e.export(&[span(1), span(2), span(3)]).unwrap();
        let names: Vec<String> = e.spans().iter().map(|s| s.name().to_owned()).collect();
        assert_eq!(names, ["span2", "span3"]);
        assert_eq!(e.dropped_count(), 1);
        assert_eq!(e.stats().rejected(), 1);
        assert_eq!(InMemorySpanExporter::DEFAULT_CAPACITY, 1024);
    }

    #[test]
    fn scripted_failure_is_returned_once_and_stores_nothing() {
        let e = InMemorySpanExporter::new();
        e.fail_with(ExportError::Permanent);
        assert_eq!(e.export(&[span(1)]), Err(ExportError::Permanent));
        assert!(e.spans().is_empty());
        assert_eq!(e.stats().failed(), 1);
        assert_eq!(e.export(&[span(2)]), Ok(()));
        assert_eq!(e.spans().len(), 1);
    }

    #[test]
    fn shutdown_is_idempotent_and_later_export_is_shutdown_error() {
        let e = InMemorySpanExporter::new();
        assert_eq!(e.shutdown(T), Ok(()));
        assert_eq!(e.shutdown(T), Ok(()));
        assert!(e.is_shut_down());
        assert_eq!(e.export(&[span(1)]), Err(ExportError::Shutdown));
        assert_eq!(e.force_flush(T), Err(ExportError::Shutdown));
    }

    #[test]
    fn does_not_redact() {
        let e = InMemorySpanExporter::new();
        e.export(&[span(1)]).unwrap();
        assert_eq!(e.spans()[0], span(1));
    }

    #[test]
    fn debug_prints_counts_only() {
        let e = InMemorySpanExporter::new();
        e.export(&[span(7)]).unwrap();
        let text = format!("{e:?}");
        assert!(text.contains("retained: 1"), "{text}");
        assert!(!text.contains("span7"), "{text}");
        assert!(!text.contains("svc"), "{text}");
    }
}
