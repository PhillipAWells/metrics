//! Instrument registry (crate-private).
//!
//! One registry per `Telemetry` maps instrument names to a descriptor, a type-erased collector and
//! an opaque handle. Registering a name again with an identical descriptor returns the existing
//! entry; a different descriptor is a conflict.

use std::any::Any;
use std::collections::BTreeMap;
#[cfg(feature = "prometheus")]
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use pawells_core::clock::Clock;

use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::error::TelemetryError;
use crate::metrics::descriptor::{DEFAULT_MAX_DESCRIPTORS, Descriptor};
use crate::metrics::snapshot::{Family, Point};

/// Source of the points of one instrument.
pub(crate) trait Collect: Send + Sync + 'static {
    /// The current points, one per series, stamped with the collection time
    /// `time_unix_nano` (nanoseconds since the Unix epoch).
    fn collect(&self, time_unix_nano: u64) -> Vec<Point>;
}

/// What a caller supplies when it registers a new instrument.
pub(crate) struct Registrant {
    /// Produces the instrument's points at collection.
    pub(crate) collector: Arc<dyn Collect>,
    /// The instrument itself, type-erased so a later identical registration can hand it back.
    pub(crate) handle: Arc<dyn Any + Send + Sync>,
}

/// The outcome of a registration.
pub(crate) struct Registered {
    /// The handle stored by the first registration.
    pub(crate) handle: Arc<dyn Any + Send + Sync>,
    /// True when this call created the entry, false when it returned an existing one.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no production reader; asserted by tests")
    )]
    pub(crate) created: bool,
}

struct Entry {
    scope: Arc<str>,
    descriptor: Arc<Descriptor>,
    collector: Arc<dyn Collect>,
    handle: Arc<dyn Any + Send + Sync>,
}

/// The entries and, with feature `prometheus`, the index of their translated names.
#[derive(Default)]
struct Entries {
    by_name: BTreeMap<String, Entry>,
    #[cfg(feature = "prometheus")]
    names: PrometheusNames,
}

/// Index of the Prometheus names of the registered instruments, so the collision check of a new
/// registration is `O(log n)` per exposed name instead of a scan of every descriptor.
///
/// The check gives exactly the result of calling `names_collide(other, new)` for every registered
/// `other` in name order and stopping at the first error or collision: with no entry it passes;
/// a new descriptor whose name does not translate fails with that error; otherwise the first
/// registered instrument (in name order) that either shares an exposed name (a conflict) or does
/// not translate (its translation error) decides.
#[cfg(feature = "prometheus")]
#[derive(Default)]
struct PrometheusNames {
    /// Exposed name to the instrument name that exposes it. Collisions are rejected, so every
    /// exposed name has one owner.
    exposed: BTreeMap<String, String>,
    /// Instruments whose name does not translate (only possible for the first registration).
    untranslatable: BTreeSet<String>,
}

#[cfg(feature = "prometheus")]
impl PrometheusNames {
    /// Checks `descriptor` against the index; `registered` is false when the registry is empty.
    /// Returns the exposed names to record, or `None` when the name does not translate.
    fn check(
        &self,
        registered: bool,
        descriptor: &Descriptor,
    ) -> Result<Option<Vec<String>>, TelemetryError> {
        let translated = crate::encode::prometheus::translate_name(descriptor);
        if !registered {
            return Ok(translated.ok().map(|name| name.exposed_names()));
        }
        let exposed = translated?.exposed_names();
        let conflict = exposed
            .iter()
            .filter_map(|name| self.exposed.get(name))
            .min()
            .map(|owner| (owner.as_str(), TelemetryError::ConflictingDescriptor));
        let invalid = self
            .untranslatable
            .first()
            .map(|owner| (owner.as_str(), TelemetryError::InvalidName));
        match (conflict, invalid) {
            (Some(a), Some(b)) => Err(if a.0 <= b.0 { a.1 } else { b.1 }),
            (Some((_, error)), None) | (None, Some((_, error))) => Err(error),
            (None, None) => Ok(Some(exposed)),
        }
    }

    fn insert(&mut self, instrument: &str, exposed: Option<Vec<String>>) {
        match exposed {
            Some(names) => {
                for name in names {
                    self.exposed.insert(name, instrument.to_owned());
                }
            }
            None => {
                self.untranslatable.insert(instrument.to_owned());
            }
        }
    }
}

/// Instruments of one `Telemetry`, keyed by instrument name.
///
/// The key is the name alone (the meter scope is metadata of the first registration). At most
/// [`DEFAULT_MAX_DESCRIPTORS`] descriptors are held; the next is
/// [`TelemetryError::LimitExceeded`] and counts [`Reason::Limits`]. With feature `prometheus` a
/// registration whose translated Prometheus name equals another instrument's is a
/// [`TelemetryError::ConflictingDescriptor`]. A poisoned lock is recovered, because the map is
/// never left half-updated.
pub(crate) struct Registry {
    entries: RwLock<Entries>,
    clock: Arc<dyn Clock + Send + Sync>,
    drops: Arc<DropCounters>,
}

impl Registry {
    /// An empty registry that stamps collections with `clock` and counts drops in `drops`.
    pub(crate) fn new(clock: Arc<dyn Clock + Send + Sync>, drops: Arc<DropCounters>) -> Self {
        Self {
            entries: RwLock::new(Entries::default()),
            clock,
            drops,
        }
    }

    /// Registers `descriptor` under the meter scope `scope`.
    ///
    /// An existing entry with a compatible descriptor is returned and `register` is not called.
    /// Otherwise `register` builds the collector and handle of the new entry.
    ///
    /// # Errors
    ///
    /// - [`TelemetryError::ConflictingDescriptor`]: the name exists with a different descriptor,
    ///   or (feature `prometheus`) the translated name equals another instrument's.
    /// - [`TelemetryError::LimitExceeded`]: the registry already holds the maximum number of
    ///   descriptors.
    /// - Any error of the Prometheus name translation (feature `prometheus`).
    pub(crate) fn register(
        &self,
        scope: &str,
        descriptor: Descriptor,
        register: impl FnOnce() -> Registrant,
    ) -> Result<Registered, TelemetryError> {
        {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.by_name.get(descriptor.name()) {
                return Self::existing(existing, &descriptor);
            }
        }
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = map.by_name.get(descriptor.name()) {
            return Self::existing(existing, &descriptor);
        }
        if map.by_name.len() >= DEFAULT_MAX_DESCRIPTORS {
            self.drops.record(Signal::Metrics, Reason::Limits, 1);
            return Err(TelemetryError::LimitExceeded);
        }
        #[cfg(feature = "prometheus")]
        let exposed = map.names.check(!map.by_name.is_empty(), &descriptor)?;
        let Registrant { collector, handle } = register();
        #[cfg(feature = "prometheus")]
        map.names.insert(descriptor.name(), exposed);
        map.by_name.insert(
            descriptor.name().to_owned(),
            Entry {
                scope: Arc::from(scope),
                descriptor: Arc::new(descriptor),
                collector,
                handle: Arc::clone(&handle),
            },
        );
        Ok(Registered {
            handle,
            created: true,
        })
    }

    fn existing(entry: &Entry, descriptor: &Descriptor) -> Result<Registered, TelemetryError> {
        if entry.descriptor.compatible(descriptor) {
            Ok(Registered {
                handle: Arc::clone(&entry.handle),
                created: false,
            })
        } else {
            Err(TelemetryError::ConflictingDescriptor)
        }
    }

    /// Number of registered descriptors.
    pub(crate) fn len(&self) -> usize {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .by_name
            .len()
    }

    /// Collects every instrument at the current clock reading, families in name order.
    ///
    /// The lock is released before any collector runs, so a collector may register instruments.
    /// Each family shares the scope and descriptor `Arc`s of its entry, so nothing is deep-copied.
    pub(crate) fn collect(&self) -> Vec<Family> {
        let time = u64::try_from(self.clock.now_unix_nanos()).unwrap_or(0);
        let sources: Vec<_> = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            map.by_name
                .values()
                .map(|e| {
                    (
                        Arc::clone(&e.scope),
                        Arc::clone(&e.descriptor),
                        Arc::clone(&e.collector),
                    )
                })
                .collect()
        };
        sources
            .into_iter()
            .map(|(scope, descriptor, collector)| {
                Family::new(scope, descriptor, collector.collect(time))
            })
            .collect()
    }
}

/// Prints the descriptor count only.
impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("descriptors", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::Attributes;
    use crate::metrics::descriptor::InstrumentKind;
    use crate::metrics::snapshot::{GaugePoint, NumberValue};
    use pawells_core::clock::ManualClock;
    use std::thread;

    struct Fixed(i64);

    impl Collect for Fixed {
        fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
            vec![Point::Gauge(GaugePoint::new(
                Attributes::new(),
                1,
                time_unix_nano,
                NumberValue::Int(self.0),
            ))]
        }
    }

    fn registrant(v: i64) -> Registrant {
        Registrant {
            collector: Arc::new(Fixed(v)),
            handle: Arc::new(v),
        }
    }

    fn desc(name: &str, kind: InstrumentKind) -> Descriptor {
        Descriptor::builder(name, kind).build().expect("valid")
    }

    fn registry() -> (Registry, Arc<DropCounters>, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(42));
        let drops = Arc::new(DropCounters::new());
        (
            Registry::new(clock.clone(), Arc::clone(&drops)),
            drops,
            clock,
        )
    }

    fn handle_value(r: &Registered) -> i64 {
        *r.handle.downcast_ref::<i64>().expect("i64 handle")
    }

    #[test]
    fn identical_registration_returns_existing_entry() {
        let (reg, _, _) = registry();
        let d = desc("jobs", InstrumentKind::Counter);
        let first = reg.register("a", d.clone(), || registrant(1)).unwrap();
        assert!(first.created);
        let mut called = false;
        let second = reg
            .register("b", d, || {
                called = true;
                registrant(2)
            })
            .unwrap();
        assert!(!second.created);
        assert!(!called);
        assert_eq!(handle_value(&second), 1);
        assert!(Arc::ptr_eq(&first.handle, &second.handle));
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn different_descriptor_conflicts() {
        let (reg, drops, _) = registry();
        reg.register("s", desc("jobs", InstrumentKind::Counter), || registrant(1))
            .unwrap();
        for other in [
            desc("jobs", InstrumentKind::Gauge),
            Descriptor::builder("jobs", InstrumentKind::Counter)
                .description("d")
                .build()
                .unwrap(),
            Descriptor::builder("jobs", InstrumentKind::Counter)
                .unit("s")
                .build()
                .unwrap(),
        ] {
            let err = reg.register("s", other, || registrant(2)).err();
            assert_eq!(err, Some(TelemetryError::ConflictingDescriptor));
        }
        assert_eq!(reg.len(), 1);
        assert!(drops.snapshot().entries().is_empty());
    }

    #[test]
    fn descriptor_limit_is_enforced_and_counted() {
        let (reg, drops, _) = registry();
        for i in 0..DEFAULT_MAX_DESCRIPTORS {
            let d = desc(&format!("m{i}"), InstrumentKind::Gauge);
            reg.register("s", d, || registrant(0)).unwrap();
        }
        assert_eq!(reg.len(), DEFAULT_MAX_DESCRIPTORS);
        let err = reg
            .register("s", desc("extra", InstrumentKind::Gauge), || registrant(0))
            .err();
        assert_eq!(err, Some(TelemetryError::LimitExceeded));
        assert_eq!(reg.len(), DEFAULT_MAX_DESCRIPTORS);
        assert_eq!(drops.snapshot().count(Signal::Metrics, Reason::Limits), 1);
        // An identical re-registration still succeeds at the limit.
        let again = reg
            .register("s", desc("m0", InstrumentKind::Gauge), || registrant(9))
            .unwrap();
        assert!(!again.created);
    }

    #[test]
    fn collect_orders_families_by_name_and_stamps_time() {
        let (reg, _, clock) = registry();
        for (name, v) in [("zeta", 3), ("alpha", 1), ("mid", 2)] {
            reg.register("scope", desc(name, InstrumentKind::Gauge), || registrant(v))
                .unwrap();
        }
        clock.advance(std::time::Duration::from_nanos(8));
        let families = reg.collect();
        let names: Vec<_> = families.iter().map(|f| f.descriptor().name()).collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        assert!(families.iter().all(|f| f.scope() == "scope"));
        let times: Vec<_> = families
            .iter()
            .flat_map(|f| f.points().iter())
            .map(|p| p.time_unix_nano())
            .collect();
        assert_eq!(times, [50, 50, 50]);
    }

    #[test]
    fn scope_is_metadata_of_the_first_registration() {
        let (reg, _, _) = registry();
        let d = desc("x", InstrumentKind::Gauge);
        reg.register("first", d.clone(), || registrant(1)).unwrap();
        reg.register("second", d, || registrant(1)).unwrap();
        let families = reg.collect();
        assert_eq!(families.len(), 1);
        assert_eq!(families.first().map(Family::scope), Some("first"));
    }

    #[test]
    fn collector_may_register_during_collect() {
        struct Reentrant(Arc<Registry>);
        impl Collect for Reentrant {
            fn collect(&self, _t: u64) -> Vec<Point> {
                let _ = self
                    .0
                    .register("s", desc("inner", InstrumentKind::Gauge), || registrant(0));
                Vec::new()
            }
        }
        let (reg, _, _) = registry();
        let reg = Arc::new(reg);
        let r = Registrant {
            collector: Arc::new(Reentrant(Arc::clone(&reg))),
            handle: Arc::new(0_i64),
        };
        reg.register("s", desc("outer", InstrumentKind::Gauge), || r)
            .unwrap();
        assert_eq!(reg.collect().len(), 1);
        assert_eq!(reg.collect().len(), 2);
    }

    #[test]
    fn poisoned_lock_is_recovered() {
        let (reg, _, _) = registry();
        let reg = Arc::new(reg);
        let r2 = Arc::clone(&reg);
        let _ = thread::spawn(move || {
            let _guard = r2.entries.write().unwrap();
            panic!("poison");
        })
        .join();
        assert!(reg.entries.is_poisoned());
        reg.register("s", desc("ok", InstrumentKind::Gauge), || registrant(1))
            .unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.collect().len(), 1);
    }

    #[test]
    fn sixteen_threads_registering_the_same_names_yield_exact_entries() {
        let (reg, _, _) = registry();
        let reg = Arc::new(reg);
        let created: u64 = (0..16)
            .map(|_| {
                let reg = Arc::clone(&reg);
                thread::spawn(move || {
                    let mut created = 0_u64;
                    for i in 0..50 {
                        let d = desc(&format!("metric{i}"), InstrumentKind::Counter);
                        if reg.register("s", d, || registrant(i)).unwrap().created {
                            created += 1;
                        }
                    }
                    created
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .sum();
        assert_eq!(reg.len(), 50);
        assert_eq!(created, 50);
        assert_eq!(reg.collect().len(), 50);
    }

    #[test]
    fn debug_prints_the_count_only() {
        let (reg, _, _) = registry();
        reg.register("s", desc("secret_name_x", InstrumentKind::Gauge), || {
            registrant(1)
        })
        .unwrap();
        let text = format!("{reg:?}");
        assert!(text.contains("descriptors: 1"));
        assert!(!text.contains("secret_name_x"));
    }

    #[cfg(feature = "prometheus")]
    #[test]
    fn translated_name_collision_is_a_conflict() {
        let (reg, _, _) = registry();
        reg.register("s", desc("jobs.done", InstrumentKind::Counter), || {
            registrant(1)
        })
        .unwrap();
        let err = reg
            .register("s", desc("jobs_done_total", InstrumentKind::Gauge), || {
                registrant(2)
            })
            .err();
        assert_eq!(err, Some(TelemetryError::ConflictingDescriptor));
        assert_eq!(reg.len(), 1);
        reg.register("s", desc("jobs.other", InstrumentKind::Counter), || {
            registrant(3)
        })
        .unwrap();
        assert_eq!(reg.len(), 2);
    }

    /// The indexed collision check gives the result of the scan it replaces: `names_collide`
    /// against every registered descriptor in name order, stopping at the first error or
    /// collision (untranslatable names included).
    #[cfg(feature = "prometheus")]
    #[test]
    fn indexed_collision_check_matches_the_pairwise_scan() {
        use crate::encode::prometheus::names_collide;
        use pawells_core::testing::XorShift;

        let long = "l".repeat(252);
        let names = [
            "a.b",
            "a_b",
            "a_b_total",
            "a.b.total",
            "c",
            "c_seconds",
            "c.bucket",
            "c_count",
            "d",
            "d_ratio",
            &long,
        ];
        let kinds = [
            InstrumentKind::Counter,
            InstrumentKind::Gauge,
            InstrumentKind::Histogram,
            InstrumentKind::UpDownCounter,
        ];
        let units = ["", "s", "1"];
        for seed in 1..400_u64 {
            let mut rng = XorShift::new(seed);
            let (reg, _, _) = registry();
            let mut reference: BTreeMap<String, Descriptor> = BTreeMap::new();
            for _ in 0..10 {
                let pick = |rng: &mut XorShift, len: usize| {
                    usize::try_from(rng.below(u64::try_from(len).unwrap())).unwrap()
                };
                let name = names[pick(&mut rng, names.len())];
                let kind = kinds[pick(&mut rng, kinds.len())];
                let unit = units[pick(&mut rng, units.len())];
                let d = Descriptor::builder(name, kind).unit(unit).build().unwrap();
                let expected = if let Some(existing) = reference.get(name) {
                    if existing.compatible(&d) {
                        Ok(false)
                    } else {
                        Err(TelemetryError::ConflictingDescriptor)
                    }
                } else {
                    let mut outcome = Ok(true);
                    for other in reference.values() {
                        match names_collide(other, &d) {
                            Ok(false) => {}
                            Ok(true) => {
                                outcome = Err(TelemetryError::ConflictingDescriptor);
                                break;
                            }
                            Err(error) => {
                                outcome = Err(error);
                                break;
                            }
                        }
                    }
                    outcome
                };
                if expected == Ok(true) {
                    reference.insert(name.to_owned(), d.clone());
                }
                let actual = reg.register("s", d, || registrant(0)).map(|r| r.created);
                assert_eq!(actual, expected, "seed {seed}, name {name}");
            }
            assert_eq!(reg.len(), reference.len(), "seed {seed}");
        }
    }

    #[cfg(feature = "prometheus")]
    #[test]
    fn an_untranslatable_first_instrument_blocks_later_ones_as_before() {
        let (reg, _, _) = registry();
        let long = "l".repeat(252);
        reg.register("s", desc(&long, InstrumentKind::Counter), || registrant(1))
            .unwrap();
        let err = reg
            .register("s", desc("zzz", InstrumentKind::Gauge), || registrant(2))
            .err();
        assert_eq!(err, Some(TelemetryError::InvalidName));
        let err = reg
            .register(
                "s",
                desc(&format!("{long}x"), InstrumentKind::Counter),
                || registrant(3),
            )
            .err();
        assert_eq!(err, Some(TelemetryError::InvalidName));
        assert_eq!(reg.len(), 1);
    }

    #[cfg(not(feature = "prometheus"))]
    #[test]
    fn without_prometheus_translated_names_are_not_checked() {
        let (reg, _, _) = registry();
        reg.register("s", desc("jobs.done", InstrumentKind::Counter), || {
            registrant(1)
        })
        .unwrap();
        reg.register("s", desc("jobs_done", InstrumentKind::Counter), || {
            registrant(2)
        })
        .unwrap();
        assert_eq!(reg.len(), 2);
    }
}
