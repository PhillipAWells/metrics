//! The OTLP trace exporter (feature `otlp`).
//!
//! [`OtlpTraceExporter`] encodes a batch of spans as OTLP/JSON (attributes redacted
//! first) and makes exactly one [`Transport::send`] per export. It
//! never retries and never sleeps: the verdict is returned to the caller, which owns retry state.
//! The contract is in `SPEC.md`.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::http_common::{basic_value, bearer_value, check_headers, with_common_headers};
use super::{
    ExportError, ExporterStats, Secret, SpanExporter, Transport, TransportError, TransportRequest,
    classify_error, classify_status,
};
use crate::diagnostics::Signal;
use crate::redaction::AttributePolicy;
use crate::{
    Endpoint, OtlpOptions, SpanData, TelemetryError, encode_traces, parse_export_response,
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

/// Builds an [`OtlpTraceExporter`].
///
/// Create it with [`OtlpTraceExporter::builder`]. Credentials are taken as [`Secret`]
/// and are never printed: `Debug` of the builder and the exporter
/// shows only whether a credential or tenant is set.
pub struct OtlpTraceExporterBuilder {
    endpoint: Endpoint,
    transport: Arc<dyn Transport>,
    tenant: Option<String>,
    authorization: Option<Secret>,
    /// Set by `basic` for a user that contains `:`; makes `build` fail.
    invalid_credentials: bool,
    policy: AttributePolicy,
    response_limit: usize,
}

impl fmt::Debug for OtlpTraceExporterBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpTraceExporterBuilder")
            .field("tenant", &self.tenant.is_some())
            .field("authorization", &self.authorization.is_some())
            .field("response_limit", &self.response_limit)
            .finish_non_exhaustive()
    }
}

impl OtlpTraceExporterBuilder {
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
    pub fn build(self) -> Result<OtlpTraceExporter, TelemetryError> {
        check_headers(self.tenant.as_deref(), self.authorization.as_ref())?;
        if self.invalid_credentials {
            return Err(TelemetryError::Config);
        }
        Ok(OtlpTraceExporter {
            url: self.endpoint.signal_url(Signal::Traces),
            transport: self.transport,
            tenant: self.tenant,
            authorization: self.authorization,
            options: OtlpOptions::new().with_policy(self.policy),
            response_limit: self.response_limit,
            state: Mutex::new(State::default()),
        })
    }
}

/// A [`SpanExporter`] that posts OTLP to `/v1/traces`, as JSON.
///
/// Each [`export`](SpanExporter::export) redacts and encodes the batch and makes exactly one
/// [`Transport::send`]. The response is classified with [`classify_status`] and
/// [`classify_error`]: success is `Ok`, a transport timeout is [`ExportError::Timeout`], and
/// other failures are [`ExportError::Retryable`] or [`ExportError::Permanent`]. A `2xx` reply with
/// a partial success is still `Ok` and the rejected count goes to [`ExporterStats::rejected`].
/// There is no retry loop; the sender owns retry state. After `shutdown`, exports return
/// [`ExportError::Shutdown`]. `Debug` prints counts and flags, never the URL, tenant or
/// credentials.
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "testing")]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
/// use pawells_metrics::{
///     Endpoint, EndpointOptions, OtlpTraceExporter, RecordingTransport, Resource, SpanContext,
///     SpanData, SpanExporter, SpanId, SpanKind, TraceId,
/// };
///
/// let transport = Arc::new(RecordingTransport::new());
/// let endpoint = Endpoint::parse("https://otel.example.com", &EndpointOptions::default())?;
/// let exporter = OtlpTraceExporter::builder(endpoint, transport.clone()).build()?;
///
/// let cx = SpanContext::new(
///     TraceId::from_bytes([1; 16]).ok_or("trace id")?,
///     SpanId::from_bytes([2; 8]).ok_or("span id")?,
///     true,
/// );
/// let span = SpanData::new("scope", cx, "work", SpanKind::Internal, 1, 2, Resource::builder("svc").build()?);
/// exporter.export(&[span])?;
///
/// let request = transport.requests().remove(0);
/// assert_eq!(request.url(), "https://otel.example.com/v1/traces");
/// assert_eq!(exporter.stats().sent(), 1);
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "testing"))]
/// # fn main() {}
/// ```
pub struct OtlpTraceExporter {
    url: String,
    transport: Arc<dyn Transport>,
    tenant: Option<String>,
    authorization: Option<Secret>,
    options: OtlpOptions,
    response_limit: usize,
    state: Mutex<State>,
}

impl fmt::Debug for OtlpTraceExporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("OtlpTraceExporter")
            .field("tenant", &self.tenant.is_some())
            .field("authorization", &self.authorization.is_some())
            .field("response_limit", &self.response_limit)
            .field("stats", &stats)
            .finish_non_exhaustive()
    }
}

impl OtlpTraceExporter {
    /// Starts a builder that sends to the traces URL of `endpoint` through `transport`.
    #[must_use]
    pub fn builder(endpoint: Endpoint, transport: Arc<dyn Transport>) -> OtlpTraceExporterBuilder {
        OtlpTraceExporterBuilder {
            endpoint,
            transport,
            tenant: None,
            authorization: None,
            invalid_credentials: false,
            policy: AttributePolicy::new(),
            response_limit: DEFAULT_RESPONSE_LIMIT,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_shut_down(&self) -> bool {
        self.lock().shut_down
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

impl SpanExporter for OtlpTraceExporter {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        if self.is_shut_down() {
            return Err(ExportError::Shutdown);
        }
        if spans.is_empty() {
            return Ok(());
        }
        let count = u64::try_from(spans.len()).unwrap_or(u64::MAX);
        let request = self.request(encode_traces(spans, &self.options));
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
            parse_export_response(response.body()).map_or(0, |p| p.rejected_spans)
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
        "otlp_traces"
    }

    fn stats(&self) -> ExporterStats {
        let state = self.lock();
        ExporterStats::new(state.sent, state.rejected, state.failed)
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use std::sync::Arc;

    use super::OtlpTraceExporter;
    use crate::{Endpoint, EndpointOptions, RecordingTransport};

    #[test]
    fn the_request_takes_the_encoded_body_without_a_copy() {
        let endpoint =
            Endpoint::parse("https://otel.example.com", &EndpointOptions::default()).unwrap();
        let exporter = OtlpTraceExporter::builder(endpoint, Arc::new(RecordingTransport::new()))
            .build()
            .unwrap();
        let bytes = b"{}".to_vec();
        let pointer = bytes.as_ptr();
        let request = exporter.request(bytes);
        assert_eq!(request.body().as_ptr(), pointer);
    }
}
