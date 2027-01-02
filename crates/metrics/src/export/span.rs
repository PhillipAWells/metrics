//! Span exporter contract.
//!
//! A [`SpanExporter`] receives batches of finished [`SpanData`]. Like the metric exporter it is
//! synchronous and sans-io: the exporter decides what to do with a batch and the caller decides
//! when. Failures are value-free [`ExportError`]s.

use std::time::Duration;

use super::ExportError;
use crate::SpanData;

/// Receives finished spans.
///
/// Implementations are shared across threads. `force_flush` and `shutdown` receive the time
/// budget the caller allows; a call that cannot finish in it returns [`ExportError::Timeout`].
/// `shutdown` must be idempotent: a second call returns `Ok(())`.
pub trait SpanExporter: Send + Sync {
    /// Exports one batch of spans.
    ///
    /// # Errors
    ///
    /// Returns an [`ExportError`] when the batch was not accepted.
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError>;

    /// Delivers everything already accepted, within `timeout`.
    ///
    /// # Errors
    ///
    /// Returns an [`ExportError`] when delivery failed or the budget ran out.
    fn force_flush(&self, timeout: Duration) -> Result<(), ExportError>;

    /// Flushes and releases the exporter, within `timeout`. Idempotent.
    ///
    /// # Errors
    ///
    /// Returns an [`ExportError`] when the final flush failed or the budget ran out.
    fn shutdown(&self, timeout: Duration) -> Result<(), ExportError>;

    /// A short stable name for reports; the default is `"span_exporter"`.
    fn name(&self) -> &str {
        "span_exporter"
    }

    /// Counters of what the exporter has done; the default is all zeros.
    fn stats(&self) -> ExporterStats {
        ExporterStats::default()
    }
}

/// Counts of spans an exporter has sent, rejected and failed.
///
/// Counters are `u64` and saturate. `Debug` prints the three counts.
///
/// # Examples
///
/// ```
/// use pawells_metrics::ExporterStats;
///
/// let stats = ExporterStats::new(3, 1, 2);
/// assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (3, 1, 2));
/// assert_eq!(ExporterStats::default().sent(), 0);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExporterStats {
    sent: u64,
    rejected: u64,
    failed: u64,
}

impl ExporterStats {
    /// Stats with the given counts.
    #[must_use]
    pub const fn new(sent: u64, rejected: u64, failed: u64) -> Self {
        Self {
            sent,
            rejected,
            failed,
        }
    }

    /// Spans delivered.
    #[must_use]
    pub const fn sent(&self) -> u64 {
        self.sent
    }

    /// Spans the exporter refused (for example when full).
    #[must_use]
    pub const fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Spans lost to an export failure.
    #[must_use]
    pub const fn failed(&self) -> u64 {
        self.failed
    }
}

/// A span exporter that accepts and discards every batch.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{NullSpanExporter, SpanExporter};
/// use std::time::Duration;
///
/// let exporter = NullSpanExporter;
/// assert!(exporter.export(&[]).is_ok());
/// assert!(exporter.shutdown(Duration::from_secs(1)).is_ok());
/// assert_eq!(exporter.name(), "null_span");
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NullSpanExporter;

impl SpanExporter for NullSpanExporter {
    fn export(&self, _spans: &[SpanData]) -> Result<(), ExportError> {
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn name(&self) -> &str {
        "null_span"
    }
}
