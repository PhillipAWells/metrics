//! Tests for `OtlpMetricExporter` over a `RecordingTransport`.
#![cfg(all(feature = "otlp", feature = "testing"))]

use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::Secret;
use pawells_metrics::{
    Attributes, Descriptor, Endpoint, EndpointOptions, ExportError, Family, HistogramPoint,
    InstrumentKind, Key, MetricExporter, MetricSnapshot, NumberValue, OtlpMetricExporter,
    RecordingTransport, Resource, SpanId, SumPoint, Telemetry, TraceId, TransportError,
    TransportResponse, Value,
};

const SENTINEL: &str = "sentinel-secret-value";
const TIMEOUT: Duration = Duration::from_secs(1);

fn endpoint() -> Endpoint {
    Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap()
}

fn setup() -> (Arc<RecordingTransport>, OtlpMetricExporter) {
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .build()
        .unwrap();
    (transport, exporter)
}

fn resource() -> Resource {
    Resource::builder("svc").build().unwrap()
}

fn attrs(key: &str, value: &str) -> Attributes {
    Attributes::from_pairs([(Key::new(key).unwrap(), Value::from(value))])
}

/// A snapshot with one counter family holding `n` data points.
fn snapshot_with(n: usize, attributes: impl Fn(usize) -> Attributes) -> MetricSnapshot {
    let descriptor = Descriptor::builder("jobs", InstrumentKind::Counter)
        .build()
        .unwrap();
    let points = (0..n)
        .map(|i| {
            SumPoint::new(
                attributes(i),
                10,
                20,
                true,
                NumberValue::Int(i64::try_from(i).unwrap()),
            )
            .into()
        })
        .collect();
    MetricSnapshot::new(resource(), vec![Family::new("scope", descriptor, points)])
}

fn snapshot(n: usize) -> MetricSnapshot {
    snapshot_with(n, |i| attrs("route", &format!("/r{i}")))
}

fn export_with(
    response: Result<TransportResponse, TransportError>,
) -> (Result<(), ExportError>, OtlpMetricExporter) {
    let (transport, exporter) = setup();
    match response {
        Ok(r) => transport.respond_with(r),
        Err(e) => transport.fail_with(e),
    }
    (exporter.export(&snapshot(1)), exporter)
}

#[test]
fn request_targets_v1_metrics_with_json_content_type() {
    let (transport, exporter) = setup();
    exporter.export(&snapshot(1)).unwrap();
    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(request.url(), "https://otel.example.com/v1/metrics");
    assert_eq!(request.method().as_str(), "POST");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert!(request.body().starts_with(br#"{"resourceMetrics":["#));
    assert_eq!(transport.sent(), 1);
}

#[test]
fn tenant_header_is_sent_when_configured() {
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .tenant("acme")
        .build()
        .unwrap();
    exporter.export(&snapshot(1)).unwrap();
    let requests = transport.requests();
    assert_eq!(
        requests.first().unwrap().header("x-scope-orgid"),
        Some("acme")
    );
    let (plain, other) = setup();
    other.export(&snapshot(1)).unwrap();
    assert_eq!(
        plain.requests().first().unwrap().header("x-scope-orgid"),
        None
    );
}

#[test]
fn bearer_is_sent_and_never_printed() {
    let transport = Arc::new(RecordingTransport::new());
    let token = Secret::new(SENTINEL);
    let builder = OtlpMetricExporter::builder(endpoint(), transport.clone()).bearer(&token);
    assert!(!format!("{builder:?}").contains(SENTINEL));
    let exporter = builder.build().unwrap();
    exporter.export(&snapshot(1)).unwrap();

    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {SENTINEL}").as_str())
    );
    for text in [
        format!("{exporter:?}"),
        format!("{exporter:#?}"),
        format!("{request:?}"),
        format!("{transport:?}"),
    ] {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    let basic = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .basic("user", &token)
        .build()
        .unwrap();
    assert!(!format!("{basic:?}").contains(SENTINEL));
    basic.export(&snapshot(1)).unwrap();
    let requests = transport.requests();
    // base64("user:sentinel-secret-value")
    assert_eq!(
        requests.last().unwrap().header("authorization"),
        Some("Basic dXNlcjpzZW50aW5lbC1zZWNyZXQtdmFsdWU=")
    );
}

#[test]
fn credentials_and_tenant_with_control_characters_are_rejected() {
    let transport = Arc::new(RecordingTransport::new());
    let bad = Secret::new("a\r\nX-Evil: 1");
    let result = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .bearer(&bad)
        .build();
    assert!(result.is_err());
    let result = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .tenant("a\nb")
        .build();
    assert!(result.is_err());
    let result = OtlpMetricExporter::builder(endpoint(), transport)
        .basic("us:er", &Secret::new("pw"))
        .build();
    assert!(result.is_err());
}

#[test]
fn small_body_is_sent_uncompressed() {
    let (transport, exporter) = setup();
    exporter.export(&snapshot(1)).unwrap();
    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(request.header("content-encoding"), None);
    assert!(request.body().starts_with(b"{"));
}

#[test]
fn status_200_is_ok() {
    let (result, exporter) = export_with(Ok(TransportResponse::new(200)));
    assert_eq!(result, Ok(()));
    assert_eq!(exporter.stats().sent(), 1);
}

#[test]
fn partial_success_counts_rejected_data_points() {
    let (transport, exporter) = setup();
    transport.respond_with(TransportResponse::new(200).with_body(
        br#"{"partialSuccess":{"rejectedDataPoints":"2","errorMessage":"nope"}}"#.to_vec(),
    ));
    assert_eq!(exporter.export(&snapshot(3)), Ok(()));
    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (1, 2, 0));
}

#[test]
fn partial_success_is_clamped_and_response_limit_is_honoured() {
    let (transport, exporter) = setup();
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedDataPoints":99}}"#.to_vec()),
    );
    exporter.export(&snapshot(1)).unwrap();
    assert_eq!(exporter.stats().rejected(), 1);
    assert_eq!(exporter.stats().sent(), 0);

    let transport = Arc::new(RecordingTransport::new());
    let limited = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .response_limit(4)
        .build()
        .unwrap();
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedDataPoints":1}}"#.to_vec()),
    );
    limited.export(&snapshot(1)).unwrap();
    assert_eq!(limited.stats().rejected(), 0);
    assert_eq!(limited.stats().sent(), 1);
}

#[test]
fn status_400_is_permanent() {
    let (result, _) = export_with(Ok(TransportResponse::new(400)));
    assert_eq!(result, Err(ExportError::Permanent));
}

#[test]
fn status_429_with_retry_after_is_retryable_with_after() {
    let (transport, exporter) = setup();
    transport.respond_with(TransportResponse::new(429).with_header("Retry-After", "7"));
    assert_eq!(
        exporter.export(&snapshot(1)),
        Err(ExportError::Retryable {
            after: Some(Duration::from_secs(7))
        })
    );
}

#[test]
fn status_503_is_retryable() {
    let (result, _) = export_with(Ok(TransportResponse::new(503)));
    assert_eq!(result, Err(ExportError::Retryable { after: None }));
}

#[test]
fn status_500_is_permanent() {
    let (result, _) = export_with(Ok(TransportResponse::new(500)));
    assert_eq!(result, Err(ExportError::Permanent));
}

#[test]
fn redirect_status_is_permanent() {
    let (result, exporter) = export_with(Ok(
        TransportResponse::new(307).with_header("Location", "https://elsewhere.example/")
    ));
    assert_eq!(result, Err(ExportError::Permanent));
    assert_eq!(exporter.stats().failed(), 1);
}

#[test]
fn transport_timeout_maps_to_timeout() {
    let (result, _) = export_with(Err(TransportError::Timeout));
    assert_eq!(result, Err(ExportError::Timeout));
}

#[test]
fn transport_connect_error_is_retryable() {
    let (result, _) = export_with(Err(TransportError::Connect));
    assert_eq!(result, Err(ExportError::Retryable { after: None }));
    let (result, _) = export_with(Err(TransportError::Tls));
    assert_eq!(result, Err(ExportError::Permanent));
}

#[test]
fn one_attempt_per_export() {
    let (transport, exporter) = setup();
    transport.respond_with(TransportResponse::new(503));
    transport.respond_with(TransportResponse::new(200));
    assert!(exporter.export(&snapshot(1)).is_err());
    assert_eq!(transport.sent(), 1);
    assert_eq!(transport.remaining(), 1);
}

#[test]
fn empty_batch_sends_nothing() {
    let (transport, exporter) = setup();
    assert_eq!(exporter.export(&snapshot(0)), Ok(()));
    assert_eq!(transport.sent(), 0);
}

#[test]
fn redaction_runs_before_encoding() {
    let (transport, exporter) = setup();
    let leaky = snapshot_with(1, |_| attrs("password", SENTINEL));
    exporter.export(&leaky).unwrap();
    let requests = transport.requests();
    let body = String::from_utf8(requests.first().unwrap().body().to_vec()).unwrap();
    assert!(body.contains("password"), "key survives: {body}");
    assert!(!body.contains(SENTINEL), "{body}");
}

#[test]
fn snapshot_with_exemplar_is_encoded() {
    let (transport, exporter) = setup();
    let exemplar = pawells_metrics::Exemplar::new(
        0.3,
        20,
        TraceId::from_bytes([0xAB; 16]).unwrap(),
        SpanId::from_bytes([0x01; 8]).unwrap(),
        attrs("user", "anon"),
    );
    let point = HistogramPoint::new(
        attrs("route", "/cart"),
        10,
        20,
        vec![0.1, 0.5],
        vec![1, 1, 0],
        0.4,
        2,
    )
    .unwrap()
    .with_exemplars(vec![exemplar]);
    let descriptor = Descriptor::builder("request.duration", InstrumentKind::Histogram)
        .build()
        .unwrap();
    let snapshot = MetricSnapshot::new(
        resource(),
        vec![Family::new("http", descriptor, vec![point.into()])],
    );
    exporter.export(&snapshot).unwrap();
    let requests = transport.requests();
    let body = String::from_utf8(requests.first().unwrap().body().to_vec()).unwrap();
    assert!(body.contains("exemplars"), "{body}");
    assert!(body.contains(&"ab".repeat(16)), "{body}");
    assert!(body.contains("0101010101010101"), "{body}");
    assert_eq!(exporter.stats().sent(), 1);
}

#[test]
fn credentials_never_printed() {
    let transport = Arc::new(RecordingTransport::new());
    let token = Secret::new(SENTINEL);
    let builder = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .tenant("acme")
        .bearer(&token);
    assert!(!format!("{builder:?}").contains(SENTINEL));
    let exporter = builder.build().unwrap();
    exporter.export(&snapshot(1)).unwrap();
    transport.fail_with(TransportError::Connect);
    let failure = exporter.export(&snapshot(1)).unwrap_err();
    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {SENTINEL}").as_str())
    );
    for text in [
        format!("{exporter:?}"),
        format!("{exporter:#?}"),
        format!("{request:?}"),
        format!("{transport:?}"),
        format!("{failure:?}"),
        failure.to_string(),
    ] {
        assert!(!text.contains(SENTINEL), "{text}");
    }
}

#[test]
fn works_through_telemetry_force_flush() {
    let transport = Arc::new(RecordingTransport::new());
    let exporter = Arc::new(
        OtlpMetricExporter::builder(endpoint(), transport.clone())
            .build()
            .unwrap(),
    );
    let telemetry = Telemetry::builder(resource())
        .clock(Arc::new(ManualClock::new(0)))
        .exporter(exporter.clone())
        .build()
        .unwrap();
    let counter = telemetry
        .meter("worker")
        .counter::<u64>("jobs")
        .build()
        .unwrap();
    counter.add(3, &attrs("route", "/cart"));

    let report = telemetry.force_flush(TIMEOUT);
    assert_eq!(report.dropped(), 0);
    assert_eq!(
        report.exporters().first().map(|e| e.name()),
        Some("otlp_metrics")
    );
    assert_eq!(transport.sent(), 1);
    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(request.url(), "https://otel.example.com/v1/metrics");
    let body = String::from_utf8(request.body().to_vec()).unwrap();
    assert!(body.contains(r#""name":"jobs""#), "{body}");
    assert!(exporter.stats().sent() >= 1);

    let report = telemetry.shutdown(TIMEOUT);
    assert_eq!(report.dropped(), 0);
}

#[test]
fn shutdown_makes_export_return_shutdown() {
    let (transport, exporter) = setup();
    assert_eq!(exporter.force_flush(TIMEOUT), Ok(()));
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.export(&snapshot(1)), Err(ExportError::Shutdown));
    assert_eq!(exporter.force_flush(TIMEOUT), Err(ExportError::Shutdown));
    assert_eq!(transport.sent(), 0);
}

#[test]
fn stats_track_sent_rejected_failed() {
    let (transport, exporter) = setup();
    transport.respond_with(TransportResponse::new(200));
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedDataPoints":1}}"#.to_vec()),
    );
    transport.respond_with(TransportResponse::new(400));
    exporter.export(&snapshot(2)).unwrap();
    exporter.export(&snapshot(2)).unwrap();
    assert!(exporter.export(&snapshot(1)).is_err());
    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (3, 1, 1));
    assert_eq!(exporter.name(), "otlp_metrics");
}

#[test]
fn a_pattern_registered_after_an_export_redacts_live_series() {
    use pawells_core::secrets::{
        Confidence, Matcher, SecretPattern, SecretPatternClass, register_pattern,
    };

    // Unique to this test process, so no other test sees it or matches it.
    const MARKER: &str = "zqmemogenmarker7731";
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpMetricExporter::builder(endpoint(), transport.clone())
        .build()
        .unwrap();
    let live = snapshot_with(1, |_| attrs("route", &format!("/r/{MARKER}")));

    exporter.export(&live).unwrap();
    let first = String::from_utf8(transport.requests().last().unwrap().body().to_vec()).unwrap();
    assert!(first.contains(MARKER), "not yet a secret");

    let matcher = Matcher::custom(|text| {
        text.match_indices(MARKER)
            .map(|(at, found)| at..at + found.len())
            .collect()
    });
    register_pattern(SecretPattern::new(
        "pawells-metrics-memo-generation-test",
        SecretPatternClass::GenericSecret,
        "memo generation test marker",
        Confidence::High,
        matcher,
    ))
    .unwrap();

    exporter.export(&live).unwrap();
    let second = String::from_utf8(transport.requests().last().unwrap().body().to_vec()).unwrap();
    assert!(!second.contains(MARKER), "the memo served a stale value");
    assert!(second.contains("[REDACTED_"));
}
