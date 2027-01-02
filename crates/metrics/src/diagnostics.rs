//! Drop accounting and diagnostics snapshots.
//!
//! Telemetry never fails the caller: a record that cannot be kept (unknown label, invalid value,
//! limit hit, cardinality overflow, a failing callback or export) is counted here by
//! [`Signal`] and [`Reason`]. [`Diagnostics`] is an owned snapshot of those counts and a
//! [`DiagnosticHandler`] may observe each drop synchronously. The module has no logging
//! dependency, so reporting a drop can never feed back into the telemetry pipeline.

use std::cell::Cell;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The telemetry signal a drop belongs to.
///
/// Variants are ordered as declared; [`Diagnostics`] entries sort by `(signal, reason)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Signal {
    /// Metric instruments.
    Metrics,
    /// Spans.
    Traces,
}

impl Signal {
    /// Every signal, in sort order.
    pub const ALL: [Signal; 2] = [Signal::Metrics, Signal::Traces];

    /// The stable lowercase name used as the `signal` label value.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::Signal;
    ///
    /// assert_eq!(Signal::Metrics.as_str(), "metrics");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Signal::Metrics => "metrics",
            Signal::Traces => "traces",
        }
    }

    const fn index(self) -> usize {
        match self {
            Signal::Metrics => 0,
            Signal::Traces => 1,
        }
    }
}

/// Why a record was dropped.
///
/// Variants are ordered as declared; [`Diagnostics`] entries sort by `(signal, reason)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Reason {
    /// A label key the instrument does not declare.
    UnknownLabel,
    /// A value that cannot be recorded (negative or non-finite counter increment, `NaN`).
    InvalidValue,
    /// An attribute limit (count, key, value or list length) was exceeded.
    Limits,
    /// The series limit was reached and the record folded into the overflow series.
    Cardinality,
    /// An observable callback panicked.
    CallbackPanic,
    /// An observable callback exceeded its time budget.
    CallbackTimeout,
    /// An exporter failed.
    ExportFailed,
    /// A bounded queue was full and the record was discarded.
    QueueFull,
    /// A record or batch was refused (by a sampler, limit or downstream consumer).
    Rejected,
    /// A circuit breaker was open and the operation was skipped.
    CircuitOpen,
}

impl Reason {
    /// Every reason, in sort order.
    pub const ALL: [Reason; 10] = [
        Reason::UnknownLabel,
        Reason::InvalidValue,
        Reason::Limits,
        Reason::Cardinality,
        Reason::CallbackPanic,
        Reason::CallbackTimeout,
        Reason::ExportFailed,
        Reason::QueueFull,
        Reason::Rejected,
        Reason::CircuitOpen,
    ];

    /// The stable snake_case name used as the `reason` label value.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::Reason;
    ///
    /// assert_eq!(Reason::UnknownLabel.as_str(), "unknown_label");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Reason::UnknownLabel => "unknown_label",
            Reason::InvalidValue => "invalid_value",
            Reason::Limits => "limits",
            Reason::Cardinality => "cardinality",
            Reason::CallbackPanic => "callback_panic",
            Reason::CallbackTimeout => "callback_timeout",
            Reason::ExportFailed => "export_failed",
            Reason::QueueFull => "queue_full",
            Reason::Rejected => "rejected",
            Reason::CircuitOpen => "circuit_open",
        }
    }

    const fn index(self) -> usize {
        match self {
            Reason::UnknownLabel => 0,
            Reason::InvalidValue => 1,
            Reason::Limits => 2,
            Reason::Cardinality => 3,
            Reason::CallbackPanic => 4,
            Reason::CallbackTimeout => 5,
            Reason::ExportFailed => 6,
            Reason::QueueFull => 7,
            Reason::Rejected => 8,
            Reason::CircuitOpen => 9,
        }
    }
}

/// One non-zero drop count of a [`Diagnostics`] snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DiagnosticEntry {
    signal: Signal,
    reason: Reason,
    count: u64,
}

impl DiagnosticEntry {
    /// The signal the drops belong to.
    #[must_use]
    pub const fn signal(&self) -> Signal {
        self.signal
    }

    /// Why the records were dropped.
    #[must_use]
    pub const fn reason(&self) -> Reason {
        self.reason
    }

    /// How many records were dropped (saturates at `u64::MAX`).
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }
}

/// An owned snapshot of the drop counts.
///
/// Only non-zero counts are listed, sorted by `(signal, reason)`. `Debug` prints names and counts
/// only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Diagnostics;
///
/// let empty = Diagnostics::default();
/// assert_eq!(empty.total(), 0);
/// assert!(empty.entries().is_empty());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diagnostics {
    entries: Vec<DiagnosticEntry>,
}

impl Diagnostics {
    /// The non-zero entries, sorted by `(signal, reason)`.
    #[must_use]
    pub fn entries(&self) -> &[DiagnosticEntry] {
        &self.entries
    }

    /// The count for one `(signal, reason)` pair; zero when nothing was dropped.
    #[must_use]
    pub fn count(&self, signal: Signal, reason: Reason) -> u64 {
        self.entries
            .iter()
            .find(|e| e.signal == signal && e.reason == reason)
            .map_or(0, |e| e.count)
    }

    /// The sum of every count, saturating at `u64::MAX`.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.entries
            .iter()
            .fold(0_u64, |acc, e| acc.saturating_add(e.count))
    }
}

/// Observes drops synchronously, on the thread that recorded them. Usually that is the recording
/// or flushing thread; drops raised inside a `span_sender` lane (retry, circuit breaker,
/// exporter failure on the thread) run the handler on that lane's `pawells-metrics-traces` thread.
///
/// The handler must be cheap and must not block. A panic in it is contained and a drop recorded
/// from inside it is counted but does not call the handler again.
pub trait DiagnosticHandler: Send + Sync {
    /// Called after `count` records of `signal` were dropped for `reason`.
    fn on_drop(&self, signal: Signal, reason: Reason, count: u64);
}

const SIGNAL_COUNT: usize = Signal::ALL.len();
const REASON_COUNT: usize = Reason::ALL.len();
const SLOTS: usize = SIGNAL_COUNT * REASON_COUNT;

thread_local! {
    static IN_HANDLER: Cell<bool> = const { Cell::new(false) };
}

/// Lock-free drop counters shared by the registry, aggregation and exporters.
pub(crate) struct DropCounters {
    slots: [AtomicU64; SLOTS],
    handler: Option<Arc<dyn DiagnosticHandler>>,
}

impl DropCounters {
    /// Counters with no handler.
    pub(crate) fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicU64::new(0)),
            handler: None,
        }
    }

    /// Counters that also report each drop to `handler`.
    pub(crate) fn with_handler(handler: Arc<dyn DiagnosticHandler>) -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicU64::new(0)),
            handler: Some(handler),
        }
    }

    /// Adds `n` to the `(signal, reason)` count, saturating, then notifies the handler.
    ///
    /// Never blocks or allocates and never panics.
    pub(crate) fn record(&self, signal: Signal, reason: Reason, n: u64) {
        if n == 0 {
            return;
        }
        let slot = signal.index() * REASON_COUNT + reason.index();
        if let Some(cell) = self.slots.get(slot) {
            cell.update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.saturating_add(n)
            });
        }
        let Some(handler) = self.handler.as_deref() else {
            return;
        };
        if IN_HANDLER.with(|g| g.replace(true)) {
            return;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| handler.on_drop(signal, reason, n)));
        IN_HANDLER.with(|g| g.set(false));
    }

    /// An owned snapshot of the non-zero counts, sorted by `(signal, reason)`.
    pub(crate) fn snapshot(&self) -> Diagnostics {
        let mut entries = Vec::new();
        for signal in Signal::ALL {
            for reason in Reason::ALL {
                let slot = signal.index() * REASON_COUNT + reason.index();
                let count = self
                    .slots
                    .get(slot)
                    .map_or(0, |c| c.load(Ordering::Relaxed));
                if count > 0 {
                    entries.push(DiagnosticEntry {
                        signal,
                        reason,
                        count,
                    });
                }
            }
        }
        Diagnostics { entries }
    }
}

impl fmt::Debug for DropCounters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DropCounters")
            .field("total", &self.snapshot().total())
            .field("handler", &self.handler.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Recorder {
        calls: AtomicUsize,
    }

    impl DiagnosticHandler for Recorder {
        fn on_drop(&self, _: Signal, _: Reason, count: u64) {
            self.calls
                .fetch_add(usize::try_from(count).unwrap_or(0), Ordering::Relaxed);
        }
    }

    struct Panicker;

    impl DiagnosticHandler for Panicker {
        fn on_drop(&self, _: Signal, _: Reason, _: u64) {
            panic!("handler failure");
        }
    }

    struct Reentrant {
        counters: std::sync::OnceLock<Arc<DropCounters>>,
        calls: AtomicUsize,
    }

    impl DiagnosticHandler for Reentrant {
        fn on_drop(&self, _: Signal, _: Reason, _: u64) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Some(c) = self.counters.get() {
                c.record(Signal::Metrics, Reason::ExportFailed, 1);
            }
        }
    }

    #[test]
    fn counts_and_sorts() {
        let c = DropCounters::new();
        c.record(Signal::Traces, Reason::Limits, 2);
        c.record(Signal::Metrics, Reason::ExportFailed, 1);
        c.record(Signal::Metrics, Reason::UnknownLabel, 3);
        c.record(Signal::Metrics, Reason::UnknownLabel, 0);
        let d = c.snapshot();
        let keys: Vec<_> = d
            .entries()
            .iter()
            .map(|e| (e.signal(), e.reason()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (Signal::Metrics, Reason::UnknownLabel),
                (Signal::Metrics, Reason::ExportFailed),
                (Signal::Traces, Reason::Limits),
            ]
        );
        assert_eq!(d.count(Signal::Metrics, Reason::UnknownLabel), 3);
        assert_eq!(d.count(Signal::Traces, Reason::UnknownLabel), 0);
        assert_eq!(d.total(), 6);
    }

    #[test]
    fn saturates() {
        let c = DropCounters::new();
        c.record(Signal::Metrics, Reason::Cardinality, u64::MAX);
        c.record(Signal::Metrics, Reason::Cardinality, 5);
        assert_eq!(
            c.snapshot().count(Signal::Metrics, Reason::Cardinality),
            u64::MAX
        );
    }

    #[test]
    fn handler_is_invoked() {
        let h = Arc::new(Recorder {
            calls: AtomicUsize::new(0),
        });
        let c = DropCounters::with_handler(h.clone());
        c.record(Signal::Metrics, Reason::Limits, 4);
        assert_eq!(h.calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn handler_panic_is_contained_and_guard_resets() {
        let c = DropCounters::with_handler(Arc::new(Panicker));
        c.record(Signal::Metrics, Reason::Limits, 1);
        c.record(Signal::Metrics, Reason::Limits, 1);
        assert_eq!(c.snapshot().count(Signal::Metrics, Reason::Limits), 2);
        assert!(!IN_HANDLER.with(Cell::get));
    }

    #[test]
    fn record_inside_handler_does_not_recurse() {
        let h = Arc::new(Reentrant {
            counters: std::sync::OnceLock::new(),
            calls: AtomicUsize::new(0),
        });
        let c = Arc::new(DropCounters::with_handler(h.clone()));
        assert!(h.counters.set(c.clone()).is_ok());
        c.record(Signal::Metrics, Reason::Limits, 1);
        assert_eq!(h.calls.load(Ordering::Relaxed), 1);
        let d = c.snapshot();
        assert_eq!(d.count(Signal::Metrics, Reason::Limits), 1);
        assert_eq!(d.count(Signal::Metrics, Reason::ExportFailed), 1);
    }

    #[test]
    fn concurrent_records_are_exact() {
        let c = Arc::new(DropCounters::new());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        c.record(Signal::Metrics, Reason::InvalidValue, 1);
                    }
                })
            })
            .collect();
        for t in threads {
            assert!(t.join().is_ok());
        }
        assert_eq!(
            c.snapshot().count(Signal::Metrics, Reason::InvalidValue),
            160_000
        );
    }

    #[test]
    fn diagnostics_entries_sort_by_signal_then_reason() {
        let c = DropCounters::new();
        c.record(Signal::Traces, Reason::QueueFull, 1);
        c.record(Signal::Metrics, Reason::CircuitOpen, 1);
        c.record(Signal::Metrics, Reason::Rejected, 1);
        c.record(Signal::Metrics, Reason::ExportFailed, 1);
        c.record(Signal::Traces, Reason::UnknownLabel, 1);
        let keys: Vec<_> = c
            .snapshot()
            .entries()
            .iter()
            .map(|e| (e.signal(), e.reason()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (Signal::Metrics, Reason::ExportFailed),
                (Signal::Metrics, Reason::Rejected),
                (Signal::Metrics, Reason::CircuitOpen),
                (Signal::Traces, Reason::UnknownLabel),
                (Signal::Traces, Reason::QueueFull),
            ]
        );
    }

    #[test]
    fn records_for_new_reasons_are_counted_exactly() {
        let c = Arc::new(DropCounters::new());
        let reasons = [Reason::QueueFull, Reason::Rejected, Reason::CircuitOpen];
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        for reason in reasons {
                            c.record(Signal::Traces, reason, 1);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            assert!(t.join().is_ok());
        }
        let d = c.snapshot();
        for reason in reasons {
            assert_eq!(d.count(Signal::Traces, reason), 160_000);
        }
        assert_eq!(d.total(), 480_000);
    }

    #[test]
    fn debug_prints_counts_only() {
        let c = DropCounters::new();
        c.record(Signal::Metrics, Reason::Limits, 2);
        let text = format!("{:?}", c.snapshot());
        assert!(text.contains("count: 2"));
        assert!(format!("{c:?}").contains("total: 2"));
    }
}
