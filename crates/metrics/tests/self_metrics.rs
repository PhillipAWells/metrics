//! Tests for the export self-metrics of a telemetry with a span exporter:
//! `pawells.telemetry.exports`, `pawells.telemetry.export.duration` and `pawells.telemetry.queue.size`.
#![cfg(all(feature = "prometheus", feature = "testing"))]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_metrics::prometheus::scrape;
use pawells_metrics::{
    EntropyIds, ExportError, ExporterStats, NullExporter, QueueConfig, Resource, SpanData,
    SpanExporter, Telemetry, TelemetryBuilder, TelemetryError,
};

const TIMEOUT: Duration = Duration::from_secs(5);

/// What the scripted exporter does with one `export` call, after taking `cost` of clock time.
struct Step {
    result: Result<(), ExportError>,
    cost: Duration,
    panics: bool,
    /// Spans the exporter reports refused in its stats although `export` returns `Ok`.
    refuses: u64,
}

/// A span exporter that plays a script on the injected clock; once the script is empty it
/// succeeds at no cost.
struct Scripted {
    clock: Arc<ManualClock>,
    script: Mutex<VecDeque<Step>>,
    refused: AtomicU64,
}

impl Scripted {
    fn new(clock: &Arc<ManualClock>, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            clock: Arc::clone(clock),
            script: Mutex::new(steps.into()),
            refused: AtomicU64::new(0),
        })
    }

    fn script(&self) -> MutexGuard<'_, VecDeque<Step>> {
        self.script.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SpanExporter for Scripted {
    fn export(&self, _spans: &[SpanData]) -> Result<(), ExportError> {
        let step = self.script().pop_front();
        match step {
            Some(step) => {
                self.clock.advance(step.cost);
                assert!(!step.panics, "scripted exporter panic");
                self.refused.fetch_add(step.refuses, Ordering::SeqCst);
                step.result
            }
            None => Ok(()),
        }
    }

    fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    /// Carries the sentinel text, which must never reach a series.
    fn name(&self) -> &str {
        "sentinel-secret-value https://sentinel-host.example.com"
    }

    fn stats(&self) -> ExporterStats {
        ExporterStats::new(0, self.refused.load(Ordering::SeqCst), 0)
    }
}

fn step(result: Result<(), ExportError>) -> Step {
    Step {
        result,
        cost: Duration::ZERO,
        panics: false,
        refuses: 0,
    }
}

fn resource() -> Resource {
    Resource::builder("svc").build().unwrap()
}

fn builder(clock: &Arc<ManualClock>) -> TelemetryBuilder {
    Telemetry::builder(resource())
        .clock(Arc::clone(clock) as Arc<dyn pawells_core::clock::Clock + Send + Sync>)
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(5))))
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(1_000))
}

fn with_exporter(clock: &Arc<ManualClock>, exporter: Arc<dyn SpanExporter>) -> Telemetry {
    builder(clock).span_exporter(exporter).build().unwrap()
}

fn end_spans(telemetry: &Telemetry, count: usize) {
    let tracer = telemetry.tracer("scope");
    for _ in 0..count {
        tracer.span("work").start().end();
    }
}

fn body(telemetry: &Telemetry) -> String {
    scrape(telemetry, None).into_body()
}

/// The sample lines of the exposition body that start with `prefix`.
fn lines(body: &str, prefix: &str) -> Vec<String> {
    body.lines()
        .filter(|line| line.starts_with(prefix))
        .map(str::to_owned)
        .collect()
}

/// The value of the sample `line_start` (name and labels) in `body`.
fn sample(body: &str, line_start: &str) -> Option<String> {
    body.lines()
        .find_map(|line| line.strip_prefix(line_start))
        .map(|rest| rest.trim().to_owned())
}

const OK: &str = "pawells_telemetry_exports_total{outcome=\"ok\",signal=\"traces\"} ";
const RETRIED: &str = "pawells_telemetry_exports_total{outcome=\"retried\",signal=\"traces\"} ";
const REJECTED: &str = "pawells_telemetry_exports_total{outcome=\"rejected\",signal=\"traces\"} ";
const DROPPED: &str = "pawells_telemetry_exports_total{outcome=\"dropped\",signal=\"traces\"} ";

#[test]
fn exports_counter_counts_ok_and_rejected() {
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![step(Ok(())), step(Err(ExportError::Permanent))],
    );
    let telemetry = builder(&clock)
        .span_exporter(exporter)
        .span_queue(QueueConfig::default().with_max_batch(2))
        .build()
        .unwrap();
    end_spans(&telemetry, 4);
    let _ = telemetry.force_flush(TIMEOUT);

    let text = body(&telemetry);
    assert_eq!(sample(&text, OK).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, REJECTED).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, RETRIED), None);
    assert_eq!(sample(&text, DROPPED), None);
}

#[test]
fn duration_histogram_uses_the_injected_clock() {
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![Step {
            result: Ok(()),
            cost: Duration::from_millis(250),
            panics: false,
            refuses: 0,
        }],
    );
    let telemetry = with_exporter(&clock, exporter);
    end_spans(&telemetry, 1);
    let _ = telemetry.force_flush(TIMEOUT);

    let text = body(&telemetry);
    let series = "pawells_telemetry_export_duration_seconds";
    assert_eq!(
        sample(&text, &format!("{series}_count{{signal=\"traces\"}} ")).as_deref(),
        Some("1"),
        "{text}"
    );
    assert_eq!(
        sample(&text, &format!("{series}_sum{{signal=\"traces\"}} ")).as_deref(),
        Some("0.25"),
        "{text}"
    );
    assert_eq!(
        sample(
            &text,
            &format!("{series}_bucket{{signal=\"traces\",le=\"0.25\"}} ")
        )
        .as_deref(),
        Some("1"),
        "{text}"
    );
    assert_eq!(
        sample(
            &text,
            &format!("{series}_bucket{{signal=\"traces\",le=\"0.1\"}} ")
        )
        .as_deref(),
        Some("0"),
        "{text}"
    );
}

#[test]
fn queue_size_gauge_follows_the_lane() {
    let clock = clock();
    let telemetry = builder(&clock)
        .span_exporter(Scripted::new(&clock, Vec::new()))
        .span_exporter(Scripted::new(&clock, Vec::new()))
        .build()
        .unwrap();
    let gauge = "pawells_telemetry_queue_size{signal=\"traces\"} ";
    assert_eq!(sample(&body(&telemetry), gauge).as_deref(), Some("0"));
    end_spans(&telemetry, 3);
    // Every ended span is offered to both lanes.
    assert_eq!(sample(&body(&telemetry), gauge).as_deref(), Some("6"));
    let _ = telemetry.force_flush(TIMEOUT);
    assert_eq!(sample(&body(&telemetry), gauge).as_deref(), Some("0"));
}

#[cfg(feature = "http")]
#[test]
fn queue_size_gauge_follows_the_sender_lane() {
    use pawells_metrics::SenderConfig;

    let clock = clock();
    let config = SenderConfig::default().with_queue(
        QueueConfig::default()
            .with_capacity(16)
            .with_max_batch(16)
            .with_interval(Duration::from_secs(3600)),
    );
    let telemetry = builder(&clock)
        .span_sender(Scripted::new(&clock, Vec::new()), config)
        .build()
        .unwrap();
    let gauge = "pawells_telemetry_queue_size{signal=\"traces\"} ";
    end_spans(&telemetry, 2);
    assert_eq!(sample(&body(&telemetry), gauge).as_deref(), Some("2"));
    let _ = telemetry.force_flush(TIMEOUT);
    let text = body(&telemetry);
    assert_eq!(sample(&text, gauge).as_deref(), Some("0"), "{text}");
    assert_eq!(sample(&text, OK).as_deref(), Some("2"), "{text}");
}

#[test]
fn reserved_names_conflict() {
    let clock = clock();
    let telemetry = with_exporter(&clock, Scripted::new(&clock, Vec::new()));
    let meter = telemetry.meter("user");
    assert_eq!(
        meter
            .counter::<u64>("pawells.telemetry.exports")
            .build()
            .err(),
        Some(TelemetryError::ConflictingDescriptor)
    );
    assert_eq!(
        meter
            .gauge("pawells.telemetry.export.duration")
            .build()
            .err(),
        Some(TelemetryError::ConflictingDescriptor)
    );
    assert_eq!(
        meter.gauge("pawells.telemetry.queue.size").build().err(),
        Some(TelemetryError::ConflictingDescriptor)
    );
    // The M1 self-metrics stay reserved too.
    assert_eq!(
        meter
            .counter::<u64>("pawells.telemetry.records.dropped")
            .build()
            .err(),
        Some(TelemetryError::ConflictingDescriptor)
    );
}

/// The exposition of a pull-only telemetry with one counter, as the M1 and M2 crate produced it.
///
/// The self-metrics have no sample yet, so the body shows only the user counter.
const PULL_ONLY: &str = "# TYPE jobs_done_total counter\njobs_done_total 3\n";

#[test]
fn no_span_exporter_means_no_new_series() {
    let clock = clock();
    let pull = Telemetry::builder(resource())
        .clock(Arc::clone(&clock) as Arc<dyn pawells_core::clock::Clock + Send + Sync>)
        .metrics_pull(true)
        .build()
        .unwrap();
    pull.meter("user")
        .counter::<u64>("jobs.done")
        .build()
        .unwrap()
        .add(3, &pawells_metrics::Attributes::new());
    let text = body(&pull);
    assert_eq!(text, PULL_ONLY);

    // A metric exporter alone adds nothing either.
    let exported = Telemetry::builder(resource())
        .clock(Arc::clone(&clock) as Arc<dyn pawells_core::clock::Clock + Send + Sync>)
        .exporter(Arc::new(NullExporter))
        .build()
        .unwrap();
    exported
        .meter("user")
        .counter::<u64>("jobs.done")
        .build()
        .unwrap()
        .add(3, &pawells_metrics::Attributes::new());
    assert_eq!(body(&exported), PULL_ONLY);

    // With a span exporter the new names appear, and the user names are free without one.
    let spans = with_exporter(&clock, Scripted::new(&clock, Vec::new()));
    let text = body(&spans);
    assert!(text.contains("pawells_telemetry_queue_size"), "{text}");
    assert!(
        pull.meter("user")
            .counter::<u64>("pawells.telemetry.exports")
            .build()
            .is_ok()
    );
}

#[test]
fn scrape_has_no_endpoint_or_credential_text() {
    const SENTINEL: &str = "sentinel-secret-value";

    // The exporter's name carries the sentinel and its calls fail; nothing may reach the series.
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![
            step(Err(ExportError::Retryable { after: None })),
            step(Err(ExportError::Permanent)),
        ],
    );
    let telemetry = with_exporter(&clock, exporter);
    end_spans(&telemetry, 2);
    let _ = telemetry.force_flush(TIMEOUT);
    let text = body(&telemetry);
    assert!(!text.contains(SENTINEL), "{text}");
    assert!(text.contains("pawells_telemetry_exports_total"), "{text}");
}

#[cfg(feature = "otlp")]
#[test]
fn otlp_exporter_leaves_no_endpoint_or_credential_text() {
    use pawells_metrics::Secret;
    use pawells_metrics::{
        Endpoint, EndpointOptions, OtlpTraceExporter, RecordingTransport, TransportResponse,
    };

    const SENTINEL: &str = "sentinel-secret-value";
    let clock = clock();
    let transport = Arc::new(RecordingTransport::new());
    transport.respond_with(TransportResponse::new(200));
    let endpoint = Endpoint::parse(
        "https://sentinel-host.example.com",
        &EndpointOptions::default(),
    )
    .unwrap();
    let token = Secret::new(SENTINEL);
    let otlp = OtlpTraceExporter::builder(endpoint, transport.clone())
        .tenant("sentinel-tenant")
        .bearer(&token)
        .build()
        .unwrap();
    let telemetry = with_exporter(&clock, Arc::new(otlp));
    end_spans(&telemetry, 1);
    let _ = telemetry.force_flush(TIMEOUT);
    assert_eq!(transport.sent(), 1);
    let text = body(&telemetry);
    for needle in [SENTINEL, "sentinel-host", "sentinel-tenant", "/v1/traces"] {
        assert!(!text.contains(needle), "{needle} in {text}");
    }
    assert!(text.contains("pawells_telemetry_exports_total"), "{text}");
}

#[test]
fn outcome_labels_are_the_closed_set() {
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![
            step(Ok(())),
            step(Err(ExportError::Retryable { after: None })),
            step(Err(ExportError::Timeout)),
            step(Err(ExportError::Permanent)),
            step(Err(ExportError::Shutdown)),
            Step {
                result: Ok(()),
                cost: Duration::ZERO,
                panics: true,
                refuses: 0,
            },
        ],
    );
    let telemetry = builder(&clock)
        .span_exporter(exporter)
        .span_queue(QueueConfig::default().with_max_batch(1))
        .build()
        .unwrap();
    end_spans(&telemetry, 7);
    let _ = telemetry.force_flush(TIMEOUT);

    let text = body(&telemetry);
    let samples = lines(&text, "pawells_telemetry_exports_total{");
    assert!(!samples.is_empty(), "{text}");
    let mut seen = Vec::new();
    for line in &samples {
        let outcome = line
            .split("outcome=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default();
        assert!(
            ["ok", "retried", "rejected", "dropped"].contains(&outcome),
            "{line}"
        );
        assert!(line.contains("signal=\"traces\""), "{line}");
        seen.push(outcome.to_owned());
    }
    // One attempt per batch of one span: the first and the unscripted last are ok, two fail
    // retryably, two are refused for good and one exporter panics.
    assert_eq!(sample(&text, OK).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, RETRIED).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, REJECTED).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, DROPPED).as_deref(), Some("1"), "{text}");
    seen.sort();
    assert_eq!(seen, ["dropped", "ok", "rejected", "retried"]);
}

#[test]
fn partial_success_moves_refused_spans_from_ok_to_rejected() {
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![Step {
            result: Ok(()),
            cost: Duration::ZERO,
            panics: false,
            refuses: 3,
        }],
    );
    let telemetry = with_exporter(&clock, exporter);
    end_spans(&telemetry, 5);
    let _ = telemetry.force_flush(TIMEOUT);
    let text = body(&telemetry);
    assert_eq!(sample(&text, OK).as_deref(), Some("2"), "{text}");
    assert_eq!(sample(&text, REJECTED).as_deref(), Some("3"), "{text}");
}

#[test]
fn refused_stats_never_exceed_the_batch() {
    let clock = clock();
    let exporter = Scripted::new(
        &clock,
        vec![Step {
            result: Ok(()),
            cost: Duration::ZERO,
            panics: false,
            refuses: 50,
        }],
    );
    let telemetry = with_exporter(&clock, exporter);
    end_spans(&telemetry, 2);
    let _ = telemetry.force_flush(TIMEOUT);
    let text = body(&telemetry);
    assert_eq!(sample(&text, OK), None, "{text}");
    assert_eq!(sample(&text, REJECTED).as_deref(), Some("2"), "{text}");
}

#[test]
fn dropping_the_telemetry_releases_the_exporter() {
    let clock = clock();
    let exporter = Scripted::new(&clock, Vec::new());
    let telemetry = with_exporter(&clock, exporter.clone());
    end_spans(&telemetry, 1);
    // Collecting runs the queue-size callback, which must not keep the lanes alive.
    let _ = body(&telemetry);
    assert!(Arc::strong_count(&exporter) > 1);
    drop(telemetry);
    assert_eq!(Arc::strong_count(&exporter), 1);
}
