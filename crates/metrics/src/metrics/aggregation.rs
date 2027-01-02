//! Aggregation cells and series maps (crate-private).
//!
//! A cell holds the state of one series; a [`SeriesMap`] maps normalised [`Attributes`] to shared
//! cells and folds series beyond its limit into one overflow series.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use pawells_core::clock::Clock;

use crate::attributes::{Attributes, Key, Value};
use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::metrics::descriptor::OVERFLOW_LABEL;
use crate::metrics::exemplar::ExemplarReservoir;

/// State of one series.
pub(crate) trait Cell: Send + Sync + 'static {
    /// Wall-clock time the series was created, in nanoseconds since the Unix epoch (zero if the
    /// clock reads before the epoch).
    fn start_time_unix_nano(&self) -> u64;
}

/// Converts a clock reading to the unsigned start time stored in a cell.
fn start_nanos(clock: &dyn Clock) -> u64 {
    u64::try_from(clock.now_unix_nanos()).unwrap_or(0)
}

/// Adds `x` to an `f64` stored as bits, by compare-and-swap.
fn add_f64(bits: &AtomicU64, x: f64) {
    bits.update(Ordering::Relaxed, Ordering::Relaxed, |b| {
        (f64::from_bits(b) + x).to_bits()
    });
}

/// Cumulative monotonic sum. Holds an unsigned integer part and a float part; an instrument uses
/// exactly one of them, plus the exemplar reservoir of the series.
#[derive(Debug)]
pub(crate) struct CounterCell {
    start: u64,
    int: AtomicU64,
    float: AtomicU64,
    exemplars: ExemplarReservoir,
}

impl CounterCell {
    /// A zeroed cell created at `start_time_unix_nano` with a plain one-slot reservoir.
    #[cfg(test)]
    pub(crate) fn new(start_time_unix_nano: u64) -> Self {
        Self::with_reservoir(start_time_unix_nano, ExemplarReservoir::for_counter())
    }

    /// A zeroed cell created at `start_time_unix_nano` that keeps its exemplar in `exemplars`.
    pub(crate) fn with_reservoir(start_time_unix_nano: u64, exemplars: ExemplarReservoir) -> Self {
        Self {
            start: start_time_unix_nano,
            int: AtomicU64::new(0),
            float: AtomicU64::new(0.0_f64.to_bits()),
            exemplars,
        }
    }

    /// The exemplar reservoir of the series (one slot).
    pub(crate) fn exemplars(&self) -> &ExemplarReservoir {
        &self.exemplars
    }

    /// Adds `n`, saturating at `u64::MAX`. One atomic operation.
    pub(crate) fn add_u64(&self, n: u64) {
        self.int.update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            v.saturating_add(n)
        });
    }

    /// Adds `x` by compare-and-swap on the bit pattern.
    pub(crate) fn add_f64(&self, x: f64) {
        add_f64(&self.float, x);
    }

    /// The integer sum.
    pub(crate) fn value_u64(&self) -> u64 {
        self.int.load(Ordering::Relaxed)
    }

    /// The float sum.
    pub(crate) fn value_f64(&self) -> f64 {
        f64::from_bits(self.float.load(Ordering::Relaxed))
    }
}

impl Cell for CounterCell {
    fn start_time_unix_nano(&self) -> u64 {
        self.start
    }
}

/// Cumulative sum that may fall. Holds a signed integer part and a float part; an instrument uses
/// exactly one of them.
#[derive(Debug)]
pub(crate) struct UpDownCell {
    start: u64,
    int: AtomicI64,
    float: AtomicU64,
}

impl UpDownCell {
    /// A zeroed cell created at `start_time_unix_nano`.
    pub(crate) fn new(start_time_unix_nano: u64) -> Self {
        Self {
            start: start_time_unix_nano,
            int: AtomicI64::new(0),
            float: AtomicU64::new(0.0_f64.to_bits()),
        }
    }

    /// Adds `n`, saturating at the `i64` bounds. One atomic operation.
    pub(crate) fn add_i64(&self, n: i64) {
        self.int.update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            v.saturating_add(n)
        });
    }

    /// Adds `x` by compare-and-swap on the bit pattern.
    pub(crate) fn add_f64(&self, x: f64) {
        add_f64(&self.float, x);
    }

    /// The integer sum.
    pub(crate) fn value_i64(&self) -> i64 {
        self.int.load(Ordering::Relaxed)
    }

    /// The float sum.
    pub(crate) fn value_f64(&self) -> f64 {
        f64::from_bits(self.float.load(Ordering::Relaxed))
    }
}

impl Cell for UpDownCell {
    fn start_time_unix_nano(&self) -> u64 {
        self.start
    }
}

/// Last recorded value, held as the bits of an `f64`. A new cell reads `0.0` until the first set.
#[derive(Debug)]
pub(crate) struct GaugeCell {
    start: u64,
    bits: AtomicU64,
}

impl GaugeCell {
    /// A cell holding `0.0`, created at `start_time_unix_nano`.
    pub(crate) fn new(start_time_unix_nano: u64) -> Self {
        Self {
            start: start_time_unix_nano,
            bits: AtomicU64::new(0.0_f64.to_bits()),
        }
    }

    /// Stores `x`. One atomic operation.
    pub(crate) fn set(&self, x: f64) {
        self.bits.store(x.to_bits(), Ordering::Relaxed);
    }

    /// The last stored value.
    pub(crate) fn value(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::Relaxed))
    }
}

impl Cell for GaugeCell {
    fn start_time_unix_nano(&self) -> u64 {
        self.start
    }
}

/// Builds a cell from its creation time.
type MakeCell<C> = dyn Fn(u64) -> C + Send + Sync;

/// Series of one instrument, keyed by normalised attributes.
///
/// Reads take the shared lock and clone an `Arc`; the write lock is taken only to create a series.
/// At most `limit` series exist besides the overflow series; a series beyond that folds into the
/// overflow series (attribute `otel.metric.overflow = true`), and every fold counts
/// [`Reason::Cardinality`]. The overflow series never counts toward the limit. A poisoned lock is
/// recovered, because the map is never left half-updated.
pub(crate) struct SeriesMap<C> {
    series: RwLock<BTreeMap<Attributes, Arc<C>>>,
    limit: usize,
    overflow: Attributes,
    clock: Arc<dyn Clock + Send + Sync>,
    drops: Arc<DropCounters>,
    make: Box<MakeCell<C>>,
}

impl<C: Cell> SeriesMap<C> {
    /// An empty map holding at most `limit` regular series. `make` builds a cell from the
    /// creation time read from `clock`.
    pub(crate) fn new(
        limit: usize,
        clock: Arc<dyn Clock + Send + Sync>,
        drops: Arc<DropCounters>,
        make: impl Fn(u64) -> C + Send + Sync + 'static,
    ) -> Self {
        let overflow = Key::new(OVERFLOW_LABEL)
            .map(|k| Attributes::from_pairs([(k, Value::Bool(true))]))
            .unwrap_or_default();
        Self {
            series: RwLock::new(BTreeMap::new()),
            limit,
            overflow,
            clock,
            drops,
            make: Box::new(make),
        }
    }

    /// The cell for `attrs`, creating it if needed, or the overflow cell when the limit is
    /// reached. Allocates only when a series is created.
    pub(crate) fn get_or_create(&self, attrs: &Attributes) -> Arc<C> {
        self.resolve(attrs).0
    }

    /// Like [`get_or_create`](Self::get_or_create), and also whether `attrs` folded into the
    /// overflow series (`true`) rather than resolving to its own series.
    pub(crate) fn resolve(&self, attrs: &Attributes) -> (Arc<C>, bool) {
        {
            let map = self.series.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(cell) = map.get(attrs) {
                return (Arc::clone(cell), false);
            }
            if self.is_full(&map)
                && let Some(cell) = map.get(&self.overflow)
            {
                self.drops.record(Signal::Metrics, Reason::Cardinality, 1);
                return (Arc::clone(cell), true);
            }
        }
        let mut map = self.series.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(cell) = map.get(attrs) {
            return (Arc::clone(cell), false);
        }
        let folded = self.is_full(&map);
        let key = if folded {
            self.drops.record(Signal::Metrics, Reason::Cardinality, 1);
            &self.overflow
        } else {
            attrs
        };
        if let Some(cell) = map.get(key) {
            return (Arc::clone(cell), folded);
        }
        let cell = Arc::new((self.make)(start_nanos(&*self.clock)));
        map.insert(key.clone(), Arc::clone(&cell));
        (cell, folded)
    }

    /// The most regular series this map keeps.
    #[cfg(feature = "redaction")]
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// Every series in attribute order (the overflow series sorts like any other). The keys are
    /// shared with the map (an `Attributes` clone copies a pointer), so a collection copies no
    /// attribute.
    pub(crate) fn entries(&self) -> Vec<(Attributes, Arc<C>)> {
        let map = self.series.read().unwrap_or_else(PoisonError::into_inner);
        map.iter()
            .map(|(a, c)| (a.clone(), Arc::clone(c)))
            .collect()
    }

    /// Keeps only the series for which `keep` returns true, visiting them in attribute order;
    /// the overflow series is passed to `keep` like any other. A removed series frees its place
    /// under the limit, and a later record of the same attributes creates a fresh cell (with a
    /// new start time).
    pub(crate) fn retain(&self, mut keep: impl FnMut(&Attributes, &C) -> bool) {
        let mut map = self.series.write().unwrap_or_else(PoisonError::into_inner);
        map.retain(|attrs, cell| keep(attrs, cell));
    }

    /// Whether `attrs` is the key of the overflow series.
    pub(crate) fn is_overflow(&self, attrs: &Attributes) -> bool {
        *attrs == self.overflow
    }

    /// Number of series, the overflow series included.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no production caller; used by tests")
    )]
    pub(crate) fn len(&self) -> usize {
        self.series
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn is_full(&self, map: &BTreeMap<Attributes, Arc<C>>) -> bool {
        let regular = map
            .len()
            .saturating_sub(usize::from(map.contains_key(&self.overflow)));
        regular >= self.limit
    }
}

impl<C> fmt::Debug for SeriesMap<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeriesMap")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pawells_core::clock::ManualClock;
    use pawells_core::testing::XorShift;
    use std::thread;

    const THREADS: u64 = 8;
    const PER_THREAD: u64 = 20_000;

    fn attrs(k: &str, v: i64) -> Attributes {
        let key = Key::new(k).expect("valid key");
        Attributes::from_pairs([(key, Value::Int(v))])
    }

    fn map_of<C: Cell>(
        limit: usize,
        make: impl Fn(u64) -> C + Send + Sync + 'static,
    ) -> (Arc<SeriesMap<C>>, Arc<DropCounters>, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(5_000));
        let drops = Arc::new(DropCounters::new());
        let map = SeriesMap::new(limit, clock.clone(), Arc::clone(&drops), make);
        (Arc::new(map), drops, clock)
    }

    fn cardinality(drops: &DropCounters) -> u64 {
        drops.snapshot().count(Signal::Metrics, Reason::Cardinality)
    }

    #[test]
    fn cells_are_send_sync() {
        fn check<T: Send + Sync>() {}
        check::<CounterCell>();
        check::<UpDownCell>();
        check::<GaugeCell>();
        check::<SeriesMap<CounterCell>>();
    }

    #[test]
    fn counter_threads_give_exact_total() {
        let (map, _, _) = map_of(10, CounterCell::new);
        let a = attrs("k", 1);
        thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..PER_THREAD {
                        map.get_or_create(&a).add_u64(1);
                    }
                });
            }
        });
        assert_eq!(map.get_or_create(&a).value_u64(), THREADS * PER_THREAD);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn counter_saturates_at_u64_max() {
        let c = CounterCell::new(0);
        c.add_u64(u64::MAX - 1);
        c.add_u64(5);
        assert_eq!(c.value_u64(), u64::MAX);
        c.add_u64(1);
        assert_eq!(c.value_u64(), u64::MAX);
    }

    #[test]
    fn up_down_saturates_and_falls() {
        let c = UpDownCell::new(0);
        c.add_i64(10);
        c.add_i64(-25);
        assert_eq!(c.value_i64(), -15);
        c.add_i64(i64::MIN);
        assert_eq!(c.value_i64(), i64::MIN);
    }

    #[test]
    fn f64_add_under_contention_matches_sequential_sum() {
        let c = Arc::new(CounterCell::new(0));
        let u = Arc::new(UpDownCell::new(0));
        thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..PER_THREAD {
                        c.add_f64(0.5);
                        u.add_f64(-0.25);
                    }
                });
            }
        });
        let n = f64::from(u32::try_from(THREADS * PER_THREAD).expect("fits"));
        assert_eq!(c.value_f64(), n * 0.5);
        assert_eq!(u.value_f64(), n * -0.25);
    }

    #[test]
    fn gauge_keeps_last_value() {
        let g = GaugeCell::new(0);
        assert_eq!(g.value(), 0.0);
        g.set(3.5);
        g.set(-1.25);
        assert_eq!(g.value(), -1.25);
        g.set(f64::NAN);
        assert!(g.value().is_nan());
    }

    #[test]
    fn start_time_comes_from_the_clock() {
        let (map, _, clock) = map_of(4, CounterCell::new);
        let first = map.get_or_create(&attrs("k", 1));
        clock.advance(std::time::Duration::from_nanos(70));
        let second = map.get_or_create(&attrs("k", 2));
        let again = map.get_or_create(&attrs("k", 1));
        assert_eq!(first.start_time_unix_nano(), 5_000);
        assert_eq!(second.start_time_unix_nano(), 5_070);
        assert!(Arc::ptr_eq(&first, &again));
    }

    #[test]
    fn negative_clock_reads_as_zero() {
        let clock = Arc::new(ManualClock::new(-1));
        let map = SeriesMap::new(1, clock, Arc::new(DropCounters::new()), GaugeCell::new);
        assert_eq!(
            map.get_or_create(&Attributes::new()).start_time_unix_nano(),
            0
        );
    }

    #[test]
    fn overflow_folds_at_limit_with_exact_counts() {
        let (map, drops, _) = map_of(3, CounterCell::new);
        for i in 0..3 {
            map.get_or_create(&attrs("k", i)).add_u64(1);
        }
        assert_eq!(cardinality(&drops), 0);
        for i in 3..10 {
            map.get_or_create(&attrs("k", i)).add_u64(1);
        }
        assert_eq!(cardinality(&drops), 7);
        // Existing series stay reachable and do not fold.
        map.get_or_create(&attrs("k", 0)).add_u64(1);
        assert_eq!(cardinality(&drops), 7);
        // A repeat of a folded series folds again.
        map.get_or_create(&attrs("k", 5)).add_u64(1);
        assert_eq!(cardinality(&drops), 8);
        // Three regular series plus one overflow series.
        assert_eq!(map.len(), 4);
        let overflow = map
            .entries()
            .into_iter()
            .find(|(a, _)| a.get(OVERFLOW_LABEL) == Some(&Value::Bool(true)))
            .expect("overflow series exists");
        assert_eq!(overflow.1.value_u64(), 8);
    }

    #[test]
    fn overflow_series_does_not_count_toward_the_limit() {
        let (map, drops, _) = map_of(1, CounterCell::new);
        map.get_or_create(&attrs("k", 0));
        map.get_or_create(&attrs("k", 1));
        map.get_or_create(&attrs("k", 2));
        assert_eq!(map.len(), 2);
        assert_eq!(cardinality(&drops), 2);
    }

    #[test]
    fn retain_removes_series_and_frees_their_places() {
        let (map, drops, clock) = map_of(2, CounterCell::new);
        let old = map.get_or_create(&attrs("k", 0));
        map.get_or_create(&attrs("k", 1));
        map.get_or_create(&attrs("k", 2));
        assert_eq!(cardinality(&drops), 1);
        assert_eq!(map.len(), 3);
        let mut visited = Vec::new();
        map.retain(|a, _| {
            visited.push(a.clone());
            map.is_overflow(a)
        });
        // Attribute order, the overflow series included.
        assert_eq!(visited.len(), 3);
        assert_eq!(map.len(), 1);
        map.retain(|a, _| !map.is_overflow(a));
        assert_eq!(map.len(), 0);
        // Freed places take new series without folding; a returning series gets a fresh cell.
        clock.advance(std::time::Duration::from_nanos(9));
        let again = map.get_or_create(&attrs("k", 0));
        map.get_or_create(&attrs("k", 3));
        assert_eq!(cardinality(&drops), 1);
        assert!(!Arc::ptr_eq(&old, &again));
        assert_eq!(again.start_time_unix_nano(), 5_009);
    }

    #[test]
    fn limit_zero_folds_everything() {
        let (map, drops, _) = map_of(0, CounterCell::new);
        map.get_or_create(&attrs("k", 0)).add_u64(1);
        map.get_or_create(&attrs("k", 1)).add_u64(1);
        assert_eq!(map.len(), 1);
        assert_eq!(cardinality(&drops), 2);
    }

    #[test]
    fn concurrent_overflow_counts_are_exact() {
        let (map, drops, _) = map_of(3, CounterCell::new);
        for i in 0..3 {
            map.get_or_create(&attrs("k", i));
        }
        thread::scope(|s| {
            for t in 0..THREADS {
                let map = &map;
                s.spawn(move || {
                    for i in 0..2_000_i64 {
                        let id = 3 + i64::try_from(t).expect("small") * 2_000 + i;
                        map.get_or_create(&attrs("k", id)).add_u64(1);
                    }
                });
            }
        });
        let folded = THREADS * 2_000;
        assert_eq!(cardinality(&drops), folded);
        assert_eq!(map.len(), 4);
        let total: u64 = map.entries().iter().map(|(_, c)| c.value_u64()).sum();
        assert_eq!(total, folded);
    }

    #[test]
    fn concurrent_creation_yields_one_cell_per_series() {
        let (map, _, _) = map_of(100, CounterCell::new);
        thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for i in 0..50 {
                        map.get_or_create(&attrs("k", i)).add_u64(1);
                    }
                });
            }
        });
        let entries = map.entries();
        assert_eq!(entries.len(), 50);
        assert!(entries.iter().all(|(_, c)| c.value_u64() == THREADS));
    }

    #[test]
    fn snapshot_order_is_attribute_order() {
        let (map, _, _) = map_of(10, CounterCell::new);
        for i in [5, 1, 9, 3, 7] {
            map.get_or_create(&attrs("k", i));
        }
        let got: Vec<Attributes> = map.entries().into_iter().map(|(a, _)| a).collect();
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(got, sorted);
        assert_eq!(got.len(), 5);
    }

    #[test]
    fn poisoned_lock_is_recovered() {
        let (map, _, _) = map_of(10, CounterCell::new);
        let a = attrs("k", 1);
        map.get_or_create(&a).add_u64(2);
        let poisoner = Arc::clone(&map);
        let joined = thread::spawn(move || {
            let _guard = poisoner.series.write().expect("not yet poisoned");
            panic!("poison the lock");
        })
        .join();
        assert!(joined.is_err());
        assert!(map.series.is_poisoned());
        assert_eq!(map.get_or_create(&a).value_u64(), 2);
        map.get_or_create(&attrs("k", 2)).add_u64(1);
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn debug_prints_no_attribute_values() {
        let (map, _, _) = map_of(10, CounterCell::new);
        let key = Key::new("k").expect("valid key");
        map.get_or_create(&Attributes::from_pairs([(
            key,
            Value::from("sentinel-secret"),
        )]));
        assert!(!format!("{map:?}").contains("sentinel-secret"));
    }

    #[test]
    fn property_random_records_match_a_sequential_model() {
        for seed in 1..=20_u64 {
            let mut rng = XorShift::new(seed);
            let limit = usize::try_from(rng.below(6)).expect("small");
            let (map, drops, _) = map_of(limit, CounterCell::new);
            let mut regular: BTreeMap<i64, u64> = BTreeMap::new();
            let mut overflow_total = 0_u64;
            let mut folds = 0_u64;
            for _ in 0..2_000 {
                let id = i64::try_from(rng.below(12)).expect("small");
                let n = rng.below(1_000);
                map.get_or_create(&attrs("k", id)).add_u64(n);
                if regular.contains_key(&id) {
                    if let Some(v) = regular.get_mut(&id) {
                        *v += n;
                    }
                } else if regular.len() < limit {
                    regular.insert(id, n);
                } else {
                    overflow_total += n;
                    folds += 1;
                }
            }
            assert_eq!(cardinality(&drops), folds, "seed {seed}");
            let mut seen_regular = BTreeMap::new();
            let mut seen_overflow = 0;
            for (a, c) in map.entries() {
                match a.get("k") {
                    Some(Value::Int(id)) => {
                        seen_regular.insert(*id, c.value_u64());
                    }
                    _ => seen_overflow += c.value_u64(),
                }
            }
            assert_eq!(seen_regular, regular, "seed {seed}");
            assert_eq!(seen_overflow, overflow_total, "seed {seed}");
            assert!(regular.len() <= limit);
        }
    }
}
