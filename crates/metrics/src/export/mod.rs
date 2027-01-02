//! Exporter traits and the in-memory exporter.
//!
//! A [`MetricExporter`] receives cumulative [`MetricSnapshot`]s and is flushed and shut down with
//! a bounded timeout. The traits are sans-io and synchronous: the exporter decides what to do
//! with a snapshot and the caller (the `Telemetry` handle) decides when. [`ExportError`] is
//! value-free, so no error text can carry caller data, and the per-exporter reports print counts
//! only.

use std::fmt;
use std::time::Duration;

use thiserror::Error;

use crate::MetricSnapshot;

#[cfg(feature = "otlp")]
pub(crate) mod http_common;
#[cfg(feature = "otlp")]
mod otlp_metrics;
#[cfg(feature = "otlp")]
mod otlp_traces;
mod queue;
mod retry;
#[cfg(feature = "otlp")]
mod secret;
pub(crate) mod sender;
mod span;
#[cfg(feature = "testing")]
mod span_memory;

#[cfg(feature = "testing")]
mod memory;
mod transport;

#[cfg(feature = "testing")]
pub use memory::*;
#[cfg(feature = "otlp")]
pub use otlp_metrics::*;
#[cfg(feature = "otlp")]
pub use otlp_traces::*;
pub use queue::*;
pub use retry::*;
#[cfg(feature = "otlp")]
pub use secret::*;
pub use span::*;
#[cfg(feature = "testing")]
pub use span_memory::*;
pub use transport::*;

/// Why an export, flush or shutdown failed.
///
/// The enum is value-free: it carries no payload text, endpoint or secret.
///
/// # Examples
///
/// ```
/// use pawells_metrics::ExportError;
/// use std::time::Duration;
///
/// let err = ExportError::Retryable { after: Some(Duration::from_secs(2)) };
/// assert!(err.is_retryable());
/// assert!(!ExportError::Permanent.is_retryable());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ExportError {
    /// A transient failure; the caller may retry after the suggested delay.
    #[error("export failed, retryable")]
    Retryable {
        /// The delay the exporter asks for, when it knows one.
        after: Option<Duration>,
    },
    /// A failure that retrying cannot fix.
    #[error("export failed permanently")]
    Permanent,
    /// The operation did not finish within its time budget.
    #[error("export timed out")]
    Timeout,
    /// The exporter was already shut down.
    #[error("exporter is shut down")]
    Shutdown,
}

impl ExportError {
    /// Whether retrying the same batch can succeed (`Retryable` and `Timeout`).
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, ExportError::Retryable { .. } | ExportError::Timeout)
    }
}

/// Receives metric snapshots.
///
/// Implementations are shared across threads. `export` is called with a cumulative snapshot;
/// `force_flush` and `shutdown` receive the time budget the caller allows. `shutdown` must be
/// idempotent: a second call returns `Ok(())`. A call that cannot finish in its budget returns
/// [`ExportError::Timeout`].
pub trait MetricExporter: Send + Sync {
    /// Exports one snapshot.
    ///
    /// # Errors
    ///
    /// Returns an [`ExportError`] when the snapshot was not accepted.
    fn export(&self, snapshot: &MetricSnapshot) -> Result<(), ExportError>;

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

    /// A short stable name for reports; the default is `"exporter"`.
    fn name(&self) -> &str {
        "exporter"
    }
}

/// An exporter that accepts and discards every snapshot.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{MetricExporter, NullExporter};
/// use std::time::Duration;
///
/// let exporter = NullExporter;
/// assert!(exporter.force_flush(Duration::from_secs(1)).is_ok());
/// assert_eq!(exporter.name(), "null");
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NullExporter;

impl MetricExporter for NullExporter {
    fn export(&self, _snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        Ok(())
    }

    fn name(&self) -> &str {
        "null"
    }
}

/// The outcome of a flush or shutdown for one exporter.
///
/// `Debug` prints the counts only, never the exporter name.
///
/// # Examples
///
/// ```
/// use pawells_metrics::ExporterReport;
///
/// let report = ExporterReport::new("memory", 3, 1, 0);
/// assert_eq!(report.name(), "memory");
/// assert_eq!(report.exported(), 3);
/// assert_eq!(report.dropped(), 1);
/// assert_eq!(report.timed_out(), 0);
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExporterReport {
    name: String,
    exported: u64,
    dropped: u64,
    timed_out: u64,
}

impl ExporterReport {
    /// A report for the exporter called `name`.
    #[must_use]
    pub fn new(name: impl Into<String>, exported: u64, dropped: u64, timed_out: u64) -> Self {
        Self {
            name: name.into(),
            exported,
            dropped,
            timed_out,
        }
    }

    /// The exporter's [`MetricExporter::name`].
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Snapshots delivered.
    #[must_use]
    pub const fn exported(&self) -> u64 {
        self.exported
    }

    /// Snapshots that were dropped (rejected, evicted or failed).
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Operations that ran out of their time budget.
    #[must_use]
    pub const fn timed_out(&self) -> u64 {
        self.timed_out
    }
}

impl fmt::Debug for ExporterReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExporterReport")
            .field("exported", &self.exported)
            .field("dropped", &self.dropped)
            .field("timed_out", &self.timed_out)
            .finish()
    }
}

macro_rules! report_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Default, PartialEq, Eq)]
        #[non_exhaustive]
        pub struct $name {
            exporters: Vec<ExporterReport>,
        }

        impl $name {
            /// A report listing `exporters` in the given order.
            #[must_use]
            pub fn new(exporters: Vec<ExporterReport>) -> Self {
                Self { exporters }
            }

            /// The per-exporter outcomes.
            #[must_use]
            pub fn exporters(&self) -> &[ExporterReport] {
                &self.exporters
            }

            /// The sum of `exported` over every exporter (saturating).
            #[must_use]
            pub fn exported(&self) -> u64 {
                self.exporters
                    .iter()
                    .fold(0_u64, |acc, e| acc.saturating_add(e.exported))
            }

            /// The sum of `dropped` over every exporter (saturating).
            #[must_use]
            pub fn dropped(&self) -> u64 {
                self.exporters
                    .iter()
                    .fold(0_u64, |acc, e| acc.saturating_add(e.dropped))
            }

            /// The sum of `timed_out` over every exporter (saturating).
            #[must_use]
            pub fn timed_out(&self) -> u64 {
                self.exporters
                    .iter()
                    .fold(0_u64, |acc, e| acc.saturating_add(e.timed_out))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("exporters", &self.exporters.len())
                    .field("exported", &self.exported())
                    .field("dropped", &self.dropped())
                    .field("timed_out", &self.timed_out())
                    .finish()
            }
        }
    };
}

report_type!(
    /// The outcome of `force_flush`, one [`ExporterReport`] per exporter.
    ///
    /// `Debug` prints counts only.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{ExporterReport, FlushReport};
    ///
    /// let report = FlushReport::new(vec![ExporterReport::new("a", 2, 0, 0)]);
    /// assert_eq!(report.exported(), 2);
    /// assert_eq!(report.exporters().len(), 1);
    /// ```
    FlushReport
);

report_type!(
    /// The outcome of `shutdown`, one [`ExporterReport`] per exporter.
    ///
    /// `Debug` prints counts only.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{ExporterReport, ShutdownReport};
    ///
    /// let report = ShutdownReport::new(vec![ExporterReport::new("a", 0, 1, 1)]);
    /// assert_eq!(report.dropped(), 1);
    /// assert_eq!(report.timed_out(), 1);
    /// ```
    ShutdownReport
);
