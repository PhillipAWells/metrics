//! Flush, shutdown and global install of a `Telemetry` handle.
//!
//! Flush and shutdown run on the calling thread and never sleep; the only thread they touch is
//! the sender thread of a `span_sender` lane (feature `http`), which they stop but never start.
//! Deadlines are judged on the injected monotonic clock after an exporter call returns, so an
//! exporter that overruns is reported as timed out but cannot be interrupted. Every exporter
//! call is wrapped in `catch_unwind` and its result discarded after being counted. On a metric
//! exporter and a flush-only span lane a `Retryable` result counts as dropped (no retry); a
//! sender lane retries inside its own `LaneSender`.
//!
//! With a periodic reader (feature `http`, `TelemetryBuilder::periodic_reader`) shutdown signals
//! its thread first; the thread is joined with the other sender threads when the handle drops.
//!
//! Metric exporters and span lanes share one deadline per call: metric exporters first, then the
//! span lanes in registration order (see `Inner::flush_spans` in `telemetry.rs`).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::sync::{OnceLock, PoisonError};
use std::time::Duration;

use pawells_core::clock::Clock;

use crate::diagnostics::{Reason, Signal};
use crate::error::TelemetryError;
use crate::export::{ExportError, ExporterReport, FlushReport, MetricExporter, ShutdownReport};
use crate::metrics::MetricSnapshot;
use crate::telemetry::{DROP_FLUSH_BOUND, Inner, Telemetry};

static GLOBAL: OnceLock<Telemetry> = OnceLock::new();

/// The result of one guarded exporter call (`export`, `force_flush` or `shutdown`).
#[derive(Clone, Copy)]
pub(crate) enum StepOutcome {
    Done,
    Dropped(Reason),
    TimedOut,
}

impl StepOutcome {
    /// The diagnostic reason to record for a failed step; `None` when the step succeeded.
    /// A timeout is recorded as `ExportFailed`.
    pub(crate) fn failure(self) -> Option<Reason> {
        match self {
            Self::Done => None,
            Self::Dropped(reason) => Some(reason),
            Self::TimedOut => Some(Reason::ExportFailed),
        }
    }
}

/// What follows the export of the final data.
#[derive(Clone, Copy)]
pub(crate) enum Finish {
    Flush,
    Shutdown,
}

/// The kind of exporter a guarded call serves. It decides how a failure is reported.
#[derive(Clone, Copy)]
pub(crate) enum Lane {
    /// A metric exporter: every failed step is `export_failed`, `Shutdown` included.
    Metric,
    /// A span lane: a call refused because the exporter is shut down is `rejected`.
    Span,
}

impl Lane {
    /// The diagnostic reason of a failed call on this lane. A panic, a timeout and every other
    /// error is `ExportFailed`; on a span lane `ExportError::Shutdown` is `Rejected`.
    pub(crate) fn failure_reason(self, error: &ExportError) -> Reason {
        match (self, error) {
            (Self::Span, ExportError::Shutdown) => Reason::Rejected,
            _ => Reason::ExportFailed,
        }
    }
}

/// Runs one exporter call with panic containment and the deadline check. It records nothing.
pub(crate) fn guard(
    clock: &dyn Clock,
    deadline: u64,
    lane: Lane,
    call: impl FnOnce() -> Result<(), ExportError>,
) -> StepOutcome {
    if clock.monotonic_nanos() > deadline {
        return StepOutcome::TimedOut;
    }
    match catch_unwind(AssertUnwindSafe(call)) {
        Err(payload) => {
            // A payload whose destructor panics must not escape either.
            let _ = catch_unwind(AssertUnwindSafe(move || drop(payload)));
            StepOutcome::Dropped(Reason::ExportFailed)
        }
        Ok(Err(ExportError::Timeout)) => StepOutcome::TimedOut,
        Ok(Err(error)) => StepOutcome::Dropped(lane.failure_reason(&error)),
        Ok(Ok(())) if clock.monotonic_nanos() > deadline => StepOutcome::TimedOut,
        Ok(Ok(())) => StepOutcome::Done,
    }
}

fn deadline_after(inner: &Inner, timeout: Duration) -> u64 {
    let wide = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
    inner.core.clock().monotonic_nanos().saturating_add(wide)
}

fn remaining(inner: &Inner, deadline: u64) -> Duration {
    Duration::from_nanos(deadline.saturating_sub(inner.core.clock().monotonic_nanos()))
}

/// Runs one metric exporter call through [`guard`] and records a failure as `export_failed` or
/// `rejected`.
fn guarded(
    inner: &Inner,
    deadline: u64,
    call: impl FnOnce() -> Result<(), ExportError>,
) -> StepOutcome {
    let outcome = guard(inner.core.clock().as_ref(), deadline, Lane::Metric, call);
    if let Some(reason) = outcome.failure() {
        inner.core.drops().record(Signal::Metrics, reason, 1);
    }
    outcome
}

fn exporter_name(exporter: &dyn MetricExporter) -> String {
    catch_unwind(AssertUnwindSafe(|| exporter.name().to_owned()))
        .unwrap_or_else(|_| String::from("exporter"))
}

/// Exports `snapshot` to every exporter, then flushes or shuts each down.
fn deliver(
    inner: &Inner,
    snapshot: &MetricSnapshot,
    deadline: u64,
    finish: Finish,
) -> Vec<ExporterReport> {
    inner
        .exporters
        .iter()
        .map(|exporter| {
            let (mut exported, mut dropped, mut timed_out) = (0_u64, 0_u64, 0_u64);
            let mut tally = |outcome: StepOutcome, counts_export: bool| match outcome {
                StepOutcome::Done => exported += u64::from(counts_export),
                StepOutcome::Dropped(_) => dropped += 1,
                StepOutcome::TimedOut => timed_out += 1,
            };
            tally(guarded(inner, deadline, || exporter.export(snapshot)), true);
            let left = remaining(inner, deadline);
            let outcome = match finish {
                Finish::Flush => guarded(inner, deadline, || exporter.force_flush(left)),
                Finish::Shutdown => guarded(inner, deadline, || exporter.shutdown(left)),
            };
            tally(outcome, false);
            ExporterReport::new(
                exporter_name(exporter.as_ref()),
                exported,
                dropped,
                timed_out,
            )
        })
        .collect()
}

/// Metric exporters: collects once and delivers, or nothing when there is no metric exporter
/// (the observables then do not run).
fn deliver_metrics(inner: &Inner, deadline: u64, finish: Finish) -> Vec<ExporterReport> {
    if inner.exporters.is_empty() {
        return Vec::new();
    }
    let snapshot = inner.collect();
    deliver(inner, &snapshot, deadline, finish)
}

/// One periodic push (feature `http`): collects once and exports the snapshot to the metric
/// exporters at `targets` (indices into the handle's exporters), without flushing them. Returns
/// the failures; it records nothing, so the caller decides between a retry and a drop.
#[cfg(feature = "http")]
pub(crate) fn periodic_push(
    inner: &Inner,
    targets: &[usize],
    bound: Duration,
) -> Vec<(usize, ExportError)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let deadline = deadline_after(inner, bound);
    let snapshot = inner.collect();
    targets
        .iter()
        .filter_map(|&index| {
            let exporter = inner.exporters.get(index)?;
            let failure = std::cell::Cell::new(None);
            let outcome = guard(inner.core.clock().as_ref(), deadline, Lane::Metric, || {
                let result = exporter.export(&snapshot);
                if let Err(error) = result {
                    failure.set(Some(error));
                }
                result
            });
            match outcome {
                StepOutcome::Done => None,
                StepOutcome::TimedOut => Some((index, ExportError::Timeout)),
                StepOutcome::Dropped(_) => {
                    Some((index, failure.take().unwrap_or(ExportError::Permanent)))
                }
            }
        })
        .collect()
}

/// Every exporter reported as having dropped the snapshot without being called.
fn refused(inner: &Inner) -> Vec<ExporterReport> {
    inner
        .exporters
        .iter()
        .map(|e| ExporterReport::new(exporter_name(e.as_ref()), 0, 1, 0))
        .collect()
}

fn flush_inner(inner: &Inner, timeout: Duration) -> FlushReport {
    if inner.exporters.is_empty() && inner.span_lane_count() == 0 {
        return FlushReport::default();
    }
    if inner.closed.load(Ordering::SeqCst) {
        let mut reports = refused(inner);
        reports.extend(inner.span_refusals());
        return FlushReport::new(reports);
    }
    let deadline = deadline_after(inner, timeout);
    let mut reports = deliver_metrics(inner, deadline, Finish::Flush);
    reports.extend(inner.flush_spans(deadline, Finish::Flush));
    FlushReport::new(reports)
}

fn shutdown_inner(inner: &Inner, timeout: Duration) -> ShutdownReport {
    // Held for the whole shutdown, so a concurrent second call waits and returns the first report.
    let mut slot = inner
        .shutdown_report
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(report) = slot.as_ref() {
        return report.clone();
    }
    inner.closed.store(true, Ordering::SeqCst);
    #[cfg(feature = "http")]
    inner.signal_reader();
    let deadline = deadline_after(inner, timeout);
    let mut reports = deliver_metrics(inner, deadline, Finish::Shutdown);
    reports.extend(inner.flush_spans(deadline, Finish::Shutdown));
    let report = ShutdownReport::new(reports);
    *slot = Some(report.clone());
    report
}

/// Flushes when the last handle goes away without a shutdown, then closes the handle so that a
/// span still ending through a tracer is refused and counted. Never panics.
pub(crate) fn flush_on_drop(inner: &Inner) {
    if inner.closed.load(Ordering::SeqCst) {
        return;
    }
    #[cfg(feature = "http")]
    let started = inner.core.clock().monotonic_nanos();
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _ = flush_inner(inner, DROP_FLUSH_BOUND);
    }));
    inner.closed.store(true, Ordering::SeqCst);
    #[cfg(feature = "http")]
    {
        let spent =
            Duration::from_nanos(inner.core.clock().monotonic_nanos().saturating_sub(started));
        let _ = catch_unwind(AssertUnwindSafe(|| {
            inner.stop_senders(DROP_FLUSH_BOUND.saturating_sub(spent));
        }));
    }
}

impl Telemetry {
    /// Collects once and exports the snapshot to every metric exporter, then asks each to flush;
    /// then drains every span lane into its span exporter and asks each to flush.
    ///
    /// The deadline (`timeout` on the injected monotonic clock) is shared by all of them and is
    /// judged after each exporter call returns: a call that returns past it, or with
    /// [`ExportError::Timeout`], counts as `timed_out`; an exporter reached after the deadline is
    /// skipped and counts as `timed_out`. A panic, a `Retryable`, a `Permanent` or a `Shutdown`
    /// result counts as `dropped` (no retry). Every failure is also recorded in the diagnostics
    /// (`export_failed`; on a span lane `Shutdown` is `rejected`). After [`shutdown`](Self::shutdown)
    /// nothing is exported and each exporter reports one drop. With no exporter at all (pull
    /// only) the report is empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{NullExporter, Resource, Telemetry, TelemetryError};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .exporter(Arc::new(NullExporter))
    ///     .build()?;
    /// let report = telemetry.force_flush(Duration::from_secs(1));
    /// assert_eq!(report.exported(), 1);
    /// assert_eq!(report.dropped(), 0);
    /// # Ok::<(), TelemetryError>(())
    /// ```
    #[must_use]
    pub fn force_flush(&self, timeout: Duration) -> FlushReport {
        flush_inner(&self.inner, timeout)
    }

    /// Does a final collect and export, shuts every metric exporter down, then drains the span
    /// lanes and shuts every span exporter down; stops accepting exports and span ends.
    ///
    /// Idempotent: a later call (from any clone or thread) returns the first report unchanged.
    /// Deadlines and failures are counted as in [`force_flush`](Self::force_flush). Recording
    /// after shutdown never panics or blocks; the values stay readable through
    /// [`collect`](Self::collect). A span that ends after shutdown begins is dropped and counted
    /// as `traces` / `rejected` in the diagnostics.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{NullExporter, Resource, Telemetry, TelemetryError};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .exporter(Arc::new(NullExporter))
    ///     .build()?;
    /// let first = telemetry.shutdown(Duration::from_secs(1));
    /// assert_eq!(telemetry.shutdown(Duration::from_secs(1)), first);
    /// # Ok::<(), TelemetryError>(())
    /// ```
    pub fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        shutdown_inner(&self.inner, timeout)
    }

    /// Installs this handle as the process-global one.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::AlreadyInstalled`] when a handle is already installed; the argument is
    /// dropped (and flushed like any last handle).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Resource, Telemetry, TelemetryError};
    ///
    /// let make = || -> Result<Telemetry, TelemetryError> {
    ///     Telemetry::builder(Resource::builder("svc").build()?)
    ///         .clock(Arc::new(ManualClock::new(0)))
    ///         .metrics_pull(true)
    ///         .build()
    /// };
    /// make()?.install_global()?;
    /// assert!(Telemetry::global().is_some());
    /// assert_eq!(make()?.install_global(), Err(TelemetryError::AlreadyInstalled));
    /// # Ok::<(), TelemetryError>(())
    /// ```
    pub fn install_global(self) -> Result<(), TelemetryError> {
        GLOBAL
            .set(self)
            .map_err(|_| TelemetryError::AlreadyInstalled)
    }

    /// The handle installed with [`install_global`](Self::install_global), if any.
    #[must_use]
    pub fn global() -> Option<&'static Telemetry> {
        GLOBAL.get()
    }
}

/// Shuts a [`Telemetry`] down when dropped.
///
/// Hold it for the life of the program. Dropping it calls [`Telemetry::shutdown`] with its bound
/// (default [`ShutdownGuard::DEFAULT_BOUND`], 5 s); a panic inside is contained, and an earlier
/// explicit `shutdown` makes the drop return the first report without doing anything. `Debug`
/// prints the bound only.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::{NullExporter, Resource, ShutdownGuard, Telemetry, TelemetryError};
///
/// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
///     .clock(Arc::new(ManualClock::new(0)))
///     .exporter(Arc::new(NullExporter))
///     .build()?;
/// {
///     let _guard = ShutdownGuard::new(telemetry.clone());
/// }
/// assert_eq!(telemetry.shutdown(ShutdownGuard::DEFAULT_BOUND).exporters().len(), 1);
/// # Ok::<(), TelemetryError>(())
/// ```
pub struct ShutdownGuard {
    telemetry: Telemetry,
    bound: Duration,
}

impl ShutdownGuard {
    /// The default shutdown bound.
    pub const DEFAULT_BOUND: Duration = Duration::from_secs(5);

    /// A guard that shuts `telemetry` down within [`Self::DEFAULT_BOUND`] on drop.
    #[must_use]
    pub fn new(telemetry: Telemetry) -> Self {
        Self {
            telemetry,
            bound: Self::DEFAULT_BOUND,
        }
    }

    /// Replaces the shutdown bound.
    #[must_use]
    pub fn with_bound(mut self, bound: Duration) -> Self {
        self.bound = bound;
        self
    }

    /// The guarded handle.
    #[must_use]
    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = self.telemetry.shutdown(self.bound);
        }));
    }
}

impl std::fmt::Debug for ShutdownGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownGuard")
            .field("bound", &self.bound)
            .finish_non_exhaustive()
    }
}
