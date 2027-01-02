//! The OTLP metric exporter (feature `otlp`).
//!
//! [`OtlpMetricExporter`] encodes a [`MetricSnapshot`] as OTLP/JSON (attributes redacted first)
//! and makes exactly one [`Transport::send`] per export. It
//! never retries and never sleeps: the verdict is returned to the caller, which owns retry state.
//! It is flush-driven: `Telemetry::force_flush` and `shutdown` call `export`; nothing is pushed
//! on a timer. The contract is in `SPEC.md`.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::http_common::{basic_value, bearer_value, check_headers, with_common_headers};
use super::{
    ExportError, ExporterStats, MetricExporter, Secret, Transport, TransportError,
    TransportRequest, classify_error, classify_status,
};
use crate::diagnostics::Signal;
use crate::redaction::AttributePolicy;
use crate::{
    Endpoint, MetricSnapshot, OtlpOptions, TelemetryError, encode_metrics,
    parse_metrics_export_response,
};

/// The default size limit for a response body that is read for a partial success (64 KiB).
const DEFAULT_RESPONSE_LIMIT: usize = 64 * 1024;

/// The `Content-Type` of an OTLP/JSON body.
const CONTENT_TYPE: &str = "application/json";

#[derive(Default)]
struct State {
    sent: u64,
    rejected: u64,
    failed: u64,
    shut_down: bool,
}

/// Builds an [`OtlpMetricExporter`].
///
/// Create it with [`OtlpMetricExporter::builder`]. Credentials are taken as [`Secret`]
/// and are never printed: `Debug` of the builder and the exporter
/// shows only whether a credential or tenant is set.
pub struct OtlpMetricExporterBuilder {
    endpoint: Endpoint,
    transport: Arc<dyn Transport>,
    tenant: Option<String>,
    authorization: Option<Secret>,
    /// Set by `basic` for a user that contains `:`; makes `build` fail.
    invalid_credentials: bool,
    policy: AttributePolicy,
    response_limit: usize,
}

impl fmt::Debug for OtlpMetricExporterBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpMetricExporterBuilder")
            .field("tenant", &self.tenant.is_some())
            .field("authorization", &self.authorization.is_some())
            .field("response_limit", &self.response_limit)
            .finish_non_exhaustive()
    }
}

impl OtlpMetricExporterBuilder {
    /// Sends `tenant` in the `X-Scope-OrgID` header.
    #[must_use]
    pub fn tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Authenticates with `Authorization: Bearer <token>`. Replaces any earlier credential.
    #[must_use]
    pub fn bearer(mut self, token: &Secret) -> Self {
        self.authorization = Some(bearer_value(token));
        self.invalid_credentials = false;
        self
    }

    /// Authenticates with `Authorization: Basic <base64(user:password)>`. Replaces any earlier
    /// credential. A `user` that contains `:` marks the credentials invalid and makes `build`
    /// fail; a later `bearer` or valid `basic` clears that mark.
    #[must_use]
    pub fn basic(mut self, user: &str, password: &Secret) -> Self {
        self.authorization = basic_value(user, password);
        self.invalid_credentials = self.authorization.is_none();
        self
    }

    /// Replaces the attribute policy applied before encoding (default `AttributePolicy::new()`).
    #[must_use]
    pub fn attribute_policy(mut self, policy: AttributePolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Sets the largest response body, in bytes, that is read for a partial success. A longer
    /// body is ignored (default 64 KiB): the export still succeeds on a `2xx` and nothing is
    /// counted rejected. Over `HttpTransport` (feature `http`) a body longer than
    /// `HttpTransportConfig::max_response_bytes` arrives empty, which reads the same way.
    #[must_use]
    pub const fn response_limit(mut self, limit: usize) -> Self {
        self.response_limit = limit;
        self
    }

    /// Builds the exporter.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the
    /// tenant or a credential holds a character outside visible ASCII, space and tab (a control
    /// character would split a header), or when `basic` was given a user that contains `:`.
    pub fn build(self) -> Result<OtlpMetricExporter, TelemetryError> {
        check_headers(self.tenant.as_deref(), self.authorization.as_ref())?;
        if self.invalid_credentials {
            return Err(TelemetryError::Config);
        }
        Ok(OtlpMetricExporter {
            url: self.endpoint.signal_url(Signal::Metrics),
            transport: self.transport,
            tenant: self.tenant,
            authorization: self.authorization,
            // The exporter's own copy of the policy memoises its results per attribute set, so a
            // cumulative series is redacted once, not on every flush.
            options: OtlpOptions::new().with_policy(self.policy.with_memo()),
            response_limit: self.response_limit,
            state: Mutex::new(State::default()),
        })
    }
}

/// A [`MetricExporter`] that posts OTLP to `/v1/metrics`, as JSON.
///
/// Each [`export`](MetricExporter::export) redacts and encodes the snapshot and makes exactly one
/// [`Transport::send`]. The response is classified with [`classify_status`] and
/// [`classify_error`]: success is `Ok`, a transport timeout is [`ExportError::Timeout`], and
/// other failures are [`ExportError::Retryable`] or [`ExportError::Permanent`]. A `2xx` reply with
/// a partial success is still `Ok` and the rejected count goes to [`ExporterStats::rejected`].
/// A snapshot without data points sends nothing. Nothing is buffered, so `force_flush` and
/// `shutdown` return `Ok`; after `shutdown`, exports return [`ExportError::Shutdown`]. There is no
/// retry loop and no timer: the exporter runs when `Telemetry::force_flush` or `shutdown` calls
/// it. The stats count data points. `Debug` prints counts and flags, never the URL, tenant or
/// credentials.
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "testing")]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
/// use pawells_metrics::{
///     Attributes, Descriptor, Endpoint, EndpointOptions, Family, InstrumentKind, MetricExporter,
///     MetricSnapshot, NumberValue, OtlpMetricExporter, RecordingTransport, Resource, SumPoint,
/// };
///
/// let transport = Arc::new(RecordingTransport::new());
/// let endpoint = Endpoint::parse("https://otel.example.com", &EndpointOptions::default())?;
/// let exporter = OtlpMetricExporter::builder(endpoint, transport.clone()).build()?;
///
/// let descriptor = Descriptor::builder("jobs", InstrumentKind::Counter).build()?;
/// let point = SumPoint::new(Attributes::new(), 1, 2, true, NumberValue::Int(7));
/// let family = Family::new("scope", descriptor, vec![point.into()]);
/// let snapshot = MetricSnapshot::new(Resource::builder("svc").build()?, vec![family]);
/// exporter.export(&snapshot)?;
///
/// let request = transport.requests().remove(0);
/// assert_eq!(request.url(), "https://otel.example.com/v1/metrics");
/// assert_eq!(exporter.stats().sent(), 1);
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "testing"))]
/// # fn main() {}
/// ```
pub struct OtlpMetricExporter {
    url: String,
    transport: Arc<dyn Transport>,
    tenant: Option<String>,
    authorization: Option<Secret>,
    options: OtlpOptions,
    response_limit: usize,
    state: Mutex<State>,
}

impl fmt::Debug for OtlpMetricExporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("OtlpMetricExporter")
            .field("tenant", &self.tenant.is_some())
            .field("authorization", &self.authorization.is_some())
            .field("response_limit", &self.response_limit)
            .field("stats", &stats)
            .finish_non_exhaustive()
    }
}

impl OtlpMetricExporter {
    /// Starts a builder that sends to the metrics URL of `endpoint` through `transport`.
    #[must_use]
    pub fn builder(endpoint: Endpoint, transport: Arc<dyn Transport>) -> OtlpMetricExporterBuilder {
        OtlpMetricExporterBuilder {
            endpoint,
            transport,
            tenant: None,
            authorization: None,
            invalid_credentials: false,
            policy: AttributePolicy::new(),
            response_limit: DEFAULT_RESPONSE_LIMIT,
        }
    }

    /// The data-point counters: `sent` delivered and not rejected, `rejected` refused in a
    /// partial success, `failed` in a snapshot whose export returned an error.
    #[must_use]
    pub fn stats(&self) -> ExporterStats {
        let state = self.lock();
        ExporterStats::new(state.sent, state.rejected, state.failed)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_shut_down(&self) -> bool {
        self.lock().shut_down
    }

    fn encode_body(&self, snapshot: &MetricSnapshot) -> Vec<u8> {
        let body = encode_metrics(snapshot, &self.options);
        // Close the memo generation: it keeps exactly the attribute sets of this snapshot (the
        // live series), so it never outgrows them.
        if let Some(memo) = self.options.policy().and_then(AttributePolicy::memo) {
            memo.rotate();
        }
        body
    }

    fn request(&self, body: Vec<u8>) -> TransportRequest {
        let request =
            TransportRequest::post(self.url.clone()).with_header("content-type", CONTENT_TYPE);
        with_common_headers(request, self.tenant.as_deref(), self.authorization.as_ref())
            .with_body(body)
    }

    fn record_failure(&self, count: u64) {
        let mut state = self.lock();
        state.failed = state.failed.saturating_add(count);
    }
}

impl MetricExporter for OtlpMetricExporter {
    fn export(&self, snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        if self.is_shut_down() {
            return Err(ExportError::Shutdown);
        }
        let points = snapshot.families().iter().fold(0_usize, |acc, family| {
            acc.saturating_add(family.points().len())
        });
        if points == 0 {
            return Ok(());
        }
        let count = u64::try_from(points).unwrap_or(u64::MAX);
        let request = self.request(self.encode_body(snapshot));
        let response = match self.transport.send(&request) {
            Ok(response) => response,
            Err(error) => {
                self.record_failure(count);
                return Err(if error == TransportError::Timeout {
                    ExportError::Timeout
                } else {
                    classify_error(error)
                        .into_result()
                        .err()
                        .unwrap_or(ExportError::Permanent)
                });
            }
        };
        let verdict = classify_status(response.status(), response.header("retry-after"));
        if let Err(error) = verdict.into_result() {
            self.record_failure(count);
            return Err(error);
        }
        let rejected = if response.body().len() <= self.response_limit {
            parse_metrics_export_response(response.body()).map_or(0, |p| p.rejected_data_points)
        } else {
            0
        }
        .min(count);
        let mut state = self.lock();
        state.rejected = state.rejected.saturating_add(rejected);
        state.sent = state.sent.saturating_add(count.saturating_sub(rejected));
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        if self.is_shut_down() {
            Err(ExportError::Shutdown)
        } else {
            Ok(())
        }
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        self.lock().shut_down = true;
        Ok(())
    }

    fn name(&self) -> &str {
        "otlp_metrics"
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use std::sync::Arc;

    use super::OtlpMetricExporter;
    use crate::redaction::AttributePolicy;
    use crate::{
        Attributes, Descriptor, Endpoint, EndpointOptions, Exemplar, Family, InstrumentKind, Key,
        MetricExporter, MetricSnapshot, NumberValue, OtlpOptions, RecordingTransport, Resource,
        SpanId, SumPoint, TraceId, Value, encode_metrics,
    };

    const SENTINEL: &str = "sk-abcdefghijklmnopqrstuvwx";

    fn attrs(pairs: &[(&str, &str)]) -> Attributes {
        Attributes::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (Key::new(*k).unwrap(), Value::from(*v))),
        )
    }

    /// `series` counter series, each with an attribute the policy redacts, one it drops (strict
    /// keys are not used, so a key carrying a secret is dropped) and a URL it strips; the first
    /// series carries an exemplar with filtered attributes.
    fn snapshot(series: usize, value: i64) -> MetricSnapshot {
        let descriptor = Descriptor::builder("jobs", InstrumentKind::Counter)
            .build()
            .unwrap();
        let points = (0..series)
            .map(|i| {
                let a = attrs(&[
                    ("password", "hunter2"),
                    ("note", &format!("token {SENTINEL} n{i}")),
                    ("url.full", "https://u:p@h.example/a?t=1#f"),
                    (SENTINEL, "x"),
                    ("queue", &format!("q{i}")),
                ]);
                let mut point = SumPoint::new(a, 10, 20, true, NumberValue::Int(value));
                if i == 0 {
                    point = point.with_exemplars(vec![Exemplar::new(
                        1.0,
                        15,
                        TraceId::from_bytes([1; 16]).unwrap(),
                        SpanId::from_bytes([2; 8]).unwrap(),
                        attrs(&[("api_key", "abc"), ("user", "u")]),
                    )]);
                }
                point.into()
            })
            .collect();
        MetricSnapshot::new(
            Resource::builder("svc").build().unwrap(),
            vec![Family::new("scope", descriptor, points)],
        )
    }

    fn exporter() -> (OtlpMetricExporter, Arc<RecordingTransport>) {
        let transport = Arc::new(RecordingTransport::new());
        let endpoint =
            Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap();
        let exporter = OtlpMetricExporter::builder(endpoint, transport.clone())
            .build()
            .unwrap();
        (exporter, transport)
    }

    #[test]
    fn the_request_takes_the_encoded_body_without_a_copy() {
        let (exporter, _) = exporter();
        let bytes = b"{}".to_vec();
        let pointer = bytes.as_ptr();
        let request = exporter.request(bytes);
        assert_eq!(request.body().as_ptr(), pointer);
    }

    fn uncached_body(snapshot: &MetricSnapshot) -> Vec<u8> {
        let options = OtlpOptions::new().with_policy(AttributePolicy::new());
        encode_metrics(snapshot, &options)
    }

    fn memo_counts(exporter: &OtlpMetricExporter) -> (u64, u64, usize) {
        exporter
            .options
            .policy()
            .and_then(AttributePolicy::memo)
            .unwrap()
            .counts()
    }

    #[test]
    fn memoised_redaction_is_byte_identical_and_reused_across_flushes() {
        let (exporter, transport) = exporter();
        for flush in 0..3_i64 {
            let snapshot = snapshot(4, flush);
            assert_eq!(exporter.export(&snapshot), Ok(()));
            let requests = transport.requests();
            let body = requests.last().unwrap().body();
            assert_eq!(body, uncached_body(&snapshot), "flush {flush}");
            assert!(!String::from_utf8_lossy(body).contains(SENTINEL));
            assert!(!String::from_utf8_lossy(body).contains("hunter2"));
        }
        // 4 series, 1 exemplar set and the resource: redacted once on the first flush, then reused.
        let (hits, misses, held) = memo_counts(&exporter);
        assert_eq!(misses, 6);
        assert_eq!(hits, 12);
        assert_eq!(held, 6);
    }

    #[test]
    fn the_memo_is_bounded_to_the_series_of_the_last_export() {
        let (exporter, _transport) = exporter();
        assert_eq!(exporter.export(&snapshot(10, 1)), Ok(()));
        assert_eq!(memo_counts(&exporter).2, 12);
        assert_eq!(exporter.export(&snapshot(2, 1)), Ok(()));
        let (hits, misses, held) = memo_counts(&exporter);
        assert_eq!((hits, misses, held), (4, 12, 4));
        assert_eq!(exporter.export(&snapshot(1, 1)), Ok(()));
        assert_eq!(memo_counts(&exporter), (7, 12, 3));
        // A snapshot with no point sends nothing and leaves the memo as it is.
        assert_eq!(exporter.export(&snapshot(0, 1)), Ok(()));
        assert_eq!(memo_counts(&exporter).2, 3);
    }

    #[test]
    fn a_user_policy_carries_no_memo() {
        assert!(AttributePolicy::new().memo().is_none());
        assert!(AttributePolicy::new().with_memo().memo().is_some());
    }
}
