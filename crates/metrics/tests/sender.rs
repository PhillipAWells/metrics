//! Tests for `TelemetryBuilder::span_sender`: the sender lane, its thread and the lifecycle.
#![cfg(all(feature = "http", feature = "testing"))]

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_metrics::testing::{live_sender_threads, wait_for_sender_threads};
use pawells_metrics::{
    Endpoint, EndpointOptions, EntropyIds, ExportError, OtlpTraceExporter, QueueConfig, Reason,
    RecordingTransport, Resource, SenderConfig, Signal, SpanData, SpanExporter, Telemetry,
    TelemetryError, Transport, TransportError, TransportRequest, TransportResponse,
};

const WAIT: Duration = Duration::from_secs(5);
const SEC: Duration = Duration::from_secs(1);
/// The tests count the live span sender threads of the whole process, so they run one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct ProbeState {
    spans: Vec<String>,
    threads: Vec<Option<String>>,
    entered: usize,
    blocked: bool,
}

/// A span exporter that records spans and the thread that exported them, and can block.
#[derive(Default)]
struct Probe {
    state: Mutex<ProbeState>,
    changed: Condvar,
}

impl Probe {
    fn blocking() -> Arc<Self> {
        let probe = Self::default();
        probe.state().blocked = true;
        Arc::new(probe)
    }

    fn state(&self) -> MutexGuard<'_, ProbeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release(&self) {
        self.state().blocked = false;
        self.changed.notify_all();
    }

    fn wait_until(&self, what: &str, done: impl Fn(&ProbeState) -> bool) {
        let mut state = self.state();
        let deadline = Instant::now() + WAIT;
        while !done(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn exported(&self) -> usize {
        self.state().spans.len()
    }
}

impl SpanExporter for Probe {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        let mut state = self.state();
        state.entered += 1;
        self.changed.notify_all();
        while state.blocked {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state
            .spans
            .extend(spans.iter().map(|s| s.name().to_owned()));
        state
            .threads
            .push(thread::current().name().map(str::to_owned));
        self.changed.notify_all();
        Ok(())
    }

    fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }
}

fn builder() -> pawells_metrics::TelemetryBuilder {
    Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(1_000)))
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(3))))
}

/// A lane that never sends by age on the frozen clock: only a full batch or a flush exports.
fn config(max_batch: usize, capacity: usize) -> SenderConfig {
    SenderConfig::default().with_queue(
        QueueConfig::default()
            .with_capacity(capacity)
            .with_max_batch(max_batch)
            .with_interval(Duration::from_secs(3600)),
    )
}

/// Waits (on a condvar, with the `WAIT` deadline) for the live `pawells-metrics-traces` thread
/// count to reach `expected`. The count is kept by the crate's sender-thread machinery, so the
/// assertion holds on every platform.
fn wait_for_threads(expected: usize) {
    assert!(
        wait_for_sender_threads("traces", expected, WAIT),
        "sender thread count did not settle at {expected}: {}",
        live_sender_threads("traces")
    );
}

/// A transport that records like `RecordingTransport` and reports each request on a channel.
struct Notifying {
    inner: Arc<RecordingTransport>,
    sent: Mutex<mpsc::Sender<()>>,
}

impl Transport for Notifying {
    fn send(&self, request: &TransportRequest) -> Result<TransportResponse, TransportError> {
        let response = self.inner.send(request);
        if let Ok(sent) = self.sent.lock() {
            let _ = sent.send(());
        }
        response
    }
}

fn end_spans(telemetry: &Telemetry, names: &[&'static str]) {
    let tracer = telemetry.tracer("scope");
    for &name in names {
        tracer.span(name).start().end();
    }
}

#[test]
fn ended_span_is_exported_by_the_thread() {
    let _serial = serial();
    let transport = Arc::new(RecordingTransport::new());
    let (sent_tx, sent_rx) = mpsc::channel();
    let notifying = Arc::new(Notifying {
        inner: transport.clone(),
        sent: Mutex::new(sent_tx),
    });
    let endpoint =
        Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap();
    let otlp = OtlpTraceExporter::builder(endpoint, notifying)
        .build()
        .unwrap();
    let t = builder()
        .span_sender(Arc::new(otlp), config(1, 16))
        .build()
        .unwrap();
    end_spans(&t, &["a"]);
    sent_rx
        .recv_timeout(WAIT)
        .expect("no export request arrived");
    let requests = transport.requests();
    assert_eq!(
        requests.first().map(|r| r.url()),
        Some("https://otel.example.com/v1/traces")
    );
    drop(t);

    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(1, 16))
        .build()
        .unwrap();
    end_spans(&t, &["a"]);
    probe.wait_until("the export", |s| s.spans.len() == 1);
    assert_eq!(
        probe.state().threads,
        [Some("pawells-metrics-traces".to_owned())]
    );
}

#[test]
fn force_flush_drains_the_sender_lane() {
    let _serial = serial();
    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(100, 100))
        .build()
        .unwrap();
    end_spans(&t, &["a", "b"]);
    let report = t.force_flush(SEC);
    assert_eq!(report.exported(), 2);
    assert_eq!(report.timed_out(), 0);
    assert_eq!(probe.state().spans, ["a", "b"]);
    // The caller thread did the export, not the sender thread.
    assert_ne!(
        probe.state().threads[0].as_deref(),
        Some("pawells-metrics-traces")
    );
}

#[test]
fn shutdown_drains_and_joins() {
    let _serial = serial();
    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(100, 100))
        .build()
        .unwrap();
    wait_for_threads(1);
    end_spans(&t, &["a", "b"]);
    let report = t.shutdown(SEC);
    assert_eq!(report.exported(), 2);
    assert_eq!(report.timed_out(), 0);
    assert_eq!(probe.exported(), 2);
    wait_for_threads(0);
}

#[test]
fn shutdown_reports_timed_out_for_a_stuck_exporter() {
    let _serial = serial();
    let probe = Probe::blocking();
    let t = builder()
        .span_sender(probe.clone(), config(1, 16))
        .build()
        .unwrap();
    end_spans(&t, &["a"]);
    probe.wait_until("the export to start", |s| s.entered == 1);
    let started = Instant::now();
    let report = t.shutdown(Duration::from_millis(250));
    let took = started.elapsed();
    assert!(report.timed_out() >= 1);
    assert!(
        took >= Duration::from_millis(200),
        "returned early: {took:?}"
    );
    assert!(took < Duration::from_secs(3), "overran the bound: {took:?}");
    probe.release();
    wait_for_threads(0);
}

#[test]
fn second_shutdown_returns_the_first_report() {
    let _serial = serial();
    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(100, 100))
        .build()
        .unwrap();
    end_spans(&t, &["a"]);
    let first = t.shutdown(SEC);
    assert_eq!(t.clone().shutdown(SEC), first);
    assert_eq!(probe.exported(), 1);
}

#[test]
fn drop_without_shutdown_flushes_within_one_second() {
    let _serial = serial();
    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(100, 100))
        .build()
        .unwrap();
    end_spans(&t, &["a", "b"]);
    let started = Instant::now();
    drop(t);
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(probe.exported(), 2);
    wait_for_threads(0);
}

#[test]
fn thread_count_is_at_most_four() {
    let _serial = serial();
    let with = |n: usize| {
        (0..n).fold(builder(), |b, _| {
            b.span_sender(Arc::new(Probe::default()), config(100, 100))
        })
    };
    let four = with(4).build().unwrap();
    wait_for_threads(4);
    assert_eq!(with(5).build().err(), Some(TelemetryError::LimitExceeded));
    wait_for_threads(4);
    drop(four);
    wait_for_threads(0);
}

#[test]
fn queue_full_is_counted_while_the_exporter_blocks() {
    let _serial = serial();
    let probe = Probe::blocking();
    let t = builder()
        .span_sender(probe.clone(), config(1, 2))
        .build()
        .unwrap();
    end_spans(&t, &["a"]);
    probe.wait_until("the export to start", |s| s.entered == 1);
    // Recording returns at once although the exporter is stuck inside `export`.
    end_spans(&t, &["b", "c", "d", "e", "f"]);
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::QueueFull), 4);
    probe.release();
    let _ = t.shutdown(SEC);
    // Which of the two exports the thread made and which the drain made is a race; the total is not.
    assert_eq!(probe.exported(), 2);
}

#[test]
fn non_sender_lanes_still_flush_synchronously() {
    let _serial = serial();
    let plain = Arc::new(Probe::default());
    let sent = Arc::new(Probe::default());
    let t = builder()
        .span_exporter(plain.clone())
        .span_sender(sent.clone(), config(100, 100))
        .build()
        .unwrap();
    wait_for_threads(1);
    end_spans(&t, &["a", "b"]);
    assert_eq!(plain.exported(), 0);
    let report = t.force_flush(SEC);
    assert_eq!(report.exporters().len(), 2);
    assert_eq!(plain.state().spans, ["a", "b"]);
    assert_eq!(sent.state().spans, ["a", "b"]);
    assert_eq!(
        plain.state().threads[0],
        thread::current().name().map(str::to_owned)
    );
}

#[test]
fn shutdown_with_several_idle_sender_lanes_reports_no_timeout() {
    let _serial = serial();
    let probes: Vec<Arc<Probe>> = (0..4).map(|_| Arc::new(Probe::default())).collect();
    let t = probes
        .iter()
        .fold(builder(), |b, p| b.span_sender(p.clone(), config(100, 100)))
        .build()
        .unwrap();
    wait_for_threads(4);
    end_spans(&t, &["a"]);
    let report = t.shutdown(Duration::from_millis(500));
    assert_eq!(report.exporters().len(), 4);
    assert_eq!(report.timed_out(), 0);
    assert_eq!(report.exported(), 4);
    assert_eq!(
        t.diagnostics().count(Signal::Traces, Reason::ExportFailed),
        0
    );
    assert!(probes.iter().all(|p| p.exported() == 1));
    wait_for_threads(0);
}

#[test]
fn span_after_shutdown_never_blocks() {
    let _serial = serial();
    let probe = Arc::new(Probe::default());
    let t = builder()
        .span_sender(probe.clone(), config(1, 4))
        .build()
        .unwrap();
    let _ = t.shutdown(SEC);
    end_spans(&t, &["late", "later"]);
    assert_eq!(t.diagnostics().count(Signal::Traces, Reason::Rejected), 2);
    assert_eq!(probe.exported(), 0);
}
