//! Tests for `OtlpTraceExporter` over a `RecordingTransport`.
#![cfg(all(feature = "otlp", feature = "testing"))]

use std::sync::Arc;
use std::time::Duration;

use pawells_metrics::Secret;
use pawells_metrics::{
    Attributes, Endpoint, EndpointOptions, ExportError, Key, OtlpTraceExporter, RecordingTransport,
    Resource, SpanContext, SpanData, SpanExporter, SpanId, SpanKind, Status, TraceId,
    TransportError, TransportResponse, Value,
};

const SENTINEL: &str = "sentinel-secret-value";
const TIMEOUT: Duration = Duration::from_secs(1);

fn endpoint() -> Endpoint {
    Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap()
}

fn setup() -> (Arc<RecordingTransport>, OtlpTraceExporter) {
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .build()
        .unwrap();
    (transport, exporter)
}

fn span(n: u8) -> SpanData {
    let cx = SpanContext::new(
        TraceId::from_bytes([n.max(1); 16]).unwrap(),
        SpanId::from_bytes([n.max(1); 8]).unwrap(),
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

fn attrs(key: &str, value: &str) -> Attributes {
    Attributes::from_pairs([(Key::new(key).unwrap(), Value::from(value))])
}

fn export_with(
    response: Result<TransportResponse, TransportError>,
) -> (Result<(), ExportError>, OtlpTraceExporter) {
    let (transport, exporter) = setup();
    match response {
        Ok(r) => transport.respond_with(r),
        Err(e) => transport.fail_with(e),
    }
    (exporter.export(&[span(1)]), exporter)
}

#[test]
fn request_targets_v1_traces_with_json_content_type() {
    let (transport, exporter) = setup();
    exporter.export(&[span(1)]).unwrap();
    let requests = transport.requests();
    let request = requests.first().unwrap();
    assert_eq!(request.url(), "https://otel.example.com/v1/traces");
    assert_eq!(request.method().as_str(), "POST");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert!(request.body().starts_with(br#"{"resourceSpans":["#));
    assert_eq!(transport.sent(), 1);
}

#[test]
fn tenant_header_is_sent_when_configured() {
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .tenant("acme")
        .build()
        .unwrap();
    exporter.export(&[span(1)]).unwrap();
    let requests = transport.requests();
    assert_eq!(
        requests.first().unwrap().header("x-scope-orgid"),
        Some("acme")
    );
    let (plain, other) = setup();
    other.export(&[span(1)]).unwrap();
    assert_eq!(
        plain.requests().first().unwrap().header("x-scope-orgid"),
        None
    );
}

#[test]
fn bearer_is_sent_and_never_printed() {
    let transport = Arc::new(RecordingTransport::new());
    let token = Secret::new(SENTINEL);
    let builder = OtlpTraceExporter::builder(endpoint(), transport.clone()).bearer(&token);
    assert!(!format!("{builder:?}").contains(SENTINEL));
    let exporter = builder.build().unwrap();
    exporter.export(&[span(1)]).unwrap();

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
    let basic = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .basic("user", &token)
        .build()
        .unwrap();
    assert!(!format!("{basic:?}").contains(SENTINEL));
    basic.export(&[span(1)]).unwrap();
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
    let result = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .bearer(&bad)
        .build();
    assert!(result.is_err());
    let result = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .tenant("a\nb")
        .build();
    assert!(result.is_err());
    let result = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .basic("us:er", &Secret::new("pw"))
        .build();
    assert!(result.is_err());
    // Non-ASCII is refused as well: only visible ASCII, space and tab reach a header.
    let result = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .tenant("caf\u{e9}")
        .build();
    assert!(result.is_err());
    let result = OtlpTraceExporter::builder(endpoint(), transport)
        .bearer(&Secret::new("t\u{2028}k"))
        .build();
    assert!(result.is_err());
}

#[test]
fn invalid_basic_user_is_an_explicit_flag_that_a_later_credential_clears() {
    let transport = Arc::new(RecordingTransport::new());
    let pw = Secret::new("pw");
    // A user with `:` fails the build even though no header text is invalid.
    assert!(
        OtlpTraceExporter::builder(endpoint(), transport.clone())
            .basic("a:b", &pw)
            .build()
            .is_err()
    );
    // A later valid credential replaces the invalid one.
    let exporter = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .basic("a:b", &pw)
        .basic("user", &pw)
        .build()
        .unwrap();
    exporter.export(&[span(1)]).unwrap();
    let request = transport.requests().remove(0);
    assert_eq!(request.header("authorization"), Some("Basic dXNlcjpwdw=="));
    assert!(
        OtlpTraceExporter::builder(endpoint(), transport)
            .basic("a:b", &pw)
            .bearer(&pw)
            .build()
            .is_ok()
    );
}

#[test]
fn small_body_is_sent_uncompressed() {
    let (transport, exporter) = setup();
    exporter.export(&[span(1)]).unwrap();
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
fn status_200_with_partial_success_counts_rejected() {
    let (transport, exporter) = setup();
    transport.respond_with(
        TransportResponse::new(200).with_body(
            br#"{"partialSuccess":{"rejectedSpans":"2","errorMessage":"nope"}}"#.to_vec(),
        ),
    );
    let spans = [span(1), span(2), span(3)];
    assert_eq!(exporter.export(&spans), Ok(()));
    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (1, 2, 0));
}

#[test]
fn partial_success_is_clamped_and_response_limit_is_honoured() {
    let (transport, exporter) = setup();
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedSpans":99}}"#.to_vec()),
    );
    exporter.export(&[span(1)]).unwrap();
    assert_eq!(exporter.stats().rejected(), 1);
    assert_eq!(exporter.stats().sent(), 0);

    let transport = Arc::new(RecordingTransport::new());
    let limited = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .response_limit(4)
        .build()
        .unwrap();
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedSpans":1}}"#.to_vec()),
    );
    limited.export(&[span(1)]).unwrap();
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
        exporter.export(&[span(1)]),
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
    assert!(exporter.export(&[span(1)]).is_err());
    assert_eq!(transport.sent(), 1);
    assert_eq!(transport.remaining(), 1);
}

#[test]
fn empty_batch_sends_nothing() {
    let (transport, exporter) = setup();
    assert_eq!(exporter.export(&[]), Ok(()));
    assert_eq!(transport.sent(), 0);
}

#[test]
fn redaction_runs_before_encoding() {
    let (transport, exporter) = setup();
    let leaky = span(1)
        .with_attributes(attrs("password", SENTINEL))
        .with_status(Status::error(Some(format!(
            "login failed password={SENTINEL}"
        ))));
    exporter.export(&[leaky]).unwrap();
    let requests = transport.requests();
    let body = String::from_utf8(requests.first().unwrap().body().to_vec()).unwrap();
    assert!(body.contains("password"), "key survives: {body}");
    assert!(!body.contains(SENTINEL), "{body}");
}

#[test]
fn shutdown_makes_export_return_shutdown() {
    let (transport, exporter) = setup();
    assert_eq!(exporter.force_flush(TIMEOUT), Ok(()));
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.shutdown(TIMEOUT), Ok(()));
    assert_eq!(exporter.export(&[span(1)]), Err(ExportError::Shutdown));
    assert_eq!(exporter.force_flush(TIMEOUT), Err(ExportError::Shutdown));
    assert_eq!(transport.sent(), 0);
}

#[test]
fn stats_track_sent_rejected_failed() {
    let (transport, exporter) = setup();
    transport.respond_with(TransportResponse::new(200));
    transport.respond_with(
        TransportResponse::new(200)
            .with_body(br#"{"partialSuccess":{"rejectedSpans":1}}"#.to_vec()),
    );
    transport.respond_with(TransportResponse::new(400));
    exporter.export(&[span(1), span(2)]).unwrap();
    exporter.export(&[span(3), span(4)]).unwrap();
    assert!(exporter.export(&[span(5)]).is_err());
    let stats = exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (3, 1, 1));
    assert_eq!(exporter.name(), "otlp_traces");
}

#[test]
fn span_and_event_names_are_redacted() {
    use pawells_metrics::SpanEvent;

    const KEY: &str = "sk-abcdefghijklmnopqrstuvwx";
    let span_name = format!("GET https://user:hunter2@api.example.com/v1?token=t0k {KEY}");
    let event_name = format!("retry https://u:pw@h.example/x?sig=abc {KEY}");
    let cx = SpanContext::new(
        TraceId::from_bytes([7; 16]).unwrap(),
        SpanId::from_bytes([7; 8]).unwrap(),
        true,
    );
    let span = SpanData::new(
        "scope",
        cx,
        span_name,
        SpanKind::Client,
        10,
        20,
        Resource::builder("svc").build().unwrap(),
    )
    .with_events(vec![SpanEvent::new(event_name, 15, Attributes::new())]);
    let transport = Arc::new(RecordingTransport::new());
    let exporter = OtlpTraceExporter::builder(endpoint(), transport.clone())
        .build()
        .unwrap();
    exporter.export(std::slice::from_ref(&span)).unwrap();
    let body = transport.requests().remove(0).body().to_vec();
    let text = String::from_utf8_lossy(&body);
    for leaked in ["hunter2", "user:", "token=", "t0k", "u:pw", "sig=", KEY] {
        assert!(!text.contains(leaked), "leaked {leaked}");
    }
    assert!(text.contains("GET https://api.example.com/v1 [REDACTED_OPENAI_KEY]"));
    assert!(text.contains("retry https://h.example/x [REDACTED_OPENAI_KEY]"));
}
