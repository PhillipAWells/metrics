#![cfg(all(feature = "http", feature = "otlp"))]
//! Status handling of the OTLP trace path against a scripted loopback server.
//!
//! `OtlpTraceExporter` sends through a real `HttpTransport` to `tests/common/fake_otlp.rs`. The
//! lane sender is crate-private, so the flush path runs through `Telemetry::force_flush` (one
//! attempt, no retry). Retry timing and the circuit breaker are driven here by the same public
//! pieces the sender uses (`classify_status`, `RetryState`, `CircuitBreaker`) under a
//! `ManualClock`. No test sleeps; every wait on the server thread is a bounded channel wait.

#[path = "common/fake_otlp.rs"]
mod fake_otlp;

use std::sync::Arc;
use std::time::Duration;

use fake_otlp::{FakeOtlp, Reply};
use pawells_core::clock::{Clock, ManualClock};
use pawells_core::ids::SeededEntropy;
use pawells_core::resilience::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use pawells_metrics::Secret;
use pawells_metrics::{
    Endpoint, EndpointOptions, EntropyIds, ExportError, HttpTransport, HttpTransportConfig,
    OtlpOptions, OtlpTraceExporter, OtlpTraceExporterBuilder, Reason, Resource, RetryPolicy,
    RetryState, Signal, SpanContext, SpanData, SpanExporter, SpanId, SpanKind, Telemetry, TraceId,
    Verdict, classify_status, encode_traces,
};

const FLUSH: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn transport() -> Arc<HttpTransport> {
    let config = HttpTransportConfig::default()
        .with_connect_timeout(IO_TIMEOUT)
        .with_read_timeout(IO_TIMEOUT)
        .with_write_timeout(IO_TIMEOUT);
    Arc::new(HttpTransport::new(config).unwrap())
}

fn builder(server: &FakeOtlp) -> OtlpTraceExporterBuilder {
    let options = EndpointOptions::default().with_allow_insecure_dev(true);
    let endpoint = Endpoint::parse(server.base_url(), &options).unwrap();
    OtlpTraceExporter::builder(endpoint, transport())
}

fn span(n: u8) -> SpanData {
    let cx = SpanContext::new(
        TraceId::from_bytes([n; 16]).unwrap(),
        SpanId::from_bytes([n; 8]).unwrap(),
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

fn telemetry(exporter: Arc<OtlpTraceExporter>) -> Telemetry {
    Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(1_000)))
        .span_exporter(exporter)
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(7))))
        .build()
        .unwrap()
}

fn end_spans(telemetry: &Telemetry, count: usize) {
    let tracer = telemetry.tracer("app");
    for _ in 0..count {
        tracer.span("work").start().end();
    }
}

#[test]
fn ok_response_drains_the_batch() {
    let server = FakeOtlp::start(vec![Reply::status(200).body("{}")]);
    let exporter = Arc::new(builder(&server).build().unwrap());
    let telemetry = telemetry(exporter.clone());
    end_spans(&telemetry, 2);

    let report = telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (2, 0));
    // The lane is empty: a second flush makes no request.
    let again = telemetry.force_flush(FLUSH);
    assert_eq!((again.exported(), again.dropped()), (0, 0));

    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (2, 0, 0));
    assert_eq!(telemetry.diagnostics().total(), 0);
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn body_decodes_to_the_golden_json() {
    let server = FakeOtlp::start(vec![Reply::status(200)]);
    let exporter = builder(&server).build().unwrap();
    let spans = [span(1), span(2)];
    exporter.export(&spans).unwrap();

    let seen = server.finish();
    let request = seen.first().unwrap();
    assert_eq!(request.header("content-encoding"), None);
    assert_eq!(request.body, encode_traces(&spans, &OtlpOptions::new()));
    assert!(request.body.starts_with(br#"{"resourceSpans":["#));
}

#[test]
fn content_headers_and_tenant_are_on_the_wire() {
    let server = FakeOtlp::start(vec![Reply::status(200)]);
    let exporter = builder(&server)
        .tenant("acme")
        .bearer(&Secret::new("tok-123"))
        .build()
        .unwrap();
    exporter.export(&[span(1)]).unwrap();

    let seen = server.finish();
    let request = seen.first().unwrap();
    assert_eq!(request.request_line, "POST /v1/traces HTTP/1.1");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("x-scope-orgid"), Some("acme"));
    assert_eq!(request.header("authorization"), Some("Bearer tok-123"));
    assert_eq!(
        request.header("content-length"),
        Some(request.body.len().to_string().as_str())
    );
}

#[test]
fn status_429_with_retry_after_is_retried_at_that_time() {
    let server = FakeOtlp::start(vec![
        Reply::status(429).header("Retry-After", "7"),
        Reply::status(200),
    ]);
    let exporter = builder(&server).build().unwrap();
    let clock = Arc::new(ManualClock::new(0));
    let batch = [span(1)];

    let error = exporter.export(&batch).unwrap_err();
    assert_eq!(
        error,
        ExportError::Retryable {
            after: Some(Duration::from_secs(7))
        }
    );
    let after = match error {
        ExportError::Retryable { after } => after,
        other => panic!("{other:?}"),
    };
    let mut state = RetryState::new(RetryPolicy::default());
    let delay = state
        .next_delay(&Verdict::Retryable { after }, || 0.0)
        .unwrap();
    let due = clock.monotonic_nanos() + u64::try_from(delay.as_nanos()).unwrap();
    assert_eq!(due, 7_000_000_000);

    clock.advance(Duration::from_secs(7));
    assert!(clock.monotonic_nanos() >= due);
    exporter.export(&batch).unwrap();

    let seen = server.finish();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen.first().unwrap().body, seen.get(1).unwrap().body);
}

#[test]
fn status_503_then_200_exports_once() {
    let server = FakeOtlp::start(vec![Reply::status(503), Reply::status(200)]);
    let exporter = builder(&server).build().unwrap();
    let batch = [span(1), span(2)];

    assert_eq!(
        exporter.export(&batch).unwrap_err(),
        ExportError::Retryable { after: None }
    );
    exporter.export(&batch).unwrap();

    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (2, 0, 2));
    let seen = server.finish();
    assert_eq!(seen.first().unwrap().body, seen.get(1).unwrap().body);
}

/// Flushes `count` spans against one scripted reply and checks the batch was dropped after a
/// single attempt.
fn assert_dropped_after_one_attempt(status: u16, count: usize) {
    let server = FakeOtlp::start(vec![Reply::status(status)]);
    let exporter = Arc::new(builder(&server).build().unwrap());
    let telemetry = telemetry(exporter.clone());
    end_spans(&telemetry, count);

    let report = telemetry.force_flush(FLUSH);
    let n = u64::try_from(count).unwrap();
    assert_eq!((report.exported(), report.dropped()), (0, n));
    assert_eq!(exporter.stats().failed(), n);
    assert_eq!(exporter.stats().sent(), 0);
    // The flush path counts an exporter failure as `export_failed`; `rejected` is the sender's
    // reason for a permanent verdict and is not reachable until the sender is in `Telemetry`.
    assert_eq!(
        telemetry
            .diagnostics()
            .count(Signal::Traces, Reason::ExportFailed),
        n
    );
    // One scripted reply, one request: nothing was retried.
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn status_400_is_dropped_and_counted_rejected() {
    assert_eq!(classify_status(400, None), Verdict::Permanent);
    assert_dropped_after_one_attempt(400, 2);
}

#[test]
fn status_500_is_dropped_not_retried() {
    assert_eq!(classify_status(500, None), Verdict::Permanent);
    assert_dropped_after_one_attempt(500, 1);
}

/// A body longer than the transport's default 64 KiB response bound.
fn oversized_body(prefix: &str) -> String {
    let pad = usize::try_from(HttpTransportConfig::DEFAULT_MAX_RESPONSE_BYTES).unwrap() + 1024;
    format!(r#"{prefix}"pad":"{}"}}"#, "x".repeat(pad))
}

#[test]
fn oversized_2xx_reply_still_exports() {
    // A partial success that is cut off by the transport bound is not read: nothing is rejected.
    let body = oversized_body(r#"{"partialSuccess":{"rejectedSpans":"1"},"#);
    let server = FakeOtlp::start(vec![Reply::status(200).body(&body)]);
    let exporter = builder(&server).build().unwrap();
    exporter.export(&[span(1), span(2)]).unwrap();

    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (2, 0, 0));
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn oversized_503_reply_is_classified_by_its_status() {
    let server = FakeOtlp::start(vec![Reply::status(503).body(&oversized_body("{"))]);
    let exporter = builder(&server).build().unwrap();
    assert_eq!(
        exporter.export(&[span(1)]).unwrap_err(),
        ExportError::Retryable { after: None }
    );
    assert_eq!(exporter.stats().failed(), 1);
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn partial_success_is_counted_rejected() {
    let body = r#"{"partialSuccess":{"rejectedSpans":"1"}}"#;
    let server = FakeOtlp::start(vec![Reply::status(200).body(body)]);
    let exporter = Arc::new(builder(&server).build().unwrap());
    let telemetry = telemetry(exporter.clone());
    end_spans(&telemetry, 3);

    // The export call succeeded, so the lane drains; the server's refusal is in the stats.
    let report = telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (3, 0));
    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (2, 1, 0));
    server.finish();
}

#[test]
fn circuit_opens_after_five_failures_and_closes_after_the_timeout() {
    let mut replies = vec![Reply::status(503); 5];
    replies.push(Reply::status(200));
    let server = FakeOtlp::start(replies);
    let exporter = builder(&server).build().unwrap();
    let clock = Arc::new(ManualClock::new(0));
    let breaker = CircuitBreaker::new(CircuitBreakerConfig::default(), clock.clone()).unwrap();
    let state = || breaker.state_at_nanos(clock.monotonic_nanos());
    let batch = [span(1)];

    for _ in 0..5 {
        assert!(breaker.allows_request_at_nanos(clock.monotonic_nanos()));
        let error = exporter.export(&batch).unwrap_err();
        assert!(error.is_retryable());
        breaker.record_failure_at_nanos(clock.monotonic_nanos());
    }
    assert_eq!(state(), CircuitState::Open);
    // An open circuit sends nothing: the server was scripted for exactly five failures.
    assert!(!breaker.allows_request_at_nanos(clock.monotonic_nanos()));

    clock.advance(Duration::from_secs(29));
    assert!(!breaker.allows_request_at_nanos(clock.monotonic_nanos()));
    clock.advance(Duration::from_secs(1));
    assert_eq!(state(), CircuitState::HalfOpen);
    assert!(breaker.allows_request_at_nanos(clock.monotonic_nanos()));
    exporter.export(&batch).unwrap();
    breaker.record_success_at_nanos(clock.monotonic_nanos());
    assert_eq!(state(), CircuitState::Closed);

    assert_eq!(server.finish().len(), 6);
}

#[test]
fn auth_header_is_never_in_debug_or_diagnostics() {
    const SENTINEL: &str = "SENTINEL-AUTH-5d2e";
    let server = FakeOtlp::start(vec![Reply::status(401), Reply::status(200)]);
    let token = Secret::new(SENTINEL);
    let pending = builder(&server).bearer(&token).tenant(SENTINEL);
    let mut shown = vec![format!("{pending:?}")];
    let exporter = Arc::new(pending.build().unwrap());
    let telemetry = telemetry(exporter.clone());
    end_spans(&telemetry, 1);

    let rejected = telemetry.force_flush(FLUSH);
    end_spans(&telemetry, 1);
    let accepted = telemetry.force_flush(FLUSH);
    assert_eq!((rejected.dropped(), accepted.exported()), (1, 1));

    shown.push(format!("{exporter:?}"));
    shown.push(format!("{:?}", exporter.stats()));
    shown.push(format!("{telemetry:?}"));
    shown.push(format!("{:?}", telemetry.diagnostics()));
    shown.push(format!("{rejected:?} {accepted:?}"));
    shown.push(format!("{:?}", transport()));
    for text in &shown {
        assert!(!text.contains(SENTINEL), "{text}");
    }

    // The credential did reach the wire, so the check above is not vacuous.
    let seen = server.finish();
    let authorization = seen.first().unwrap().header("authorization");
    assert_eq!(authorization, Some(format!("Bearer {SENTINEL}").as_str()));
}
