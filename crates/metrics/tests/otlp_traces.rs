//! Tests for the OTLP/JSON traces encoder.
//!
//! The golden files in `tests/golden/otlp_traces_*.json` are asserted byte for byte.
#![cfg(feature = "otlp")]

use pawells_core::testing::{assert_no_sentinel, property};
use pawells_metrics::redaction::AttributePolicy;
use pawells_metrics::{
    Attributes, Key, OtlpOptions, Resource, SpanContext, SpanData, SpanEvent, SpanId, SpanKind,
    SpanLink, Status, TraceId, TraceState, Value, encode_traces, parse_export_response,
};
use serde_json::Value as Json;

const SENTINEL: &str = "sentinel-secret-value";

fn attrs(pairs: &[(&str, Value)]) -> Attributes {
    Attributes::from_pairs(
        pairs
            .iter()
            .filter_map(|(k, v)| Some((Key::new(*k).ok()?, v.clone()))),
    )
}

fn context(trace: u8, span: u8) -> SpanContext {
    SpanContext::new(
        TraceId::from_bytes([trace; 16]).unwrap(),
        SpanId::from_bytes([span; 8]).unwrap(),
        true,
    )
}

fn resource(name: &str) -> Resource {
    Resource::builder(name)
        .service_version("1.4.2")
        .build()
        .unwrap()
}

fn span(scope: &str, name: &str, cx: SpanContext) -> SpanData {
    SpanData::new(
        scope,
        cx,
        name,
        SpanKind::Server,
        1_700_000_000_000_000_000,
        1_700_000_000_250_000_000,
        resource("checkout"),
    )
}

fn text(spans: &[SpanData], options: &OtlpOptions) -> String {
    String::from_utf8(encode_traces(spans, options)).unwrap()
}

fn golden(name: &str, actual: &str) {
    let path = format!(
        "{}/tests/golden/otlp_traces_{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    pawells_core_native::testing::golden::assert_str(path, &format!("{actual}\n"));
}

fn json(spans: &[SpanData], options: &OtlpOptions) -> Json {
    serde_json::from_slice(&encode_traces(spans, options)).unwrap()
}

fn first_span(request: &Json) -> &Json {
    &request["resourceSpans"][0]["scopeSpans"][0]["spans"][0]
}

#[test]
fn golden_basic_trace() {
    let root = span("http", "GET /cart", context(0xAB, 0x01)).with_attributes(attrs(&[
        ("http.method", Value::from("GET")),
        ("http.status_code", Value::Int(200)),
        ("cache.hit", Value::Bool(true)),
        ("ratio", Value::Float(0.5)),
    ]));
    let child = span("http", "db.query", context(0xAB, 0x02))
        .with_parent_span_id(SpanId::from_bytes([0x01; 8]))
        .with_status(Status::Ok);
    golden("basic", &text(&[root, child], &OtlpOptions::new()));
}

#[test]
fn golden_events_and_links() {
    let state = TraceState::from_members([("vendor", "opaque")]).unwrap();
    let linked = context(0xCD, 0x09).with_tracestate(state);
    let s = span("queue", "process", context(0xAB, 0x03))
        .with_events(vec![
            SpanEvent::new(
                "retry",
                1_700_000_000_100_000_000,
                attrs(&[("attempt", Value::Int(2))]),
            ),
            SpanEvent::new("done", 1_700_000_000_200_000_000, Attributes::new()),
        ])
        .with_links(vec![
            SpanLink::new(linked, attrs(&[("rel", Value::from("follows"))])),
            SpanLink::new(context(0xEF, 0x0A), Attributes::new()),
        ]);
    golden("events_links", &text(&[s], &OtlpOptions::new()));
}

#[test]
fn golden_error_status_with_redacted_message() {
    let s = span("http", "POST /pay", context(0xAB, 0x04)).with_status(Status::error(Some(
        "upstream failed, key sk-abcdefghijklmnopqrstuvwx rejected",
    )));
    let options = OtlpOptions::new().with_policy(AttributePolicy::new());
    let out = text(&[s], &options);
    assert!(!out.contains("sk-abcdefghijklmnopqrstuvwx"), "{out}");
    golden("error_status", &out);
}

#[test]
fn empty_batch_is_an_empty_request() {
    let out = text(&[], &OtlpOptions::new());
    assert_eq!(out, r#"{"resourceSpans":[]}"#);
    golden("empty", &out);
}

#[test]
fn scopes_are_grouped_and_sorted() {
    let spans = [
        span("zeta", "z1", context(1, 1)),
        span("alpha", "a1", context(1, 2)),
        span("zeta", "z2", context(1, 3)),
    ];
    let request = json(&spans, &OtlpOptions::new());
    let resources = request["resourceSpans"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    let scopes = resources[0]["scopeSpans"].as_array().unwrap();
    let names: Vec<_> = scopes
        .iter()
        .map(|s| s["scope"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "zeta"]);
    let zeta: Vec<_> = scopes[1]["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(zeta, ["z1", "z2"]);

    let other = SpanData::new(
        "alpha",
        context(1, 4),
        "other",
        SpanKind::Internal,
        1,
        2,
        resource("billing"),
    );
    let request = json(&[spans[0].clone(), other], &OtlpOptions::new());
    assert_eq!(request["resourceSpans"].as_array().unwrap().len(), 2);
}

#[test]
fn root_span_omits_parent_span_id() {
    let root = span("s", "root", context(1, 1));
    let child = span("s", "child", context(1, 2)).with_parent_span_id(SpanId::from_bytes([1; 8]));
    let request = json(&[root, child], &OtlpOptions::new());
    let spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert!(spans[0].get("parentSpanId").is_none());
    assert!(spans[0].get("traceState").is_none());
    assert_eq!(spans[1]["parentSpanId"], "0101010101010101");
}

#[test]
fn dropped_counts_are_emitted() {
    let s = span("s", "n", context(1, 1)).with_dropped_counts(3, 4, 5);
    let request = json(&[s], &OtlpOptions::new());
    let encoded = first_span(&request);
    assert_eq!(encoded["droppedAttributesCount"], 3);
    assert_eq!(encoded["droppedEventsCount"], 4);
    assert_eq!(encoded["droppedLinksCount"], 5);
    assert!(encoded["droppedEventsCount"].is_u64());
}

#[test]
fn injected_json_in_an_attribute_value_cannot_forge_fields() {
    let hostile = "\"}],\"status\":{\"code\":1},\"forged\":[{\"x\":\"\n\r\t\\";
    let s = span("s", hostile, context(1, 1))
        .with_attributes(attrs(&[("k", Value::from(hostile))]))
        .with_status(Status::error(Some(hostile)));
    let request = json(std::slice::from_ref(&s), &OtlpOptions::new());
    let encoded = first_span(&request);
    assert!(encoded.get("forged").is_none());
    assert_eq!(encoded["status"]["code"], 2);
    assert_eq!(encoded["attributes"].as_array().unwrap().len(), 1);
    // `Value` escapes control characters on construction; the encoder writes what it holds.
    let stored = match s.attributes().get("k") {
        Some(Value::Str(text)) => text.as_str(),
        _ => "",
    };
    assert!(stored.contains("forged"));
    assert_eq!(encoded["attributes"][0]["value"]["stringValue"], stored);
    assert_eq!(encoded["name"], hostile);
}

#[test]
fn partial_success_is_parsed() {
    let number = parse_export_response(br#"{"partialSuccess":{"rejectedSpans":7}}"#);
    assert_eq!(number.map(|p| p.rejected_spans), Some(7));
    let string = parse_export_response(
        br#"{"partialSuccess":{"rejectedSpans":"18446744073709551615","errorMessage":"x"}}"#,
    );
    assert_eq!(string.map(|p| p.rejected_spans), Some(u64::MAX));
    assert_eq!(parse_export_response(b"{}"), None);
    assert_eq!(parse_export_response(br#"{"partialSuccess":{}}"#), None);
    assert_eq!(
        parse_export_response(br#"{"partialSuccess":{"rejectedSpans":0}}"#),
        None
    );
    assert_eq!(
        parse_export_response(br#"{"partialSuccess":{"rejectedSpans":-1}}"#),
        None
    );
}

#[test]
fn partial_success_garbage_and_oversize_are_ignored() {
    let valid: &[u8] = br#"{"partialSuccess":{"rejectedSpans":5,"errorMessage":"m"}}"#;

    let mut big = br#"{"partialSuccess":{"rejectedSpans":5,"errorMessage":""#.to_vec();
    big.extend(std::iter::repeat_n(b'a', 64 * 1024));
    big.extend_from_slice(br#""}}"#);
    assert_eq!(parse_export_response(&big), None);

    let mut deep = vec![b'['; 10_000];
    deep.extend(vec![b']'; 10_000]);
    assert_eq!(parse_export_response(&deep), None);

    property::check(0x5EED_0122, 2000, |rng| {
        let body = match rng.below(3) {
            0 => {
                let len = rng.below(200) as usize;
                rng.bytes(len)
            }
            1 => {
                let mut body = valid.to_vec();
                for _ in 0..=rng.below(4) {
                    let at = rng.below(body.len() as u64) as usize;
                    if let Some(byte) = body.get_mut(at) {
                        *byte = rng.next_u32().to_le_bytes()[0];
                    }
                }
                body
            }
            _ => {
                let cut = rng.below(valid.len() as u64) as usize;
                valid.get(..cut).unwrap_or_default().to_vec()
            }
        };
        // Must not panic; any result is acceptable for a damaged body.
        let _ = parse_export_response(&body);
        Ok(())
    });
    assert_eq!(
        parse_export_response(valid).map(|p| p.rejected_spans),
        Some(5)
    );
}

#[test]
fn no_sentinel_in_output_with_policy() {
    let state = TraceState::from_members([("vendor", "opaque")]).unwrap();
    let secret = attrs(&[
        ("password", Value::from(SENTINEL)),
        ("note", Value::from("key is sk-abcdefghijklmnopqrstuvwx")),
        ("ok", Value::from("fine")),
    ]);
    let s = span("s", "n", context(1, 1))
        .with_attributes(secret.clone())
        .with_events(vec![SpanEvent::new("e", 5, secret.clone())])
        .with_links(vec![SpanLink::new(
            context(2, 2).with_tracestate(state),
            secret,
        )])
        .with_status(Status::error(Some(format!(
            "failed with sk-abcdefghijklmnopqrstuvwx and password={SENTINEL}"
        ))));
    let options = OtlpOptions::new().with_policy(AttributePolicy::new());
    let out = text(std::slice::from_ref(&s), &options);
    assert_no_sentinel(&out, SENTINEL);
    assert_no_sentinel(&out, "sk-abcdefghijklmnopqrstuvwx");
    assert!(out.contains("fine"));

    // Without a policy the values are encoded as given (the encoder is not the redactor).
    let plain = text(&[s], &OtlpOptions::new());
    assert!(plain.contains(SENTINEL));
}

#[test]
fn strict_policy_drops_resource_status_message_and_event_names() {
    let host = Resource::builder("checkout")
        .service_instance_id(SENTINEL)
        .build()
        .unwrap();
    let s = SpanData::new("s", context(1, 1), "op", SpanKind::Server, 1, 2, host)
        .with_events(vec![SpanEvent::new(
            format!("opened {SENTINEL}"),
            5,
            Attributes::new(),
        )])
        .with_status(Status::error(Some(format!("failed for {SENTINEL}"))));
    let options = OtlpOptions::new().with_policy(AttributePolicy::allow_only(["service.name"]));
    let request = json(std::slice::from_ref(&s), &options);
    let shown = request.to_string();
    assert_no_sentinel(&shown, SENTINEL);
    let resource = request["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    assert_eq!(resource.len(), 1);
    assert_eq!(resource[0]["key"], "service.name");
    let span = first_span(&request);
    assert_eq!(span["status"], serde_json::json!({ "code": 2 }));
    assert_eq!(span["events"][0]["name"], "event");
    assert_eq!(span["name"], "op");

    // A non-strict policy keeps the (secret-scanned) message and the event name.
    let lax = json(
        std::slice::from_ref(&s),
        &OtlpOptions::new().with_policy(AttributePolicy::new()),
    );
    assert_eq!(
        first_span(&lax)["status"]["message"],
        format!("failed for {SENTINEL}")
    );
    assert_eq!(
        first_span(&lax)["events"][0]["name"],
        format!("opened {SENTINEL}")
    );
}
