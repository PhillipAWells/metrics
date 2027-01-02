//! Histogram and timer.
//!
//! A [`Histogram`] counts recorded values into buckets with inclusive upper bounds and keeps their
//! sum. Each series holds its state under one mutex, so a snapshot always sees a bucket total equal
//! to the count. A [`Timer`] records an elapsed time in seconds, measured on the injected clock.

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::{InstrumentBuilder, Meter, Shared, sealed};
use crate::attributes::Attributes;
use crate::diagnostics::Reason;
use crate::error::TelemetryError;
use crate::metrics::aggregation::Cell;
use crate::metrics::descriptor::{DEFAULT_BUCKETS, InstrumentKind, ValueType};
use crate::metrics::exemplar::ExemplarReservoir;
use crate::metrics::registry::Collect;
use crate::metrics::snapshot::{HistogramPoint, Point};

/// Mutable state of one series.
struct State {
    /// `bounds.len() + 1` bucket counts; the last is the overflow bucket.
    counts: Vec<u64>,
    sum: f64,
}

/// Bucket counts and sum of one series, behind one mutex.
struct HistogramCell {
    start: u64,
    bounds: Arc<[f64]>,
    state: Mutex<State>,
    exemplars: ExemplarReservoir,
}

impl HistogramCell {
    fn new(start_time_unix_nano: u64, bounds: Arc<[f64]>, exemplars: ExemplarReservoir) -> Self {
        let counts = vec![0; bounds.len().saturating_add(1)];
        Self {
            start: start_time_unix_nano,
            bounds,
            state: Mutex::new(State { counts, sum: 0.0 }),
            exemplars,
        }
    }

    /// Counts `value` (not `NaN`) into the first bucket whose upper bound is at least `value`.
    ///
    /// A non-finite value is counted but left out of the sum, which stays finite. Returns the index
    /// of the bucket the value fell in.
    fn record(&self, value: f64) -> usize {
        let index = self.bounds.partition_point(|bound| *bound < value);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = state.counts.get_mut(index) {
            *count = count.saturating_add(1);
        }
        if value.is_finite() {
            state.sum += value;
        }
        index
    }

    /// Bucket counts, sum and their total, taken under the lock.
    fn read(&self) -> (Vec<u64>, f64, u64) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let count = state
            .counts
            .iter()
            .fold(0_u64, |total, n| total.saturating_add(*n));
        (state.counts.clone(), state.sum, count)
    }
}

impl Cell for HistogramCell {
    fn start_time_unix_nano(&self) -> u64 {
        self.start
    }
}

/// A distribution of recorded values over buckets.
///
/// Bucket upper bounds are inclusive (`le`): a value equal to a bound falls in that bound's bucket,
/// and a value above every bound (`+Inf` included) falls in the last bucket. Bounds are those set
/// with `InstrumentBuilder::buckets` or, by default, `[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5,
/// 1, 2.5, 5, 10]` (seconds). `NaN` is dropped and counted `invalid_value`; negative values are
/// recorded. A non-finite value is counted in its bucket but left out of the sum. Clone is cheap and
/// every clone records into the same series. `Debug` prints the name only.
#[derive(Clone)]
pub struct Histogram {
    shared: Arc<Shared<HistogramCell>>,
}

impl Histogram {
    /// Records `value` in the series for `attrs`.
    pub fn record(&self, value: f64, attrs: &Attributes) {
        if value.is_nan() {
            self.shared.record_drop(Reason::InvalidValue, 1);
            return;
        }
        let cell = self.shared.cell(attrs);
        let bucket = cell.record(value);
        self.shared.capture(&cell.exemplars, bucket, value, || {
            self.shared.filtered(attrs)
        });
    }

    /// Resolves the series for `attrs` once; the handle then records without a map lookup.
    ///
    /// A series that folds into the overflow series counts one `cardinality` drop at bind time.
    /// Bound handles are the scalable path for a hot series recorded from many threads: they skip
    /// the instrument's shared map lock (the series' own bucket lock remains).
    pub fn bind(&self, attrs: &Attributes) -> BoundHistogram {
        BoundHistogram {
            shared: Arc::clone(&self.shared),
            cell: self.shared.cell(attrs),
            filtered: Arc::new(self.shared.filtered(attrs).into_owned()),
        }
    }

    /// Starts a [`Timer`] for the series of `attrs`; the series is resolved now.
    pub fn start_timer(&self, attrs: &Attributes) -> Timer {
        self.bind(attrs).start_timer()
    }
}

impl Collect for Histogram {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        self.shared
            .entries()
            .into_iter()
            .filter_map(|(attrs, cell)| {
                let (counts, sum, count) = cell.read();
                // The bounds are validated at registration, so the point is rejected only when
                // the bucket counts overflow `u64` (the checked sum overflows, while `count` is
                // saturated). The series is then left out of the snapshot and counted
                // `invalid_value`.
                let point = HistogramPoint::new(
                    attrs,
                    cell.start_time_unix_nano(),
                    time_unix_nano,
                    Arc::clone(&cell.bounds),
                    counts,
                    sum,
                    count,
                );
                match point {
                    Ok(point) => {
                        let exemplars = cell.exemplars.snapshot().into_iter().map(|(_, e)| e);
                        Some(Point::from(point.with_exemplars(exemplars.collect())))
                    }
                    Err(_) => {
                        self.shared.record_drop(Reason::InvalidValue, 1);
                        None
                    }
                }
            })
            .collect()
    }
}

impl sealed::Create for Histogram {
    fn create(meter: &Meter, spec: sealed::Spec) -> Result<Self, TelemetryError> {
        let bounds: Arc<[f64]> = match &spec.buckets {
            Some(custom) => Arc::from(custom.as_slice()),
            None => Arc::from(DEFAULT_BUCKETS.as_slice()),
        };
        meter.register_cells(
            &spec,
            InstrumentKind::Histogram,
            ValueType::Float,
            {
                let reservoirs = meter.core.reservoirs();
                let slots = bounds.len().saturating_add(1);
                move |start| HistogramCell::new(start, Arc::clone(&bounds), reservoirs(slots))
            },
            |shared| Histogram { shared },
        )
    }
}

impl fmt::Debug for Histogram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Histogram")
            .field("name", &self.shared.name())
            .finish()
    }
}

impl Meter {
    /// A histogram named `name`.
    ///
    /// Describe it with the builder methods (`buckets` sets the bounds) and finish with `build`.
    pub fn histogram(&self, name: &str) -> InstrumentBuilder<Histogram> {
        self.builder::<Histogram>(name)
    }
}

/// A [`Histogram`] bound to one series. Clone is cheap; `Debug` prints the name only.
#[derive(Clone)]
pub struct BoundHistogram {
    shared: Arc<Shared<HistogramCell>>,
    cell: Arc<HistogramCell>,
    filtered: Arc<Attributes>,
}

impl BoundHistogram {
    /// Records `value` in the bound series; `NaN` is dropped and counted `invalid_value`.
    pub fn record(&self, value: f64) {
        if value.is_nan() {
            self.shared.record_drop(Reason::InvalidValue, 1);
        } else {
            let bucket = self.cell.record(value);
            self.shared
                .capture(&self.cell.exemplars, bucket, value, || {
                    Cow::Borrowed(&*self.filtered)
                });
        }
    }

    /// Starts a [`Timer`] that records into the bound series.
    pub fn start_timer(&self) -> Timer {
        Timer {
            bound: self.clone(),
            start: self.shared.core.clock().monotonic_nanos(),
            armed: true,
        }
    }
}

impl fmt::Debug for BoundHistogram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundHistogram")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// Measures an elapsed time in seconds on the injected monotonic clock and records it in a
/// histogram series.
///
/// The elapsed time is recorded once: by [`stop`](Self::stop) or, if the timer is dropped first, on
/// drop. [`cancel`](Self::cancel) records nothing. `Debug` prints the histogram name only.
#[must_use = "a timer records when stopped or dropped"]
pub struct Timer {
    bound: BoundHistogram,
    start: u64,
    armed: bool,
}

impl Timer {
    /// Records the elapsed seconds and returns them.
    pub fn stop(mut self) -> f64 {
        self.finish()
    }

    /// Discards the timer without recording.
    pub fn cancel(mut self) {
        self.armed = false;
    }

    fn finish(&mut self) -> f64 {
        let now = self.bound.shared.core.clock().monotonic_nanos();
        let seconds = Duration::from_nanos(now.saturating_sub(self.start)).as_secs_f64();
        if self.armed {
            self.armed = false;
            self.bound.record(seconds);
        }
        seconds
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if self.armed {
            self.finish();
        }
    }
}

impl fmt::Debug for Timer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Timer")
            .field("name", &self.bound.shared.name())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::MeterCore;
    use super::*;
    use crate::attributes::{Key, Value};
    use crate::diagnostics::{DropCounters, Signal};
    use crate::metrics::snapshot::Family;
    use pawells_core::clock::ManualClock;
    use pawells_core::testing::XorShift;
    use std::thread;

    const THREADS: u64 = 8;
    const PER_THREAD: u64 = 5_000;

    struct Fixture {
        meter: Meter,
        drops: Arc<DropCounters>,
        core: Arc<MeterCore>,
        clock: Arc<ManualClock>,
    }

    fn fixture() -> Fixture {
        let clock = Arc::new(ManualClock::new(1_000));
        let drops = Arc::new(DropCounters::new());
        let core = Arc::new(MeterCore::new(clock.clone(), Arc::clone(&drops)));
        Fixture {
            meter: Meter::new("test", Arc::clone(&core)),
            drops,
            core,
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
            .expect("family exists")
    }

    fn hist(point: &Point) -> &HistogramPoint {
        match point {
            Point::Histogram(p) => p,
            other => panic!("not a histogram: {other:?}"),
        }
    }

    fn only(fam: &Family) -> &HistogramPoint {
        assert_eq!(fam.points().len(), 1);
        hist(fam.points().first().expect("point"))
    }

    #[test]
    fn handles_are_send_sync_clone() {
        fn check<T: Send + Sync + Clone + 'static>() {}
        check::<Histogram>();
        check::<BoundHistogram>();
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Timer>();
        send_sync::<InstrumentBuilder<Histogram>>();
    }

    #[test]
    fn boundary_values_fall_in_the_bucket_of_their_upper_bound() {
        let f = fixture();
        let h = f
            .meter
            .histogram("lat")
            .buckets(&[1.0, 2.0, 5.0])
            .build()
            .expect("build");
        let none = Attributes::new();
        for v in [
            0.5,
            1.0,
            1.5,
            2.0,
            5.0,
            6.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            h.record(v, &none);
        }
        let fam = family(&f, "lat");
        let p = only(&fam);
        assert_eq!(p.bounds(), &[1.0, 2.0, 5.0]);
        assert_eq!(p.bucket_counts(), &[3, 2, 1, 2]);
        assert_eq!(p.count(), 8);
        assert_eq!(p.sum(), 16.0);
        assert_eq!(p.start_time_unix_nano(), 1_000);
        assert_eq!(dropped(&f, Reason::InvalidValue), 0);
    }

    #[test]
    fn overflowing_series_is_dropped_and_counted_while_others_stay() {
        let f = fixture();
        let h = f
            .meter
            .histogram("lat")
            .label_names(&["k"])
            .buckets(&[1.0])
            .build()
            .expect("build");
        h.record(0.5, &attrs(&[("k", "ok")]));
        let bad = h.shared.cell(&attrs(&[("k", "bad")]));
        {
            let mut state = bad.state.lock().expect("lock");
            state.counts = vec![u64::MAX, 1];
        }
        let fam = family(&f, "lat");
        assert_eq!(fam.points().len(), 1);
        assert_eq!(only(&fam).attributes(), &attrs(&[("k", "ok")]));
        assert_eq!(dropped(&f, Reason::InvalidValue), 1);
    }

    #[test]
    fn nan_is_dropped_and_creates_no_series() {
        let f = fixture();
        let h = f
            .meter
            .histogram("lat")
            .label_names(&["k"])
            .build()
            .expect("build");
        let a = attrs(&[("k", "v")]);
        h.record(f64::NAN, &a);
        assert!(family(&f, "lat").points().is_empty());
        h.record(1.0, &a);
        let b = h.bind(&a);
        b.record(f64::NAN);
        b.record(2.0);
        assert_eq!(dropped(&f, Reason::InvalidValue), 2);
        let fam = family(&f, "lat");
        assert_eq!(only(&fam).count(), 2);
        assert_eq!(only(&fam).sum(), 3.0);
    }

    #[test]
    fn negative_values_are_recorded() {
        let f = fixture();
        let h = f
            .meter
            .histogram("t")
            .buckets(&[0.0, 1.0])
            .build()
            .expect("b");
        h.record(-3.0, &Attributes::new());
        let fam = family(&f, "t");
        let p = only(&fam);
        assert_eq!(p.bucket_counts(), &[1, 0, 0]);
        assert_eq!(p.sum(), -3.0);
    }

    #[test]
    fn default_bounds_apply() {
        let f = fixture();
        let h = f.meter.histogram("lat").build().expect("build");
        h.record(0.005, &Attributes::new());
        h.record(11.0, &Attributes::new());
        let fam = family(&f, "lat");
        let p = only(&fam);
        assert_eq!(p.bounds(), &DEFAULT_BUCKETS);
        assert_eq!(p.bucket_counts().first(), Some(&1));
        assert_eq!(p.bucket_counts().last(), Some(&1));
        assert_eq!(p.bucket_counts().len(), DEFAULT_BUCKETS.len() + 1);
    }

    #[test]
    fn descriptor_rules_apply() {
        let f = fixture();
        assert_eq!(
            f.meter
                .histogram("h")
                .buckets(&[2.0, 1.0])
                .build()
                .unwrap_err(),
            TelemetryError::InvalidBuckets
        );
        assert_eq!(
            f.meter
                .histogram("h")
                .buckets(&[f64::NAN])
                .build()
                .unwrap_err(),
            TelemetryError::InvalidBuckets
        );
        assert_eq!(f.core.registry().len(), 0);
        f.meter.histogram("h").buckets(&[1.0]).build().expect("ok");
        assert_eq!(
            f.meter
                .histogram("h")
                .buckets(&[1.0, 2.0])
                .build()
                .unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
        assert_eq!(
            f.meter.counter::<u64>("h").build().unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
    }

    #[test]
    fn duplicate_registration_shares_the_series() {
        let f = fixture();
        let a = f.meter.histogram("h").buckets(&[1.0]).build().expect("a");
        let b = f.meter.histogram("h").buckets(&[1.0]).build().expect("b");
        a.record(0.5, &Attributes::new());
        b.record(0.5, &Attributes::new());
        assert_eq!(only(&family(&f, "h")).count(), 2);
        assert_eq!(f.core.registry().len(), 1);
    }

    #[test]
    fn unknown_labels_and_series_limit_follow_the_shared_rules() {
        let f = fixture();
        let h = f
            .meter
            .histogram("h")
            .label_names(&["id"])
            .series_limit(1)
            .build()
            .expect("build");
        h.record(1.0, &attrs(&[("id", "a"), ("zz", "x")]));
        h.record(1.0, &attrs(&[("id", "b")]));
        h.record(1.0, &attrs(&[("id", "c")]));
        h.bind(&attrs(&[("id", "d")])).record(1.0);
        assert_eq!(dropped(&f, Reason::UnknownLabel), 1);
        assert_eq!(dropped(&f, Reason::Cardinality), 3);
        let fam = family(&f, "h");
        assert_eq!(fam.points().len(), 2);
        let overflow = fam
            .points()
            .iter()
            .find(|p| p.attributes().get("otel.metric.overflow").is_some())
            .map(hist)
            .expect("overflow series");
        assert_eq!(overflow.count(), 3);
    }

    #[test]
    fn threads_give_exact_totals_and_consistent_snapshots() {
        for run in 0..5 {
            let f = fixture();
            let h = f
                .meter
                .histogram("h")
                .buckets(&[1.0, 2.0, 3.0])
                .build()
                .expect("build");
            let none = Attributes::new();
            let bound = h.bind(&none);
            thread::scope(|s| {
                for t in 0..THREADS {
                    let (h, bound, none) = (&h, &bound, &none);
                    s.spawn(move || {
                        for i in 0..PER_THREAD {
                            // Values 0 to 4 cycle: 0 and 1 share the first bucket.
                            let v = f64::from(u32::try_from(i % 5).expect("small"));
                            if t % 2 == 0 {
                                h.record(v, none);
                            } else {
                                bound.record(v);
                            }
                        }
                    });
                }
                let reader = &f;
                s.spawn(move || {
                    for _ in 0..200 {
                        for p in family(reader, "h").points() {
                            let p = hist(p);
                            assert_eq!(p.bucket_counts().iter().sum::<u64>(), p.count());
                        }
                    }
                });
            });
            let fam = family(&f, "h");
            let p = only(&fam);
            let per_value = THREADS * PER_THREAD / 5;
            assert_eq!(
                p.bucket_counts(),
                &[2 * per_value, per_value, per_value, per_value],
                "run {run}"
            );
            assert_eq!(p.count(), THREADS * PER_THREAD);
            let expected_sum = f64::from(u32::try_from(per_value * 10).expect("small"));
            assert_eq!(p.sum(), expected_sum, "run {run}");
        }
    }

    #[test]
    fn concurrent_series_creation_is_exact() {
        let f = fixture();
        let h = f
            .meter
            .histogram("h")
            .label_names(&["k"])
            .build()
            .expect("build");
        thread::scope(|s| {
            for _ in 0..THREADS {
                let h = &h;
                s.spawn(move || {
                    for i in 0..50 {
                        h.record(1.0, &attrs(&[("k", &i.to_string())]));
                    }
                });
            }
        });
        let fam = family(&f, "h");
        assert_eq!(fam.points().len(), 50);
        assert!(fam.points().iter().all(|p| hist(p).count() == THREADS));
    }

    #[test]
    fn property_every_value_lands_in_the_expected_bucket() {
        for seed in 1..=5_u64 {
            let mut rng = XorShift::new(seed);
            let bounds = [-1.0, 0.0, 0.25, 1.0, 2.5, 10.0];
            let f = fixture();
            let h = f
                .meter
                .histogram("h")
                .buckets(&bounds)
                .build()
                .expect("build");
            let none = Attributes::new();
            let mut counts = vec![0_u64; bounds.len() + 1];
            let mut sum = 0.0_f64;
            for _ in 0..5_000 {
                let v = match rng.below(4) {
                    0 => *bounds
                        .get(usize::try_from(rng.below(6)).expect("small"))
                        .expect("bound"),
                    1 => {
                        let b = *bounds
                            .get(usize::try_from(rng.below(6)).expect("small"))
                            .expect("bound");
                        if rng.next_bool() {
                            b.next_up()
                        } else {
                            b.next_down()
                        }
                    }
                    2 => rng.next_f64() * 14.0 - 2.0,
                    _ => f64::from(u32::try_from(rng.below(14)).expect("small")) - 2.0,
                };
                let idx = bounds.iter().position(|b| v <= *b).unwrap_or(bounds.len());
                *counts.get_mut(idx).expect("index") += 1;
                sum += v;
                h.record(v, &none);
            }
            let fam = family(&f, "h");
            let p = only(&fam);
            assert_eq!(p.bucket_counts(), counts.as_slice(), "seed {seed}");
            assert_eq!(p.count(), 5_000, "seed {seed}");
            assert_eq!(p.sum(), sum, "seed {seed}");
        }
    }

    #[test]
    fn timer_records_on_stop_and_on_drop_once() {
        let f = fixture();
        let h = f
            .meter
            .histogram("d")
            .buckets(&[1.0, 2.0])
            .build()
            .expect("build");
        let none = Attributes::new();
        let timer = h.start_timer(&none);
        f.clock.advance(Duration::from_millis(1_500));
        assert_eq!(timer.stop(), 1.5);
        {
            let _timer = h.bind(&none).start_timer();
            f.clock.advance(Duration::from_millis(500));
        }
        let fam = family(&f, "d");
        let p = only(&fam);
        assert_eq!(p.bucket_counts(), &[1, 1, 0]);
        assert_eq!(p.count(), 2);
        assert_eq!(p.sum(), 2.0);
    }

    #[test]
    fn cancelled_timer_records_nothing_but_the_series_exists() {
        let f = fixture();
        let h = f.meter.histogram("d").buckets(&[1.0]).build().expect("b");
        let timer = h.start_timer(&Attributes::new());
        f.clock.advance(Duration::from_secs(3));
        timer.cancel();
        let fam = family(&f, "d");
        assert_eq!(only(&fam).count(), 0);
    }

    #[test]
    fn poisoned_lock_is_recovered() {
        let f = fixture();
        let h = f.meter.histogram("h").buckets(&[1.0]).build().expect("b");
        let bound = h.bind(&Attributes::new());
        let cell = Arc::clone(&bound.cell);
        let poisoner = thread::spawn(move || {
            let _guard = cell.state.lock().expect("lock");
            panic!("poison");
        });
        assert!(poisoner.join().is_err());
        bound.record(0.5);
        h.record(2.0, &Attributes::new());
        let fam = family(&f, "h");
        assert_eq!(only(&fam).bucket_counts(), &[1, 1]);
    }

    #[test]
    fn debug_prints_names_only() {
        let f = fixture();
        let h = f
            .meter
            .histogram("lat")
            .label_names(&["k"])
            .build()
            .expect("build");
        let a = attrs(&[("k", "sentinel-secret")]);
        h.record(1.0, &a);
        let bound = h.bind(&a);
        let timer = h.start_timer(&a);
        for text in [format!("{h:?}"), format!("{bound:?}"), format!("{timer:?}")] {
            assert!(!text.contains("sentinel-secret"));
        }
        assert_eq!(format!("{h:?}"), "Histogram { name: \"lat\" }");
        assert_eq!(format!("{timer:?}"), "Timer { name: \"lat\" }");
        timer.cancel();
    }
}
