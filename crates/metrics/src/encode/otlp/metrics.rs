//! OTLP/JSON metrics encoder.
//!
//! [`encode_metrics`] turns a [`MetricSnapshot`] into an `ExportMetricsServiceRequest` JSON body
//! and [`parse_metrics_export_response`] reads the `partialSuccess` count from the reply. The
//! mapping is documented in `SPEC.md`.

use std::collections::BTreeMap;

use serde_json::{Map, Number, Value as Json, json};

use super::common::{self, OtlpOptions};
use crate::metrics::{
    Exemplar, Family, GaugePoint, HistogramPoint, InstrumentKind, MetricSnapshot, NumberValue,
    Point, SumPoint,
};

/// The largest response body [`parse_metrics_export_response`] reads, in bytes (64 KiB).
const MAX_RESPONSE_LEN: usize = 64 * 1024;

/// The body of a request with no metrics.
const EMPTY_REQUEST: &[u8] = b"{\"resourceMetrics\":[]}";

/// OTLP `AggregationTemporality.AGGREGATION_TEMPORALITY_CUMULATIVE`.
const CUMULATIVE: u8 = 2;

/// The part of an OTLP metrics export response that reports rejected data points.
///
/// The error message that comes with a partial success is never kept.
///
/// # Examples
///
/// ```
/// use pawells_metrics::parse_metrics_export_response;
///
/// let body = br#"{"partialSuccess":{"rejectedDataPoints":"3","errorMessage":"bad"}}"#;
/// let partial = parse_metrics_export_response(body).expect("partial success");
/// assert_eq!(partial.rejected_data_points, 3);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetricsPartialSuccess {
    /// Data points the backend rejected.
    pub rejected_data_points: u64,
}

/// Encodes `snapshot` as an OTLP/JSON `ExportMetricsServiceRequest`.
///
/// Families are grouped by meter scope in sorted order and keep the snapshot order (by name)
/// inside a scope. Counters and observable counters are cumulative monotonic sums, up-down
/// counters are cumulative non-monotonic sums, gauges are gauges and histograms are cumulative
/// histograms. A family without points is skipped, and so is a point whose kind does not match
/// its descriptor. When `options` carries an attribute policy it is applied to every point and
/// exemplar attribute set before anything is written. A snapshot with nothing to send gives
/// `{"resourceMetrics":[]}`.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{
///     Attributes, Descriptor, Family, InstrumentKind, MetricSnapshot, NumberValue, OtlpOptions,
///     Resource, SumPoint, encode_metrics,
/// };
///
/// let descriptor = Descriptor::builder("jobs", InstrumentKind::Counter).build()?;
/// let point = SumPoint::new(Attributes::new(), 10, 20, true, NumberValue::Int(7));
/// let family = Family::new("scope", descriptor, vec![point.into()]);
/// let snapshot = MetricSnapshot::new(Resource::builder("svc").build()?, vec![family]);
/// let text = String::from_utf8(encode_metrics(&snapshot, &OtlpOptions::new()))?;
/// assert!(text.starts_with(r#"{"resourceMetrics":[{"resource""#));
/// assert!(text.contains(r#""asInt":"7""#));
///
/// let empty = MetricSnapshot::new(Resource::builder("svc").build()?, vec![]);
/// assert_eq!(
///     String::from_utf8(encode_metrics(&empty, &OtlpOptions::new()))?,
///     r#"{"resourceMetrics":[]}"#
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn encode_metrics(snapshot: &MetricSnapshot, options: &OtlpOptions) -> Vec<u8> {
    let mut scopes: BTreeMap<&str, Vec<Json>> = BTreeMap::new();
    for family in snapshot.families() {
        if let Some(metric) = metric_json(family, options) {
            scopes.entry(family.scope()).or_default().push(metric);
        }
    }
    if scopes.is_empty() {
        return EMPTY_REQUEST.to_vec();
    }
    let scope_metrics: Vec<Json> = scopes
        .into_iter()
        .map(|(name, metrics)| json!({ "scope": common::scope(name), "metrics": metrics }))
        .collect();
    let request = json!({
        "resourceMetrics": [{
            "resource": common::resource(snapshot.resource(), options.policy()),
            "scopeMetrics": scope_metrics,
        }]
    });
    serde_json::to_vec(&request).unwrap_or_else(|_| EMPTY_REQUEST.to_vec())
}

/// Reads the rejected-data-point count from an OTLP/JSON metrics export response.
///
/// Returns `None` for a body longer than 64 KiB, a body that is not JSON, a response without a
/// `partialSuccess` object or `rejectedDataPoints`, and a count of zero. `rejectedDataPoints`
/// may be a JSON number or a decimal string. The error message is never read into the result.
///
/// # Examples
///
/// ```
/// use pawells_metrics::parse_metrics_export_response;
///
/// assert_eq!(parse_metrics_export_response(b"{}"), None);
/// assert_eq!(parse_metrics_export_response(b"not json"), None);
/// let partial =
///     parse_metrics_export_response(br#"{"partialSuccess":{"rejectedDataPoints":2}}"#);
/// assert_eq!(partial.map(|p| p.rejected_data_points), Some(2));
/// ```
#[must_use]
pub fn parse_metrics_export_response(body: &[u8]) -> Option<MetricsPartialSuccess> {
    if body.len() > MAX_RESPONSE_LEN {
        return None;
    }
    let parsed: Json = serde_json::from_slice(body).ok()?;
    let rejected = parsed.get("partialSuccess")?.get("rejectedDataPoints")?;
    let count = match rejected {
        Json::Number(number) => number.as_u64()?,
        Json::String(text) => text.parse::<u64>().ok()?,
        _ => return None,
    };
    (count > 0).then_some(MetricsPartialSuccess {
        rejected_data_points: count,
    })
}

/// A finite float as a JSON number; a non-finite one as the proto3 JSON text.
fn double(value: f64) -> Json {
    match Number::from_f64(value) {
        Some(number) => Json::Number(number),
        None if value.is_nan() => Json::String("NaN".into()),
        None if value.is_sign_negative() => Json::String("-Infinity".into()),
        None => Json::String("Infinity".into()),
    }
}

fn exemplar_json(exemplar: &Exemplar, options: &OtlpOptions) -> Json {
    json!({
        "filteredAttributes": common::key_values(exemplar.filtered_attributes(), options.policy()),
        "timeUnixNano": common::unix_nano(exemplar.time_unix_nano()),
        "asDouble": double(exemplar.value()),
        "spanId": common::hex_id(exemplar.span_id().as_bytes()),
        "traceId": common::hex_id(exemplar.trace_id().as_bytes()),
    })
}

fn exemplars_json(exemplars: &[Exemplar], options: &OtlpOptions) -> Vec<Json> {
    exemplars
        .iter()
        .map(|exemplar| exemplar_json(exemplar, options))
        .collect()
}

fn put_number(map: &mut Map<String, Json>, value: NumberValue) {
    match value {
        NumberValue::Int(n) => map.insert("asInt".into(), Json::String(n.to_string())),
        NumberValue::Float(f) => map.insert("asDouble".into(), double(f)),
    };
}

fn number_point(
    attributes: Json,
    start: u64,
    time: u64,
    value: NumberValue,
    exemplars: Vec<Json>,
) -> Json {
    let mut map = Map::new();
    map.insert("attributes".into(), attributes);
    map.insert("startTimeUnixNano".into(), common::unix_nano(start));
    map.insert("timeUnixNano".into(), common::unix_nano(time));
    put_number(&mut map, value);
    if !exemplars.is_empty() {
        map.insert("exemplars".into(), Json::Array(exemplars));
    }
    Json::Object(map)
}

fn sum_point_json(point: &SumPoint, options: &OtlpOptions) -> Json {
    number_point(
        common::key_values(point.attributes(), options.policy()),
        point.start_time_unix_nano(),
        point.time_unix_nano(),
        point.value(),
        exemplars_json(point.exemplars(), options),
    )
}

fn gauge_point_json(point: &GaugePoint, options: &OtlpOptions) -> Json {
    number_point(
        common::key_values(point.attributes(), options.policy()),
        point.start_time_unix_nano(),
        point.time_unix_nano(),
        point.value(),
        Vec::new(),
    )
}

fn histogram_point_json(point: &HistogramPoint, options: &OtlpOptions) -> Json {
    let counts: Vec<Json> = point
        .bucket_counts()
        .iter()
        .map(|n| Json::String(n.to_string()))
        .collect();
    let bounds: Vec<Json> = point.bounds().iter().map(|b| double(*b)).collect();
    let mut map = Map::new();
    map.insert(
        "attributes".into(),
        common::key_values(point.attributes(), options.policy()),
    );
    map.insert(
        "startTimeUnixNano".into(),
        common::unix_nano(point.start_time_unix_nano()),
    );
    map.insert(
        "timeUnixNano".into(),
        common::unix_nano(point.time_unix_nano()),
    );
    map.insert("count".into(), common::unix_nano(point.count()));
    map.insert("sum".into(), double(point.sum()));
    map.insert("bucketCounts".into(), Json::Array(counts));
    map.insert("explicitBounds".into(), Json::Array(bounds));
    let exemplars = exemplars_json(point.exemplars(), options);
    if !exemplars.is_empty() {
        map.insert("exemplars".into(), Json::Array(exemplars));
    }
    Json::Object(map)
}

/// One OTLP `Metric`, or `None` when the family has no point that fits its descriptor.
fn metric_json(family: &Family, options: &OtlpOptions) -> Option<Json> {
    let descriptor = family.descriptor();
    let kind = descriptor.kind();
    let mut sums = Vec::new();
    let mut gauges = Vec::new();
    let mut histograms = Vec::new();
    for point in family.points() {
        match (kind, point) {
            (
                InstrumentKind::Counter
                | InstrumentKind::UpDownCounter
                | InstrumentKind::ObservableCounter,
                Point::Sum(p),
            ) => sums.push(sum_point_json(p, options)),
            (InstrumentKind::Gauge | InstrumentKind::ObservableGauge, Point::Gauge(p)) => {
                gauges.push(gauge_point_json(p, options));
            }
            (InstrumentKind::Histogram, Point::Histogram(p)) => {
                histograms.push(histogram_point_json(p, options));
            }
            _ => {}
        }
    }

    let mut map = Map::new();
    map.insert("name".into(), Json::String(descriptor.name().to_owned()));
    if !descriptor.description().is_empty() {
        map.insert(
            "description".into(),
            Json::String(descriptor.description().to_owned()),
        );
    }
    if !descriptor.unit().is_empty() {
        map.insert("unit".into(), Json::String(descriptor.unit().to_owned()));
    }
    if !sums.is_empty() {
        let monotonic = !matches!(kind, InstrumentKind::UpDownCounter);
        map.insert(
            "sum".into(),
            json!({
                "dataPoints": sums,
                "aggregationTemporality": CUMULATIVE,
                "isMonotonic": monotonic,
            }),
        );
    } else if !gauges.is_empty() {
        map.insert("gauge".into(), json!({ "dataPoints": gauges }));
    } else if !histograms.is_empty() {
        map.insert(
            "histogram".into(),
            json!({
                "dataPoints": histograms,
                "aggregationTemporality": CUMULATIVE,
            }),
        );
    } else {
        return None;
    }
    Some(Json::Object(map))
}
