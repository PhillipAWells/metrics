//! `shutdown` racing an in-flight export of both OTLP exporters.
//!
//! The transport blocks inside `send` until the test releases it, so `shutdown` runs while the
//! export is in flight. The exporters hold no lock across `send`, so `shutdown` returns at once,
//! the in-flight export completes normally and later exports return `Shutdown`. The channel
//! waits are hang guards (5 s) and never elapse in a passing run; nothing sleeps.
#![cfg(all(feature = "otlp", feature = "testing"))]

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pawells_metrics::{
    Attributes, Descriptor, Endpoint, EndpointOptions, ExportError, Family, InstrumentKind,
    MetricExporter, MetricSnapshot, NumberValue, OtlpMetricExporter, OtlpTraceExporter, Resource,
    SpanContext, SpanData, SpanExporter, SpanId, SpanKind, SumPoint, TraceId, Transport,
    TransportError, TransportRequest, TransportResponse,
};

/// The hang guard of every cross-thread wait.
const WAIT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(1);

/// A transport whose `send` reports that it was entered and then blocks until released.
struct BlockingTransport {
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl Transport for BlockingTransport {
    fn send(&self, _request: &TransportRequest) -> Result<TransportResponse, TransportError> {
        if let Ok(entered) = self.entered.lock() {
            let _ = entered.send(());
        }
        let released = self
            .release
            .lock()
            .map(|release| release.recv_timeout(WAIT).is_ok())
            .unwrap_or(false);
        if released {
            Ok(TransportResponse::new(200))
        } else {
            Err(TransportError::Timeout)
        }
    }
}

/// The transport plus the test's ends of its two channels.
fn blocking() -> (Arc<BlockingTransport>, Receiver<()>, Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let transport = Arc::new(BlockingTransport {
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    (transport, entered_rx, release_tx)
}

fn endpoint() -> Endpoint {
    Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap()
}

fn span() -> SpanData {
    let cx = SpanContext::new(
        TraceId::from_bytes([1; 16]).unwrap(),
        SpanId::from_bytes([1; 8]).unwrap(),
        true,
    );
    SpanData::new(
        "scope",
        cx,
        "work",
        SpanKind::Internal,
        10,
        20,
        Resource::builder("svc").build().unwrap(),
    )
}

fn snapshot() -> MetricSnapshot {
    let descriptor = Descriptor::builder("jobs", InstrumentKind::Counter)
        .build()
        .unwrap();
    let points =
        vec![SumPoint::new(Attributes::default(), 10, 20, true, NumberValue::Int(1)).into()];
    MetricSnapshot::new(
        Resource::builder("svc").build().unwrap(),
        vec![Family::new("scope", descriptor, points)],
    )
}

#[test]
fn trace_shutdown_during_an_in_flight_export_neither_hangs_nor_panics() {
    let (transport, entered, release) = blocking();
    let exporter = Arc::new(
        OtlpTraceExporter::builder(endpoint(), transport)
            .build()
            .unwrap(),
    );
    let worker = {
        let exporter = Arc::clone(&exporter);
        thread::spawn(move || exporter.export(&[span()]))
    };
    entered.recv_timeout(WAIT).expect("export reached send");
    // The export is inside `send`; shutdown must return without waiting for it.
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.export(&[span()]), Err(ExportError::Shutdown));
    release.send(()).unwrap();
    let in_flight = worker.join().expect("export thread did not panic");
    assert_eq!(in_flight, Ok(()));
    assert_eq!(exporter.stats().sent(), 1);
    assert_eq!(exporter.force_flush(TIMEOUT), Err(ExportError::Shutdown));
}

#[test]
fn metric_shutdown_during_an_in_flight_export_neither_hangs_nor_panics() {
    let (transport, entered, release) = blocking();
    let exporter = Arc::new(
        OtlpMetricExporter::builder(endpoint(), transport)
            .build()
            .unwrap(),
    );
    let worker = {
        let exporter = Arc::clone(&exporter);
        thread::spawn(move || exporter.export(&snapshot()))
    };
    entered.recv_timeout(WAIT).expect("export reached send");
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.export(&snapshot()), Err(ExportError::Shutdown));
    release.send(()).unwrap();
    let in_flight = worker.join().expect("export thread did not panic");
    assert_eq!(in_flight, Ok(()));
    assert_eq!(exporter.stats().sent(), 1);
}
