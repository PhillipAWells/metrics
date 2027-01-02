//! OTLP/JSON traces encoder.
//!
//! [`encode_traces`] turns finished spans into an `ExportTraceServiceRequest` JSON body and
//! [`parse_export_response`] reads the `partialSuccess` count from the reply. The mapping is
//! documented in `SPEC.md`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value as Json, json};

use super::common::{self, OtlpOptions};
use crate::resource::Resource;
use crate::trace::{SpanData, SpanEvent, SpanKind, SpanLink, Status};

/// The largest response body [`parse_export_response`] reads, in bytes (64 KiB).
const MAX_RESPONSE_LEN: usize = 64 * 1024;

/// The body of a request with no spans.
const EMPTY_REQUEST: &[u8] = b"{\"resourceSpans\":[]}";

/// The part of an OTLP export response that reports rejected spans.
///
/// The error message that comes with a partial success is never kept.
///
/// # Examples
///
/// ```
/// use pawells_metrics::parse_export_response;
///
/// let body = br#"{"partialSuccess":{"rejectedSpans":"3","errorMessage":"bad"}}"#;
/// let partial = parse_export_response(body).expect("partial success");
/// assert_eq!(partial.rejected_spans, 3);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PartialSuccess {
    /// Spans the backend rejected.
    pub rejected_spans: u64,
}

/// Encodes `spans` as an OTLP/JSON `ExportTraceServiceRequest`.
///
/// Spans are grouped by resource (in order of first appearance) and then by scope name in sorted
/// order; spans keep their input order inside a scope. When `options` carries an attribute
/// policy it is applied to every resource, span, event and link attribute set and the error status
/// message is passed through [`redact_text`](crate::redaction::redact_text) before anything is
/// written. A strict (allow-list) policy, as in user-client mode, also drops the status message
/// and replaces every event name with the token `event`. An empty slice gives
/// `{"resourceSpans":[]}`.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{
///     OtlpOptions, Resource, SpanContext, SpanData, SpanId, SpanKind, TraceId, encode_traces,
/// };
///
/// let cx = SpanContext::new(
///     TraceId::from_bytes([1; 16]).expect("non-zero"),
///     SpanId::from_bytes([2; 8]).expect("non-zero"),
///     true,
/// );
/// let resource = Resource::builder("svc").build()?;
/// let span = SpanData::new("scope", cx, "work", SpanKind::Internal, 10, 20, resource);
/// let body = encode_traces(&[span], &OtlpOptions::new());
/// let text = String::from_utf8(body)?;
/// assert!(text.starts_with(r#"{"resourceSpans":[{"resource""#));
/// assert!(text.contains(r#""traceId":"01010101010101010101010101010101""#));
/// assert_eq!(
///     String::from_utf8(encode_traces(&[], &OtlpOptions::new()))?,
///     r#"{"resourceSpans":[]}"#
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn encode_traces(spans: &[SpanData], options: &OtlpOptions) -> Vec<u8> {
    let groups = group_spans(spans);

    let resource_spans: Vec<Json> = groups
        .iter()
        .map(|(resource, scopes)| {
            let scope_spans: Vec<Json> = scopes
                .iter()
                .map(|(name, list)| {
                    let encoded: Vec<Json> =
                        list.iter().map(|span| span_json(span, options)).collect();
                    json!({ "scope": common::scope(name), "spans": encoded })
                })
                .collect();
            json!({ "resource": common::resource(resource, options.policy()), "scopeSpans": scope_spans })
        })
        .collect();

    serde_json::to_vec(&json!({ "resourceSpans": resource_spans }))
        .unwrap_or_else(|_| EMPTY_REQUEST.to_vec())
}

/// Spans grouped by resource (in order of first appearance) and then by scope name (sorted).
///
/// Spans of one tracer share one `Arc<Resource>`, so a group is found by pointer first; only
/// spans whose resource is a different allocation are compared by value, which keeps the grouping
/// (and so the encoded output) the same as comparing every resource by value.
pub(crate) type SpanGroups<'a> = Vec<(&'a Resource, ScopeSpans<'a>)>;

/// Spans of one resource by scope name.
pub(crate) type ScopeSpans<'a> = BTreeMap<&'a str, Vec<&'a SpanData>>;

/// Groups `spans` for encoding; see [`SpanGroups`].
pub(crate) fn group_spans(spans: &[SpanData]) -> SpanGroups<'_> {
    let mut groups: Vec<(&Arc<Resource>, ScopeSpans<'_>)> = Vec::new();
    for span in spans {
        let resource = span.shared_resource();
        let found = groups
            .iter()
            .position(|(r, _)| Arc::ptr_eq(r, resource) || ***r == **resource);
        let slot = match found {
            Some(at) => groups.get_mut(at),
            None => {
                groups.push((resource, BTreeMap::new()));
                groups.last_mut()
            }
        };
        if let Some((_, scopes)) = slot {
            scopes.entry(span.scope_name()).or_default().push(span);
        }
    }
    groups
        .into_iter()
        .map(|(resource, scopes)| (&**resource, scopes))
        .collect()
}

/// Reads the rejected-span count from an OTLP/JSON export response.
///
/// Returns `None` for a body longer than 64 KiB, a body that is not JSON, a response without a
/// `partialSuccess` object or `rejectedSpans`, and a count of zero. `rejectedSpans` may be a
/// JSON number or a decimal string. The error message is never read into the result.
///
/// # Examples
///
/// ```
/// use pawells_metrics::parse_export_response;
///
/// assert_eq!(parse_export_response(b"{}"), None);
/// assert_eq!(parse_export_response(b"not json"), None);
/// let partial = parse_export_response(br#"{"partialSuccess":{"rejectedSpans":2}}"#);
/// assert_eq!(partial.map(|p| p.rejected_spans), Some(2));
/// ```
#[must_use]
pub fn parse_export_response(body: &[u8]) -> Option<PartialSuccess> {
    if body.len() > MAX_RESPONSE_LEN {
        return None;
    }
    let parsed: Json = serde_json::from_slice(body).ok()?;
    let rejected = parsed.get("partialSuccess")?.get("rejectedSpans")?;
    let count = match rejected {
        Json::Number(number) => number.as_u64()?,
        Json::String(text) => text.parse::<u64>().ok()?,
        _ => return None,
    };
    (count > 0).then_some(PartialSuccess {
        rejected_spans: count,
    })
}

fn kind_code(kind: SpanKind) -> u8 {
    match kind {
        SpanKind::Internal => 1,
        SpanKind::Server => 2,
        SpanKind::Client => 3,
        SpanKind::Producer => 4,
        SpanKind::Consumer => 5,
    }
}

fn status_json(status: &Status, options: &OtlpOptions) -> Json {
    match status {
        Status::Unset => json!({ "code": 0 }),
        Status::Ok => json!({ "code": 1 }),
        Status::Error(None) => json!({ "code": 2 }),
        Status::Error(Some(message)) => match options.status_message(message) {
            Some(text) => json!({ "code": 2, "message": text }),
            None => json!({ "code": 2 }),
        },
    }
}

fn span_json(span: &SpanData, options: &OtlpOptions) -> Json {
    let policy = options.policy();
    let context = span.context();
    let mut map = Map::new();
    map.insert(
        "traceId".into(),
        common::hex_id(context.trace_id.as_bytes()),
    );
    map.insert("spanId".into(), common::hex_id(context.span_id.as_bytes()));
    if !context.tracestate.is_empty() {
        map.insert(
            "traceState".into(),
            Json::String(context.tracestate.to_string()),
        );
    }
    if let Some(parent) = span.parent_span_id() {
        map.insert("parentSpanId".into(), common::hex_id(parent.as_bytes()));
    }
    map.insert("name".into(), Json::String(options.name(span.name())));
    map.insert("kind".into(), json!(kind_code(span.kind())));
    map.insert(
        "startTimeUnixNano".into(),
        common::unix_nano(span.start_unix_nanos()),
    );
    map.insert(
        "endTimeUnixNano".into(),
        common::unix_nano(span.end_unix_nanos()),
    );
    map.insert(
        "attributes".into(),
        common::key_values(span.attributes(), policy),
    );
    map.insert(
        "droppedAttributesCount".into(),
        json!(span.dropped_attributes_count()),
    );
    let events: Vec<Json> = span
        .events()
        .iter()
        .map(|event| event_json(event, options))
        .collect();
    map.insert("events".into(), Json::Array(events));
    map.insert(
        "droppedEventsCount".into(),
        json!(span.dropped_events_count()),
    );
    let links: Vec<Json> = span
        .links()
        .iter()
        .map(|link| link_json(link, options))
        .collect();
    map.insert("links".into(), Json::Array(links));
    map.insert(
        "droppedLinksCount".into(),
        json!(span.dropped_links_count()),
    );
    map.insert("status".into(), status_json(span.status(), options));
    Json::Object(map)
}

fn event_json(event: &SpanEvent, options: &OtlpOptions) -> Json {
    json!({
        "timeUnixNano": common::unix_nano(event.time_unix_nanos()),
        "name": options.event_name(event.name()),
        "attributes": common::key_values(event.attributes(), options.policy()),
        "droppedAttributesCount": event.dropped_attributes_count(),
    })
}

fn link_json(link: &SpanLink, options: &OtlpOptions) -> Json {
    let context = link.context();
    let mut map = Map::new();
    map.insert(
        "traceId".into(),
        common::hex_id(context.trace_id.as_bytes()),
    );
    map.insert("spanId".into(), common::hex_id(context.span_id.as_bytes()));
    if !context.tracestate.is_empty() {
        map.insert(
            "traceState".into(),
            Json::String(context.tracestate.to_string()),
        );
    }
    map.insert(
        "attributes".into(),
        common::key_values(link.attributes(), options.policy()),
    );
    map.insert(
        "droppedAttributesCount".into(),
        json!(link.dropped_attributes_count()),
    );
    Json::Object(map)
}
