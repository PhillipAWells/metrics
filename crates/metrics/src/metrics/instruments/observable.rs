//! Observable instruments.
//!
//! An observable instrument owns a callback that reports its current values. The callback runs only
//! when the registry collects, under panic containment and a time budget judged after it returns.

use std::cell::Cell as FlagCell;
use std::collections::BTreeSet;
use std::fmt;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pawells_core::clock::Clock;

use super::{InstrumentBuilder, Meter, Shared, Spec};
use crate::attributes::Attributes;
use crate::diagnostics::Reason;
use crate::error::TelemetryError;
use crate::metrics::aggregation::Cell;
use crate::metrics::descriptor::{InstrumentKind, ValueType};
use crate::metrics::registry::Collect;
use crate::metrics::snapshot::{GaugePoint, NumberValue, Point, SumPoint};

/// Default time budget of one callback run.
const DEFAULT_BUDGET: Duration = Duration::from_secs(1);

thread_local! {
    /// True while this thread runs an observable callback.
    static IN_CALLBACK: FlagCell<bool> = const { FlagCell::new(false) };
}

/// Marks the thread as running a callback and restores the previous mark on drop.
struct CallbackGuard {
    previous: bool,
}

impl CallbackGuard {
    fn enter() -> Self {
        let previous = IN_CALLBACK.with(|flag| flag.replace(true));
        Self { previous }
    }
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        IN_CALLBACK.with(|flag| flag.set(self.previous));
    }
}

/// Receives the observations of one callback run.
///
/// Observations are buffered and applied only when the callback returns in time without panicking.
/// `Debug` prints the number of observations, never an attribute.
#[derive(Default)]
pub struct Observer {
    observations: Vec<(Attributes, f64)>,
}

impl Observer {
    /// Reports `value` for the series `attrs`.
    ///
    /// Label rules, limits, redaction and the series limit are those of every instrument. Within one
    /// run an observable gauge keeps the last value of a series and an observable counter adds the
    /// values of a series, so series folded into the overflow series report their total.
    pub fn observe(&mut self, value: f64, attrs: &Attributes) {
        self.observations.push((attrs.clone(), value));
    }
}

impl fmt::Debug for Observer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Observer")
            .field("observations", &self.observations.len())
            .finish()
    }
}

/// State of one observed series: the value, and the collection that last reported it.
#[derive(Debug)]
pub(crate) struct ObservedCell {
    start: u64,
    bits: AtomicU64,
    epoch: AtomicU64,
}

impl ObservedCell {
    fn new(start_time_unix_nano: u64) -> Self {
        Self {
            start: start_time_unix_nano,
            bits: AtomicU64::new(0.0_f64.to_bits()),
            epoch: AtomicU64::new(0),
        }
    }

    fn value(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::Relaxed))
    }
}

impl Cell for ObservedCell {
    fn start_time_unix_nano(&self) -> u64 {
        self.start
    }
}

type Callback = Box<dyn Fn(&mut Observer) + Send + Sync>;

/// Shared state of an observable instrument.
struct Inner {
    shared: Arc<Shared<ObservedCell>>,
    clock: Arc<dyn Clock + Send + Sync>,
    callback: Callback,
    budget_nanos: u64,
    monotonic: bool,
    /// Serialises runs and reads; the callback never runs twice at once.
    run: Mutex<()>,
    /// Number of the last successful run; a series is reported while its epoch equals it.
    epoch: AtomicU64,
}

impl Inner {
    fn points(&self, time_unix_nano: u64) -> Vec<Point> {
        let reentrant = IN_CALLBACK.with(FlagCell::get);
        let _lock = if reentrant {
            None
        } else {
            let lock = self.run.lock().unwrap_or_else(PoisonError::into_inner);
            self.refresh();
            Some(lock)
        };
        let epoch = self.epoch.load(Ordering::Acquire);
        self.shared
            .entries()
            .into_iter()
            .filter(|(_, cell)| cell.epoch.load(Ordering::Relaxed) == epoch)
            .map(|(attrs, cell)| self.point(attrs, &cell, time_unix_nano))
            .collect()
    }

    fn point(&self, attrs: Attributes, cell: &ObservedCell, time_unix_nano: u64) -> Point {
        let value = NumberValue::Float(cell.value());
        if self.monotonic {
            SumPoint::new(attrs, cell.start, time_unix_nano, true, value).into()
        } else {
            GaugePoint::new(attrs, cell.start, time_unix_nano, value).into()
        }
    }

    /// Runs the callback once and applies its observations when it succeeded in time.
    fn refresh(&self) {
        let mut observer = Observer::default();
        let before = self.clock.monotonic_nanos();
        let outcome = {
            let _guard = CallbackGuard::enter();
            catch_unwind(AssertUnwindSafe(|| (self.callback)(&mut observer)))
        };
        let after = self.clock.monotonic_nanos();
        let panicked = outcome.is_err();
        drop(outcome);
        if panicked {
            self.shared.record_drop(Reason::CallbackPanic, 1);
            return;
        }
        if after.saturating_sub(before) > self.budget_nanos {
            self.shared.record_drop(Reason::CallbackTimeout, 1);
            return;
        }
        self.commit(observer);
    }

    /// Applies the observations of a successful run and evicts every series it did not report.
    ///
    /// Series the run does not report are removed before the observations are applied, so their
    /// places under the series limit go to the live series. The overflow series is kept while
    /// the run applies, and removed afterwards when nothing folded into it. A removed series that
    /// is reported again later gets a fresh cell with a new start time.
    fn commit(&self, observer: Observer) {
        let next = self.epoch.load(Ordering::Relaxed).wrapping_add(1);
        let mut observed: Vec<(Attributes, f64)> = Vec::with_capacity(observer.observations.len());
        for (attrs, value) in observer.observations {
            if self.monotonic && !(value.is_finite() && value >= 0.0) {
                self.shared.record_drop(Reason::InvalidValue, 1);
                continue;
            }
            let key = self.shared.key(&attrs).into_owned();
            observed.push((key, value));
        }
        let live: BTreeSet<&Attributes> = observed.iter().map(|(key, _)| key).collect();
        self.shared
            .retain(|attrs, _| live.contains(attrs) || self.shared.is_overflow(attrs));
        for (key, value) in &observed {
            let cell = self.shared.cell_for_key(key);
            let seen = cell.epoch.swap(next, Ordering::Relaxed) == next;
            let stored = if self.monotonic && seen {
                cell.value() + value
            } else {
                *value
            };
            cell.bits.store(stored.to_bits(), Ordering::Relaxed);
        }
        self.epoch.store(next, Ordering::Release);
        self.shared
            .retain(|_, cell| cell.epoch.load(Ordering::Relaxed) == next);
    }
}

macro_rules! observable_handle {
    ($(#[$meta:meta])* $name:ident, $label:literal) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            inner: Arc<Inner>,
        }

        impl Collect for $name {
            fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
                self.inner.points(time_unix_nano)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct($label)
                    .field("name", &self.inner.shared.name())
                    .finish()
            }
        }
    };
}

observable_handle! {
    /// A gauge whose values come from a callback that runs at collection.
    ///
    /// The handle is `Clone + Send + Sync` and only identifies the instrument: the callback runs when
    /// the registry collects, never on a timer. A collection reports the series the last successful
    /// run observed, as `f64`. When a run panics or exceeds its budget the observations are discarded
    /// and the previous values stay in place. `Debug` prints the name only.
    ObservableGauge, "ObservableGauge"
}

observable_handle! {
    /// A monotonic sum whose cumulative values come from a callback that runs at collection.
    ///
    /// Values are reported as given: a decrease between collections is passed through, never
    /// clamped, so the callback must report a cumulative total. A negative or non-finite observation
    /// is dropped and counted `invalid_value`. Otherwise as [`ObservableGauge`]. `Debug` prints the
    /// name only.
    ObservableCounter, "ObservableCounter"
}

/// Builds an observable instrument from a [`Meter`].
///
/// Same methods as [`InstrumentBuilder`] without buckets, plus the callback time budget. When the
/// name is already registered with an identical descriptor `build` returns the existing instrument
/// and keeps its callback; this one is dropped. `Debug` prints the instrument name only.
#[must_use]
pub struct ObservableBuilder<I> {
    meter: Meter,
    spec: Spec,
    callback: Callback,
    budget: Duration,
    _instrument: PhantomData<fn() -> I>,
}

impl<I> ObservableBuilder<I> {
    /// Sets the description.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.spec.description = description.into();
        self
    }

    /// Sets the unit (UCUM, such as `s`, `By` or `1`).
    pub fn unit(mut self, unit: impl Into<String>) -> Self {
        self.spec.unit = unit.into();
        self
    }

    /// Declares label names; may be called more than once.
    pub fn label_names(mut self, names: &[&str]) -> Self {
        self.spec
            .labels
            .extend(names.iter().map(|name| (*name).to_owned()));
        self
    }

    /// Sets the most series this instrument keeps before folding into the overflow series.
    pub fn series_limit(mut self, limit: usize) -> Self {
        self.spec.series_limit = limit;
        self
    }

    /// Sets the callback time budget (default one second).
    ///
    /// Time is read from the injected clock's monotonic reading before the callback and after it
    /// returns; a run that took longer is discarded and counted `callback_timeout`. Nothing interrupts a callback that does not return.
    pub fn callback_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    fn register<T>(
        self,
        kind: InstrumentKind,
        wrap: impl FnOnce(Arc<Inner>) -> T,
    ) -> Result<T, TelemetryError>
    where
        T: Collect + Clone + Send + Sync + 'static,
    {
        let Self {
            meter,
            spec,
            callback,
            budget,
            ..
        } = self;
        let monotonic = kind.is_monotonic();
        let budget_nanos = u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX);
        let clock = Arc::clone(meter.core.clock());
        meter.register_cells(&spec, kind, ValueType::Float, ObservedCell::new, |shared| {
            wrap(Arc::new(Inner {
                shared,
                clock,
                callback,
                budget_nanos,
                monotonic,
                run: Mutex::new(()),
                epoch: AtomicU64::new(0),
            }))
        })
    }
}

impl ObservableBuilder<ObservableGauge> {
    /// Validates the descriptor and registers the gauge.
    ///
    /// # Errors
    ///
    /// - `InvalidName`, `InvalidLabel`: the name, a label or the unit break the descriptor rules.
    /// - `ConflictingDescriptor`: the name is registered with a different descriptor.
    /// - `LimitExceeded`: the registry holds the maximum number of descriptors.
    pub fn build(self) -> Result<ObservableGauge, TelemetryError> {
        self.register(InstrumentKind::ObservableGauge, |inner| ObservableGauge {
            inner,
        })
    }
}

impl ObservableBuilder<ObservableCounter> {
    /// Validates the descriptor and registers the counter.
    ///
    /// # Errors
    ///
    /// As [`ObservableBuilder::<ObservableGauge>::build`](ObservableBuilder::build).
    pub fn build(self) -> Result<ObservableCounter, TelemetryError> {
        self.register(InstrumentKind::ObservableCounter, |inner| {
            ObservableCounter { inner }
        })
    }
}

impl<I> fmt::Debug for ObservableBuilder<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObservableBuilder")
            .field("name", &self.spec.name)
            .finish()
    }
}

impl Meter {
    /// An observable gauge named `name` whose values `callback` reports at each collection.
    ///
    /// The callback must not block: it runs on the collecting thread. A panic is contained and
    /// counted `callback_panic`; a run longer than the budget is counted `callback_timeout`. A
    /// callback that triggers a collection itself is not run again by that nested collection.
    pub fn observable_gauge(
        &self,
        name: &str,
        callback: impl Fn(&mut Observer) + Send + Sync + 'static,
    ) -> ObservableBuilder<ObservableGauge> {
        self.observable(name, callback)
    }

    /// An observable counter named `name` whose cumulative values `callback` reports at each
    /// collection. Otherwise as [`observable_gauge`](Self::observable_gauge).
    pub fn observable_counter(
        &self,
        name: &str,
        callback: impl Fn(&mut Observer) + Send + Sync + 'static,
    ) -> ObservableBuilder<ObservableCounter> {
        self.observable(name, callback)
    }

    fn observable<I>(
        &self,
        name: &str,
        callback: impl Fn(&mut Observer) + Send + Sync + 'static,
    ) -> ObservableBuilder<I> {
        let InstrumentBuilder { meter, spec, .. } = self.builder::<I>(name);
        ObservableBuilder {
            meter,
            spec,
            callback: Box::new(callback),
            budget: DEFAULT_BUDGET,
            _instrument: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{Key, Value};
    use crate::diagnostics::{DropCounters, Signal};
    use crate::metrics::instruments::MeterCore;
    use crate::metrics::snapshot::Family;
    use pawells_core::clock::ManualClock;
    use std::sync::atomic::AtomicI64;

    struct Fixture {
        meter: Meter,
        core: Arc<MeterCore>,
        drops: Arc<DropCounters>,
        clock: Arc<ManualClock>,
    }

    fn fixture() -> Fixture {
        let clock = Arc::new(ManualClock::new(1_000));
        let drops = Arc::new(DropCounters::new());
        let core = Arc::new(MeterCore::new(clock.clone(), Arc::clone(&drops)));
        Fixture {
            meter: Meter::new("test", Arc::clone(&core)),
            core,
            drops,
            clock,
        }
    }

    fn attrs(pairs: &[(&str, &str)]) -> Attributes {
        Attributes::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (Key::new(*k).expect("key"), Value::from(*v))),
        )
    }

    fn dropped(f: &Fixture, reason: Reason) -> u64 {
        f.drops.snapshot().count(Signal::Metrics, reason)
    }

    fn family(f: &Fixture, name: &str) -> Family {
        f.core
            .registry()
            .collect()
            .into_iter()
            .find(|fam| fam.descriptor().name() == name)
            .expect("family")
    }

    fn values(fam: &Family) -> Vec<(Attributes, f64)> {
        fam.points()
            .iter()
            .map(|p| {
                let v = match p {
                    Point::Gauge(g) => g.value().as_f64(),
                    Point::Sum(s) => s.value().as_f64(),
                    other => panic!("unexpected {other:?}"),
                };
                (p.attributes().clone(), v)
            })
            .collect()
    }

    #[test]
    fn handles_are_send_sync_clone() {
        fn check<T: Send + Sync + Clone + 'static>() {}
        check::<ObservableGauge>();
        check::<ObservableCounter>();
        fn send_sync<T: Send + Sync>() {}
        send_sync::<ObservableBuilder<ObservableGauge>>();
        send_sync::<Observer>();
    }

    #[test]
    fn callback_runs_only_at_collection() {
        let f = fixture();
        let runs = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&runs);
        let _g = f
            .meter
            .observable_gauge("depth", move |o| {
                r.fetch_add(1, Ordering::Relaxed);
                o.observe(3.5, &Attributes::new());
            })
            .build()
            .expect("build");
        assert_eq!(runs.load(Ordering::Relaxed), 0);
        let fam = family(&f, "depth");
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        assert_eq!(values(&fam), vec![(Attributes::new(), 3.5)]);
        assert!(matches!(fam.points().first(), Some(Point::Gauge(_))));
        family(&f, "depth");
        assert_eq!(runs.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn gauge_reports_only_series_of_the_last_run() {
        let f = fixture();
        let round = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&round);
        f.meter
            .observable_gauge("temp", move |o| {
                if r.fetch_add(1, Ordering::Relaxed) == 0 {
                    o.observe(1.0, &attrs(&[("room", "a")]));
                    o.observe(2.0, &attrs(&[("room", "b")]));
                } else {
                    o.observe(5.0, &attrs(&[("room", "b")]));
                }
            })
            .label_names(&["room"])
            .build()
            .expect("build");
        assert_eq!(
            values(&family(&f, "temp")),
            vec![
                (attrs(&[("room", "a")]), 1.0),
                (attrs(&[("room", "b")]), 2.0)
            ]
        );
        assert_eq!(
            values(&family(&f, "temp")),
            vec![(attrs(&[("room", "b")]), 5.0)]
        );
    }

    #[test]
    fn counter_passes_decrease_through_and_marks_monotonic() {
        let f = fixture();
        let next = Arc::new(AtomicI64::new(10));
        let n = Arc::clone(&next);
        f.meter
            .observable_counter("cpu", move |o| {
                o.observe(n.load(Ordering::Relaxed) as f64, &Attributes::new());
            })
            .build()
            .expect("build");
        let fam = family(&f, "cpu");
        let Some(Point::Sum(sum)) = fam.points().first() else {
            panic!("sum");
        };
        assert!(sum.is_monotonic());
        assert_eq!(values(&fam)[0].1, 10.0);
        next.store(4, Ordering::Relaxed);
        assert_eq!(values(&family(&f, "cpu"))[0].1, 4.0);
    }

    #[test]
    fn counter_drops_invalid_observations() {
        let f = fixture();
        f.meter
            .observable_counter("c", |o| {
                o.observe(-1.0, &Attributes::new());
                o.observe(f64::NAN, &Attributes::new());
                o.observe(2.0, &Attributes::new());
            })
            .build()
            .expect("build");
        assert_eq!(values(&family(&f, "c"))[0].1, 2.0);
        assert_eq!(dropped(&f, Reason::InvalidValue), 2);
    }

    #[test]
    fn panicking_callback_is_contained_and_counted() {
        let f = fixture();
        let boom = Arc::new(AtomicI64::new(0));
        let b = Arc::clone(&boom);
        f.meter
            .observable_gauge("g", move |o| {
                if b.load(Ordering::Relaxed) == 0 {
                    o.observe(1.0, &Attributes::new());
                } else {
                    o.observe(9.0, &Attributes::new());
                    panic!("callback failure");
                }
            })
            .build()
            .expect("build");
        assert_eq!(values(&family(&f, "g"))[0].1, 1.0);
        boom.store(1, Ordering::Relaxed);
        // Observations of the panicking run are discarded; the previous value stays.
        assert_eq!(values(&family(&f, "g"))[0].1, 1.0);
        assert_eq!(dropped(&f, Reason::CallbackPanic), 1);
        assert_eq!(dropped(&f, Reason::CallbackTimeout), 0);
        assert!(!IN_CALLBACK.with(FlagCell::get));
    }

    #[test]
    fn slow_callback_is_discarded_and_counted() {
        let f = fixture();
        let clock = Arc::clone(&f.clock);
        let slow = Arc::new(AtomicI64::new(0));
        let s = Arc::clone(&slow);
        f.meter
            .observable_gauge("g", move |o| {
                o.observe(7.0, &Attributes::new());
                clock.advance(Duration::from_millis(
                    s.load(Ordering::Relaxed).unsigned_abs(),
                ));
            })
            .build()
            .expect("build");
        slow.store(1_000, Ordering::Relaxed);
        // Exactly the budget is in time.
        assert_eq!(values(&family(&f, "g")).len(), 1);
        assert_eq!(dropped(&f, Reason::CallbackTimeout), 0);
        slow.store(1_001, Ordering::Relaxed);
        let fam = family(&f, "g");
        assert_eq!(dropped(&f, Reason::CallbackTimeout), 1);
        // The previous run stays in place.
        assert_eq!(values(&fam).len(), 1);
    }

    #[test]
    fn slow_first_run_reports_nothing() {
        let f = fixture();
        let clock = Arc::clone(&f.clock);
        f.meter
            .observable_gauge("g", move |o| {
                o.observe(7.0, &Attributes::new());
                clock.advance(Duration::from_millis(50));
            })
            .callback_budget(Duration::from_millis(10))
            .build()
            .expect("build");
        assert!(family(&f, "g").points().is_empty());
        assert_eq!(dropped(&f, Reason::CallbackTimeout), 1);
    }

    #[test]
    fn reentrant_collect_is_skipped() {
        let f = fixture();
        let core = Arc::clone(&f.core);
        let runs = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&runs);
        f.meter
            .observable_gauge("g", move |o| {
                r.fetch_add(1, Ordering::Relaxed);
                let nested = core.registry().collect();
                o.observe(
                    f64::from(u32::try_from(nested.len()).expect("len")),
                    &Attributes::new(),
                );
            })
            .build()
            .expect("build");
        let fam = family(&f, "g");
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        assert_eq!(values(&fam)[0].1, 1.0);
        assert_eq!(dropped(&f, Reason::CallbackPanic), 0);
    }

    #[test]
    fn reregistration_keeps_the_first_callback() {
        let f = fixture();
        let a = f
            .meter
            .observable_gauge("g", |o| o.observe(1.0, &Attributes::new()))
            .build()
            .expect("first");
        let b = f
            .meter
            .observable_gauge("g", |o| o.observe(2.0, &Attributes::new()))
            .build()
            .expect("second");
        assert!(Arc::ptr_eq(&a.inner, &b.inner));
        assert_eq!(values(&family(&f, "g"))[0].1, 1.0);
        assert_eq!(f.core.registry().len(), 1);
        let conflict = f
            .meter
            .observable_counter("g", |_| {})
            .build()
            .expect_err("kind differs");
        assert_eq!(conflict, TelemetryError::ConflictingDescriptor);
    }

    #[test]
    fn cardinality_folds_into_the_overflow_series() {
        let f = fixture();
        f.meter
            .observable_counter("c", |o| {
                for room in ["a", "b", "c", "d"] {
                    o.observe(1.0, &attrs(&[("room", room)]));
                }
            })
            .label_names(&["room"])
            .series_limit(2)
            .build()
            .expect("build");
        let fam = family(&f, "c");
        let got = values(&fam);
        assert_eq!(got.len(), 3);
        assert_eq!(dropped(&f, Reason::Cardinality), 2);
        // The folded series report their total.
        let total: f64 = got.iter().map(|(_, v)| v).sum();
        assert_eq!(total, 4.0);
        assert!(got.iter().any(|(_, v)| *v == 2.0));
    }

    fn series(handle: &Arc<Inner>) -> Vec<Attributes> {
        handle
            .shared
            .entries()
            .into_iter()
            .map(|(a, _)| a)
            .collect()
    }

    fn is_overflow(a: &Attributes) -> bool {
        a.get(crate::metrics::descriptor::OVERFLOW_LABEL) == Some(&Value::Bool(true))
    }

    #[test]
    fn churning_series_are_evicted_and_never_fold() {
        let f = fixture();
        let run = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&run);
        let g = f
            .meter
            .observable_gauge("g", move |o| {
                // Two fresh series per run: exactly the limit.
                let n = r.fetch_add(1, Ordering::Relaxed);
                for k in 0..2 {
                    let id = (n * 2 + k).to_string();
                    o.observe(1.0, &attrs(&[("id", id.as_str())]));
                }
            })
            .label_names(&["id"])
            .series_limit(2)
            .build()
            .expect("build");
        for n in 0..6_i64 {
            let got = values(&family(&f, "g"));
            let want: Vec<(Attributes, f64)> = (0..2)
                .map(|k| ((n * 2 + k).to_string(), 1.0))
                .map(|(id, v)| (attrs(&[("id", id.as_str())]), v))
                .collect();
            assert_eq!(got, want, "run {n}");
            // Stale series are gone from the map, not only hidden.
            assert_eq!(
                series(&g.inner),
                want.into_iter().map(|(a, _)| a).collect::<Vec<_>>()
            );
        }
        assert_eq!(dropped(&f, Reason::Cardinality), 0);
    }

    #[test]
    fn an_unused_overflow_series_is_evicted() {
        let f = fixture();
        let run = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&run);
        let g = f
            .meter
            .observable_counter("c", move |o| {
                if r.fetch_add(1, Ordering::Relaxed) == 0 {
                    o.observe(1.0, &attrs(&[("room", "a")]));
                    o.observe(2.0, &attrs(&[("room", "b")]));
                } else {
                    o.observe(3.0, &attrs(&[("room", "c")]));
                }
            })
            .label_names(&["room"])
            .series_limit(1)
            .build()
            .expect("build");
        family(&f, "c");
        assert_eq!(dropped(&f, Reason::Cardinality), 1);
        assert!(series(&g.inner).iter().any(is_overflow));
        let got = values(&family(&f, "c"));
        assert_eq!(got, vec![(attrs(&[("room", "c")]), 3.0)]);
        assert_eq!(series(&g.inner), vec![attrs(&[("room", "c")])]);
        assert_eq!(dropped(&f, Reason::Cardinality), 1);
    }

    #[test]
    fn failed_runs_do_not_evict() {
        let f = fixture();
        let clock = Arc::clone(&f.clock);
        let mode = Arc::new(AtomicI64::new(0));
        let m = Arc::clone(&mode);
        let g = f
            .meter
            .observable_gauge("g", move |o| match m.load(Ordering::Relaxed) {
                0 => o.observe(1.0, &attrs(&[("room", "a")])),
                1 => {
                    o.observe(2.0, &attrs(&[("room", "b")]));
                    panic!("callback failure");
                }
                _ => {
                    o.observe(2.0, &attrs(&[("room", "b")]));
                    clock.advance(Duration::from_secs(2));
                }
            })
            .label_names(&["room"])
            .build()
            .expect("build");
        let first = vec![(attrs(&[("room", "a")]), 1.0)];
        assert_eq!(values(&family(&f, "g")), first);
        mode.store(1, Ordering::Relaxed);
        assert_eq!(values(&family(&f, "g")), first);
        mode.store(2, Ordering::Relaxed);
        assert_eq!(values(&family(&f, "g")), first);
        assert_eq!(dropped(&f, Reason::CallbackPanic), 1);
        assert_eq!(dropped(&f, Reason::CallbackTimeout), 1);
        assert_eq!(series(&g.inner), vec![attrs(&[("room", "a")])]);
    }

    #[test]
    fn a_returning_counter_series_starts_afresh() {
        let f = fixture();
        let run = Arc::new(AtomicI64::new(0));
        let r = Arc::clone(&run);
        f.meter
            .observable_counter("c", move |o| {
                let room = if r.fetch_add(1, Ordering::Relaxed) == 1 {
                    "b"
                } else {
                    "a"
                };
                o.observe(5.0, &attrs(&[("room", room)]));
            })
            .label_names(&["room"])
            .build()
            .expect("build");
        let start = |fam: &Family| match fam.points().first() {
            Some(Point::Sum(s)) => s.start_time_unix_nano(),
            other => panic!("unexpected {other:?}"),
        };
        let first = family(&f, "c");
        assert_eq!(start(&first), 1_000);
        f.clock.advance(Duration::from_nanos(500));
        let second = family(&f, "c");
        assert_eq!(values(&second), vec![(attrs(&[("room", "b")]), 5.0)]);
        assert_eq!(start(&second), 1_500);
        f.clock.advance(Duration::from_nanos(500));
        // `a` was evicted by the second run, so it returns with a new start time.
        let third = family(&f, "c");
        assert_eq!(values(&third), vec![(attrs(&[("room", "a")]), 5.0)]);
        assert_eq!(start(&third), 2_000);
    }

    #[test]
    fn unknown_labels_are_dropped_and_counted() {
        let f = fixture();
        f.meter
            .observable_gauge("g", |o| {
                o.observe(1.0, &attrs(&[("room", "a"), ("extra", "x")]));
            })
            .label_names(&["room"])
            .build()
            .expect("build");
        assert_eq!(values(&family(&f, "g"))[0].0, attrs(&[("room", "a")]));
        assert_eq!(dropped(&f, Reason::UnknownLabel), 1);
    }

    #[test]
    fn debug_prints_names_only() {
        let f = fixture();
        let g = f
            .meter
            .observable_gauge("g", |_| {})
            .build()
            .expect("build");
        assert!(format!("{g:?}").contains("\"g\""));
        let mut o = Observer::default();
        o.observe(1.0, &attrs(&[("room", "secret-room")]));
        assert!(!format!("{o:?}").contains("secret-room"));
        let b = f.meter.observable_counter("c", |_| {});
        assert!(!format!("{b:?}").contains("callback"));
    }
}
