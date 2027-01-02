//! Meter, instruments and their builders.
//!
//! A [`Meter`] registers instruments in the registry of its `Telemetry` and hands out cheap,
//! cloneable handles. Counters, up-down counters and gauges record into per-series atomics; a
//! bound handle resolves its series once and then records with one atomic operation.

use std::borrow::Cow;
#[cfg(feature = "redaction")]
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
#[cfg(feature = "redaction")]
use std::sync::{PoisonError, RwLock};

use pawells_core::clock::Clock;

use crate::attributes::{AttributeLimits, Attributes, Value};
use crate::context::Context;
use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::error::TelemetryError;
use crate::metrics::aggregation::{Cell, CounterCell, GaugeCell, SeriesMap, UpDownCell};
use crate::metrics::descriptor::{DEFAULT_MAX_SERIES, Descriptor, InstrumentKind, ValueType};
use crate::metrics::exemplar::ExemplarReservoir;
use crate::metrics::registry::{Collect, Registrant, Registry};
use crate::metrics::snapshot::{GaugePoint, NumberValue, Point, SumPoint};
#[cfg(feature = "redaction")]
use crate::redaction::AttributePolicy;

mod histogram;
mod observable;

pub use histogram::*;
pub use observable::*;

/// Implementation details shared with the sibling instrument modules. Nothing here is public.
pub(crate) mod sealed {
    use super::{Meter, TelemetryError, ValueType};

    /// Marks the closed set of numeric types an instrument accepts.
    pub trait Sealed {}

    /// Numeric types a counter accepts.
    pub trait CounterValue: super::Number {
        /// Value type recorded in the descriptor.
        const VALUE_TYPE: ValueType;
        /// False for a value a counter drops (negative or not finite).
        fn is_valid(self) -> bool;
        /// The value when it is an unsigned integer, `None` for a float.
        fn unsigned(self) -> Option<u64>;
        /// The value as a float (read only when `unsigned` is `None`).
        fn float(self) -> f64;
    }

    /// Numeric types an up-down counter accepts.
    pub trait UpDownValue: super::Number {
        /// Value type recorded in the descriptor.
        const VALUE_TYPE: ValueType;
        /// False for a value an up-down counter drops (not finite).
        fn is_valid(self) -> bool;
        /// The value when it is a signed integer, `None` for a float.
        fn signed(self) -> Option<i64>;
        /// The value as a float (read only when `signed` is `None`).
        fn float(self) -> f64;
    }

    /// What a builder collected; turned into a descriptor at registration.
    #[derive(Debug, Clone)]
    pub struct Spec {
        pub(crate) name: String,
        pub(crate) description: String,
        pub(crate) unit: String,
        pub(crate) labels: Vec<String>,
        pub(crate) buckets: Option<Vec<f64>>,
        pub(crate) series_limit: usize,
    }

    /// An instrument a builder can create.
    pub trait Create: Sized + Clone + Send + Sync + 'static {
        /// Registers (or finds) the instrument described by `spec` on `meter`.
        fn create(meter: &Meter, spec: Spec) -> Result<Self, TelemetryError>;
    }
}

use sealed::Spec;

/// Adds a counter increment to its cell.
fn counter_add<T: sealed::CounterValue>(value: T, cell: &CounterCell) {
    match value.unsigned() {
        Some(n) => cell.add_u64(n),
        None => cell.add_f64(value.float()),
    }
}

/// The increment as the value of an exemplar.
fn counter_exemplar_value<T: sealed::CounterValue>(value: T) -> f64 {
    match value.unsigned() {
        // Exemplar values are informational: above 2^53 the cast rounds to the nearest f64,
        // and that precision loss is accepted (the counter itself keeps the exact u64).
        Some(n) => n as f64,
        None => value.float(),
    }
}

/// Reads a counter cell as the snapshot number of its value type.
fn counter_read<T: sealed::CounterValue>(cell: &CounterCell) -> NumberValue {
    match T::VALUE_TYPE {
        ValueType::Int => NumberValue::Int(i64::try_from(cell.value_u64()).unwrap_or(i64::MAX)),
        _ => NumberValue::Float(cell.value_f64()),
    }
}

/// Adds an up-down increment to its cell.
fn up_down_add<T: sealed::UpDownValue>(value: T, cell: &UpDownCell) {
    match value.signed() {
        Some(n) => cell.add_i64(n),
        None => cell.add_f64(value.float()),
    }
}

/// Reads an up-down cell as the snapshot number of its value type.
fn up_down_read<T: sealed::UpDownValue>(cell: &UpDownCell) -> NumberValue {
    match T::VALUE_TYPE {
        ValueType::Int => NumberValue::Int(cell.value_i64()),
        _ => NumberValue::Float(cell.value_f64()),
    }
}

/// A numeric type an instrument records: `u64`, `i64` or `f64`.
///
/// The trait is sealed. A counter takes `u64` or `f64`, an up-down counter `i64` or `f64`; the
/// other pairings do not build.
pub trait Number: sealed::Sealed + Copy + Send + Sync + 'static {}

impl sealed::Sealed for u64 {}
impl sealed::Sealed for i64 {}
impl sealed::Sealed for f64 {}
impl Number for u64 {}
impl Number for i64 {}
impl Number for f64 {}

impl sealed::CounterValue for u64 {
    const VALUE_TYPE: ValueType = ValueType::Int;

    fn is_valid(self) -> bool {
        true
    }

    fn unsigned(self) -> Option<u64> {
        Some(self)
    }

    fn float(self) -> f64 {
        0.0
    }
}

impl sealed::CounterValue for f64 {
    const VALUE_TYPE: ValueType = ValueType::Float;

    fn is_valid(self) -> bool {
        self.is_finite() && self >= 0.0
    }

    fn unsigned(self) -> Option<u64> {
        None
    }

    fn float(self) -> f64 {
        self
    }
}

impl sealed::UpDownValue for i64 {
    const VALUE_TYPE: ValueType = ValueType::Int;

    fn is_valid(self) -> bool {
        true
    }

    fn signed(self) -> Option<i64> {
        Some(self)
    }

    fn float(self) -> f64 {
        0.0
    }
}

impl sealed::UpDownValue for f64 {
    const VALUE_TYPE: ValueType = ValueType::Float;

    fn is_valid(self) -> bool {
        self.is_finite()
    }

    fn signed(self) -> Option<i64> {
        None
    }

    fn float(self) -> f64 {
        self
    }
}

/// An instrument that [`InstrumentBuilder::build`] can create. Sealed.
pub trait Instrument: sealed::Create {}

impl<T: sealed::Create> Instrument for T {}

/// State a `Telemetry` shares with its meters: the registry, the clock, the drop counters and, with
/// feature `redaction`, the attribute policy.
pub(crate) struct MeterCore {
    registry: Registry,
    clock: Arc<dyn Clock + Send + Sync>,
    drops: Arc<DropCounters>,
    limits: AttributeLimits,
    #[cfg(feature = "redaction")]
    policy: Option<Arc<AttributePolicy>>,
}

impl MeterCore {
    /// A core with an empty registry and no attribute policy.
    pub(crate) fn new(clock: Arc<dyn Clock + Send + Sync>, drops: Arc<DropCounters>) -> Self {
        Self {
            registry: Registry::new(Arc::clone(&clock), Arc::clone(&drops)),
            clock,
            drops,
            limits: AttributeLimits::default(),
            #[cfg(feature = "redaction")]
            policy: None,
        }
    }

    /// Applies `limits` to every series key; with a policy, the policy's own limits are used.
    pub(crate) fn with_limits(mut self, limits: AttributeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Applies `policy` to label values. An unbound record runs the policy when its raw label
    /// set is not yet known to the instrument (normally when the series is created); a repeat
    /// record of a known raw label set skips the scan (see `Shared::cell`).
    #[cfg(feature = "redaction")]
    pub(crate) fn with_policy(mut self, policy: AttributePolicy) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// A factory of exemplar reservoirs that redact with the attribute policy of this core (feature
    /// `redaction`). It holds no reference to the core.
    pub(crate) fn reservoirs(&self) -> impl Fn(usize) -> ExemplarReservoir + Send + Sync + 'static {
        #[cfg(feature = "redaction")]
        let policy = self.policy.clone();
        move |slots| {
            let reservoir = ExemplarReservoir::new(slots);
            #[cfg(feature = "redaction")]
            let reservoir = match &policy {
                Some(policy) => reservoir.with_policy(Arc::clone(policy)),
                None => reservoir,
            };
            reservoir
        }
    }

    /// The registry every meter of this core registers in.
    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }
}

impl MeterCore {
    /// The injected clock.
    pub(crate) fn clock(&self) -> &Arc<dyn Clock + Send + Sync> {
        &self.clock
    }

    /// The shared drop counters.
    pub(crate) fn drops(&self) -> &Arc<DropCounters> {
        &self.drops
    }
}

impl fmt::Debug for MeterCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeterCore")
            .field("registry", &self.registry)
            .finish_non_exhaustive()
    }
}

/// Creates instruments under one scope.
///
/// A meter is a cheap handle (`Clone`, `Send + Sync`); library crates take a `Meter`, never a global.
/// Instrument names are global to the registry: the scope is metadata of the first registration.
/// `Debug` prints the scope only.
#[derive(Clone)]
pub struct Meter {
    scope: &'static str,
    core: Arc<MeterCore>,
}

impl Meter {
    /// A meter for `scope` over `core`.
    pub(crate) fn new(scope: &'static str, core: Arc<MeterCore>) -> Self {
        Self { scope, core }
    }

    /// The monotonic reading of the clock this meter's `Telemetry` was built with, in nanoseconds.
    ///
    /// It is the clock behind `Histogram::start_timer`, so a caller that times an operation itself
    /// (for example an instrumented handler) measures against the same source, and a test that
    /// configured a `ManualClock` advances it. Subtract two readings to get an elapsed time.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Resource, Telemetry};
    ///
    /// let clock = Arc::new(ManualClock::new(0));
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(clock.clone())
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let meter = telemetry.meter("docs");
    /// let start = meter.monotonic_nanos();
    /// clock.advance(Duration::from_millis(5));
    /// assert_eq!(meter.monotonic_nanos() - start, 5_000_000);
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    #[must_use]
    pub fn monotonic_nanos(&self) -> u64 {
        self.core.clock().monotonic_nanos()
    }
}

impl Meter {
    /// A builder for an instrument of type `I` named `name`.
    pub(crate) fn builder<I>(&self, name: &str) -> InstrumentBuilder<I> {
        InstrumentBuilder {
            meter: self.clone(),
            spec: Spec {
                name: name.to_owned(),
                description: String::new(),
                unit: String::new(),
                labels: Vec::new(),
                buckets: None,
                series_limit: DEFAULT_MAX_SERIES,
            },
            _instrument: PhantomData,
        }
    }

    /// Registers the instrument described by `spec`, or returns the existing one when an identical
    /// descriptor is already registered.
    ///
    /// `make_cell` builds the cell of each new series; `wrap` builds the handle from the shared
    /// series state. The returned handle is also the collector of the instrument.
    pub(crate) fn register_cells<C, I>(
        &self,
        spec: &Spec,
        kind: InstrumentKind,
        value_type: ValueType,
        make_cell: impl Fn(u64) -> C + Send + Sync + 'static,
        wrap: impl FnOnce(Arc<Shared<C>>) -> I,
    ) -> Result<I, TelemetryError>
    where
        C: Cell,
        I: Collect + Clone + Send + Sync + 'static,
    {
        let descriptor = spec.descriptor(kind, value_type)?;
        let shared_source = descriptor.clone();
        let registered = self.core.registry.register(self.scope, descriptor, || {
            let shared = Shared::new(&shared_source, spec.series_limit, &self.core, make_cell);
            let instrument = wrap(Arc::new(shared));
            Registrant {
                collector: Arc::new(instrument.clone()),
                handle: Arc::new(instrument),
            }
        })?;
        registered
            .handle
            .downcast_ref::<I>()
            .cloned()
            .ok_or(TelemetryError::ConflictingDescriptor)
    }

    /// A counter named `name`; `T` is `u64` or `f64`.
    ///
    /// Describe it with the builder methods and finish with `build`. A negative or non-finite
    /// increment is dropped and counted `invalid_value`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Attributes, Resource, Telemetry};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let meter = telemetry.meter("docs");
    /// let jobs = meter.counter::<u64>("jobs.done").description("Jobs done.").build()?;
    /// jobs.add(2, &Attributes::new());
    /// jobs.add(3, &Attributes::new());
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    pub fn counter<T: sealed::CounterValue>(&self, name: &str) -> InstrumentBuilder<Counter<T>> {
        self.builder(name)
    }

    /// An up-down counter named `name`; `T` is `i64` or `f64`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Attributes, Resource, Telemetry};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let meter = telemetry.meter("docs");
    /// let in_flight = meter.up_down_counter::<i64>("requests.in_flight").build()?;
    /// in_flight.add(1, &Attributes::new());
    /// in_flight.add(-1, &Attributes::new());
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    pub fn up_down_counter<T: sealed::UpDownValue>(
        &self,
        name: &str,
    ) -> InstrumentBuilder<UpDownCounter<T>> {
        self.builder(name)
    }

    /// A gauge named `name` that keeps the last `f64` set per series.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Attributes, Resource, Telemetry};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let meter = telemetry.meter("docs");
    /// let depth = meter.gauge("queue.depth").label_names(&["queue"]).build()?;
    /// depth.set(4.0, &Attributes::new());
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    pub fn gauge(&self, name: &str) -> InstrumentBuilder<Gauge> {
        self.builder(name)
    }
}

impl fmt::Debug for Meter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Meter").field("scope", &self.scope).finish()
    }
}

impl Spec {
    /// Validates the spec as a descriptor of `kind` and `value_type`.
    pub(crate) fn descriptor(
        &self,
        kind: InstrumentKind,
        value_type: ValueType,
    ) -> Result<Descriptor, TelemetryError> {
        let mut builder = Descriptor::builder(self.name.clone(), kind)
            .description(self.description.clone())
            .unit(self.unit.clone())
            .value_type(value_type)
            .labels(self.labels.iter().cloned());
        if let Some(buckets) = &self.buckets {
            builder = builder.buckets(buckets.clone());
        }
        builder.build()
    }
}

/// Builds an instrument of type `I` from a [`Meter`].
///
/// Labels are a closed set declared with [`label_names`](Self::label_names); records carrying other
/// keys drop them and count `unknown_label`. `build` registers the instrument: an identical
/// descriptor returns a handle to the existing instrument, a different one is
/// `TelemetryError::ConflictingDescriptor`. `Debug` prints the instrument name only.
#[must_use]
pub struct InstrumentBuilder<I> {
    meter: Meter,
    spec: Spec,
    _instrument: PhantomData<fn() -> I>,
}

impl<I> InstrumentBuilder<I> {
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

    /// Sets histogram bucket bounds; `build` rejects them for other instruments.
    pub fn buckets(mut self, bounds: &[f64]) -> Self {
        self.spec.buckets = Some(bounds.to_vec());
        self
    }

    /// Sets the most series this instrument keeps before folding into the overflow series
    /// (default [`DEFAULT_MAX_SERIES`]).
    pub fn series_limit(mut self, limit: usize) -> Self {
        self.spec.series_limit = limit;
        self
    }
}

impl<I: Instrument> InstrumentBuilder<I> {
    /// Validates the descriptor and registers the instrument.
    ///
    /// # Errors
    ///
    /// - `InvalidName`, `InvalidLabel`, `InvalidBuckets`: the name, a label, the unit or the bounds
    ///   break the descriptor rules.
    /// - `ConflictingDescriptor`: the name is registered with a different descriptor.
    /// - `LimitExceeded`: the registry holds the maximum number of descriptors.
    pub fn build(self) -> Result<I, TelemetryError> {
        I::create(&self.meter, self.spec)
    }
}

impl<I> fmt::Debug for InstrumentBuilder<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentBuilder")
            .field("name", &self.spec.name)
            .finish()
    }
}

/// Limits that never cut: used to filter by label before the real limits are applied.
const UNBOUNDED: AttributeLimits = AttributeLimits {
    max_attributes: usize::MAX,
    max_key_len: usize::MAX,
    max_value_len: usize::MAX,
    max_array_len: usize::MAX,
};

/// True when `attrs` already satisfies `limits`, so normalising would change nothing.
fn fits(attrs: &Attributes, limits: &AttributeLimits) -> bool {
    attrs.len() <= limits.max_attributes
        && attrs.iter().all(|(key, value)| {
            key.as_str().len() <= limits.max_key_len
                && match value {
                    Value::Str(text) => text.len() <= limits.max_value_len,
                    Value::Strs(items) => {
                        items.len() <= limits.max_array_len
                            && items.iter().all(|s| s.len() <= limits.max_value_len)
                    }
                    _ => true,
                }
        })
}

/// Cells by raw (declared-only, unredacted) label set.
#[cfg(feature = "redaction")]
type RawIndex<C> = BTreeMap<Attributes, Arc<C>>;

/// Series state shared by an instrument, its bound handles and its collector.
pub(crate) struct Shared<C: Cell> {
    name: String,
    labels: Vec<String>,
    series: SeriesMap<C>,
    core: Arc<MeterCore>,
    /// With an attribute policy: the cell each raw (declared-only, unredacted) label set
    /// resolved to, so a repeat unbound record skips the policy scan. Holds only label sets that
    /// resolved to a regular series and that the policy's size limits did not cut, and at most as
    /// many entries as the series limit; any other record applies the policy and looks the
    /// series up as without the index.
    #[cfg(feature = "redaction")]
    raw: RwLock<RawIndex<C>>,
}

impl<C: Cell> Shared<C> {
    /// Series state for `descriptor`, keeping at most `series_limit` regular series.
    pub(crate) fn new(
        descriptor: &Descriptor,
        series_limit: usize,
        core: &Arc<MeterCore>,
        make_cell: impl Fn(u64) -> C + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: descriptor.name().to_owned(),
            labels: descriptor.labels().to_vec(),
            series: SeriesMap::new(
                series_limit,
                Arc::clone(core.clock()),
                Arc::clone(core.drops()),
                make_cell,
            ),
            core: Arc::clone(core),
            #[cfg(feature = "redaction")]
            raw: RwLock::new(BTreeMap::new()),
        }
    }

    /// The instrument name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Counts `n` dropped records of `reason`.
    pub(crate) fn record_drop(&self, reason: Reason, n: usize) {
        self.core.drops.record(
            Signal::Metrics,
            reason,
            u64::try_from(n).unwrap_or(u64::MAX),
        );
    }

    /// Every series in attribute order.
    pub(crate) fn entries(&self) -> Vec<(Attributes, Arc<C>)> {
        self.series.entries()
    }

    /// Offers `value`, measured in `bucket` of `reservoir`, with the ambient span to the reservoir.
    ///
    /// With no ambient span, or an unsampled one, this reads thread-local state and returns: no
    /// lock is taken and nothing is allocated. Within a sampled span, an offer the reservoir
    /// rate-limits is rejected from atomics: it takes no lock and `filtered` does not run.
    /// `filtered` runs only for an offer that may store.
    pub(crate) fn capture<'a>(
        &self,
        reservoir: &ExemplarReservoir,
        bucket: usize,
        value: f64,
        filtered: impl FnOnce() -> Cow<'a, Attributes>,
    ) {
        let cx = Context::current();
        if cx.span_context().is_none_or(|span| !span.sampled) {
            return;
        }
        let clock: &dyn Clock = &**self.core.clock();
        let _ = reservoir.offer(bucket, value, &cx, filtered, clock);
    }

    /// The attributes of a record that the series key drops: the keys the instrument does not
    /// declare. They become the filtered attributes of an exemplar.
    pub(crate) fn filtered<'a>(&self, attrs: &'a Attributes) -> Cow<'a, Attributes> {
        let mut dropped = attrs
            .iter()
            .filter(|(key, _)| !self.declares(key.as_str()))
            .peekable();
        if dropped.peek().is_none() {
            return Cow::Owned(Attributes::new());
        }
        let pairs = dropped.map(|(key, value)| (key.clone(), value.clone()));
        Cow::Owned(Attributes::normalize(pairs, &UNBOUNDED).0)
    }

    /// The cell for `attrs`: undeclared keys are dropped (`unknown_label`), limits applied
    /// (`limits`) and, with feature `redaction` and a policy, the values redacted. A series beyond
    /// the limit resolves to the overflow cell.
    ///
    /// With a policy, the declared-only raw label set is looked up in the raw index first: a hit
    /// returns the cell without running the policy, and only a miss redacts and keys the series.
    /// Drop counts match a scan on every call: a set the policy's limits cut (`limits`) or that
    /// folded into overflow (`cardinality`) is never indexed, so it is scanned and counted again.
    pub(crate) fn cell(&self, attrs: &Attributes) -> Arc<C> {
        #[cfg(feature = "redaction")]
        if let Some(policy) = &self.core.policy {
            return self.cell_with_policy(policy, attrs);
        }
        self.series.get_or_create(&self.key(attrs))
    }

    /// [`cell`](Self::cell) with an attribute policy, through the raw index.
    #[cfg(feature = "redaction")]
    fn cell_with_policy(&self, policy: &AttributePolicy, attrs: &Attributes) -> Arc<C> {
        let unknown = self.unknown(attrs);
        self.record_drop(Reason::UnknownLabel, unknown);
        let declared = self.declared(attrs, unknown);
        {
            let raw = self.raw.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(cell) = raw.get(declared.as_ref()) {
                return Arc::clone(cell);
            }
        }
        let (clean, stats) = policy.apply(&declared);
        let limited = stats.limits.total();
        self.record_drop(Reason::Limits, limited);
        let (cell, folded) = self.series.resolve(&clean);
        if !folded && limited == 0 {
            let mut raw = self.raw.write().unwrap_or_else(PoisonError::into_inner);
            if raw.len() < self.series.limit() {
                raw.entry(declared.into_owned())
                    .or_insert_with(|| Arc::clone(&cell));
            }
        }
        cell
    }

    /// Entries held by the raw index, for tests.
    #[cfg(all(test, feature = "redaction"))]
    fn raw_len(&self) -> usize {
        self.raw
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The cell for an already normalised series key (from [`key`](Self::key)); a series beyond
    /// the limit resolves to the overflow cell.
    pub(crate) fn cell_for_key(&self, key: &Attributes) -> Arc<C> {
        self.series.get_or_create(key)
    }

    /// Keeps only the series for which `keep` returns true; see [`SeriesMap::retain`].
    pub(crate) fn retain(&self, keep: impl FnMut(&Attributes, &C) -> bool) {
        self.series.retain(keep);
        // A removed series must not stay reachable through the raw index.
        #[cfg(feature = "redaction")]
        self.raw
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Whether `attrs` is the key of the overflow series.
    pub(crate) fn is_overflow(&self, attrs: &Attributes) -> bool {
        self.series.is_overflow(attrs)
    }

    /// The normalised series key for `attrs`; borrows `attrs` when nothing changes. Counts
    /// `unknown_label` and `limits` drops like [`cell`](Self::cell).
    pub(crate) fn key<'a>(&self, attrs: &'a Attributes) -> Cow<'a, Attributes> {
        let unknown = self.unknown(attrs);
        self.record_drop(Reason::UnknownLabel, unknown);
        #[cfg(feature = "redaction")]
        if let Some(policy) = &self.core.policy {
            let declared = self.declared(attrs, unknown);
            let (clean, stats) = policy.apply(&declared);
            self.record_drop(Reason::Limits, stats.limits.total());
            return Cow::Owned(clean);
        }
        let limits = &self.core.limits;
        if unknown == 0 && fits(attrs, limits) {
            return Cow::Borrowed(attrs);
        }
        let (limited, report) = self.declared(attrs, unknown).limited(limits);
        self.record_drop(Reason::Limits, report.total());
        Cow::Owned(limited)
    }

    /// The number of keys of `attrs` the instrument does not declare.
    fn unknown(&self, attrs: &Attributes) -> usize {
        attrs
            .iter()
            .filter(|(key, _)| !self.declares(key.as_str()))
            .count()
    }

    /// `attrs` without the keys the instrument does not declare.
    fn declared<'a>(&self, attrs: &'a Attributes, unknown: usize) -> Cow<'a, Attributes> {
        if unknown == 0 {
            return Cow::Borrowed(attrs);
        }
        let pairs = attrs
            .iter()
            .filter(|(key, _)| self.declares(key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()));
        Cow::Owned(Attributes::normalize(pairs, &UNBOUNDED).0)
    }

    fn declares(&self, name: &str) -> bool {
        self.labels
            .binary_search_by(|label| label.as_str().cmp(name))
            .is_ok()
    }
}

impl<C: Cell> fmt::Debug for Shared<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared").field("name", &self.name).finish()
    }
}

/// A monotonic sum. `T` is `u64` or `f64`.
///
/// Clone is cheap and every clone records into the same series. A negative or non-finite increment
/// is dropped and counted `invalid_value`. The cumulative value of a `u64` counter saturates at
/// `u64::MAX` and is reported in a snapshot clamped to `i64::MAX`. `Debug` prints the name only.
pub struct Counter<T> {
    shared: Arc<Shared<CounterCell>>,
    _value: PhantomData<fn(T)>,
}

impl<T> Clone for Counter<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::CounterValue> Counter<T> {
    /// Adds `value` to the series for `attrs`.
    pub fn add(&self, value: T, attrs: &Attributes) {
        if !value.is_valid() {
            self.shared.record_drop(Reason::InvalidValue, 1);
            return;
        }
        let cell = self.shared.cell(attrs);
        counter_add(value, &cell);
        self.shared
            .capture(cell.exemplars(), 0, counter_exemplar_value(value), || {
                self.shared.filtered(attrs)
            });
    }

    /// Resolves the series for `attrs` once; the handle then adds with one atomic operation.
    ///
    /// A series that folds into the overflow series counts one `cardinality` drop at bind time.
    ///
    /// Bound handles are the scalable path for a hot series recorded from many threads: an
    /// unbound [`add`](Self::add) looks the series up under the instrument's shared lock on every
    /// call, a bound handle never touches that lock.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Attributes, Resource, Telemetry};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let meter = telemetry.meter("docs");
    /// let jobs = meter.counter::<u64>("jobs.done").build()?;
    /// let bound = jobs.bind(&Attributes::new());
    /// bound.add(1);
    /// bound.add(1);
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    pub fn bind(&self, attrs: &Attributes) -> BoundCounter<T> {
        BoundCounter {
            shared: Arc::clone(&self.shared),
            cell: self.shared.cell(attrs),
            filtered: Arc::new(self.shared.filtered(attrs).into_owned()),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::CounterValue> Collect for Counter<T> {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        self.shared
            .entries()
            .into_iter()
            .map(|(attrs, cell)| {
                SumPoint::new(
                    attrs,
                    cell.start_time_unix_nano(),
                    time_unix_nano,
                    true,
                    counter_read::<T>(&cell),
                )
                .with_exemplars(
                    cell.exemplars()
                        .snapshot()
                        .into_iter()
                        .map(|(_, e)| e)
                        .collect(),
                )
                .into()
            })
            .collect()
    }
}

impl<T: sealed::CounterValue> sealed::Create for Counter<T> {
    fn create(meter: &Meter, spec: Spec) -> Result<Self, TelemetryError> {
        meter.register_cells(
            &spec,
            InstrumentKind::Counter,
            T::VALUE_TYPE,
            {
                let reservoirs = meter.core.reservoirs();
                move |start| CounterCell::with_reservoir(start, reservoirs(1))
            },
            |shared| Counter {
                shared,
                _value: PhantomData,
            },
        )
    }
}

impl<T> fmt::Debug for Counter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Counter")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// A [`Counter`] bound to one series. Clone is cheap; `Debug` prints the name only.
pub struct BoundCounter<T> {
    shared: Arc<Shared<CounterCell>>,
    cell: Arc<CounterCell>,
    filtered: Arc<Attributes>,
    _value: PhantomData<fn(T)>,
}

impl<T> Clone for BoundCounter<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            cell: Arc::clone(&self.cell),
            filtered: Arc::clone(&self.filtered),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::CounterValue> BoundCounter<T> {
    /// Adds `value` to the bound series.
    pub fn add(&self, value: T) {
        if value.is_valid() {
            counter_add(value, &self.cell);
            self.shared.capture(
                self.cell.exemplars(),
                0,
                counter_exemplar_value(value),
                || Cow::Borrowed(&*self.filtered),
            );
        } else {
            self.shared.record_drop(Reason::InvalidValue, 1);
        }
    }
}

impl<T> fmt::Debug for BoundCounter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundCounter")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// A sum that may fall. `T` is `i64` or `f64`.
///
/// Clone is cheap and every clone records into the same series. A non-finite `f64` is dropped and
/// counted `invalid_value`; `i64` sums saturate at the `i64` bounds. `Debug` prints the name only.
pub struct UpDownCounter<T> {
    shared: Arc<Shared<UpDownCell>>,
    _value: PhantomData<fn(T)>,
}

impl<T> Clone for UpDownCounter<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::UpDownValue> UpDownCounter<T> {
    /// Adds `value` (which may be negative) to the series for `attrs`.
    pub fn add(&self, value: T, attrs: &Attributes) {
        if !value.is_valid() {
            self.shared.record_drop(Reason::InvalidValue, 1);
            return;
        }
        up_down_add(value, &self.shared.cell(attrs));
    }

    /// Resolves the series for `attrs` once; the handle then adds with one atomic operation.
    pub fn bind(&self, attrs: &Attributes) -> BoundUpDownCounter<T> {
        BoundUpDownCounter {
            shared: Arc::clone(&self.shared),
            cell: self.shared.cell(attrs),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::UpDownValue> Collect for UpDownCounter<T> {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        self.shared
            .entries()
            .into_iter()
            .map(|(attrs, cell)| {
                SumPoint::new(
                    attrs,
                    cell.start_time_unix_nano(),
                    time_unix_nano,
                    false,
                    up_down_read::<T>(&cell),
                )
                .into()
            })
            .collect()
    }
}

impl<T: sealed::UpDownValue> sealed::Create for UpDownCounter<T> {
    fn create(meter: &Meter, spec: Spec) -> Result<Self, TelemetryError> {
        meter.register_cells(
            &spec,
            InstrumentKind::UpDownCounter,
            T::VALUE_TYPE,
            UpDownCell::new,
            |shared| UpDownCounter {
                shared,
                _value: PhantomData,
            },
        )
    }
}

impl<T> fmt::Debug for UpDownCounter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpDownCounter")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// An [`UpDownCounter`] bound to one series. Clone is cheap; `Debug` prints the name only.
pub struct BoundUpDownCounter<T> {
    shared: Arc<Shared<UpDownCell>>,
    cell: Arc<UpDownCell>,
    _value: PhantomData<fn(T)>,
}

impl<T> Clone for BoundUpDownCounter<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            cell: Arc::clone(&self.cell),
            _value: PhantomData,
        }
    }
}

impl<T: sealed::UpDownValue> BoundUpDownCounter<T> {
    /// Adds `value` (which may be negative) to the bound series.
    pub fn add(&self, value: T) {
        if value.is_valid() {
            up_down_add(value, &self.cell);
        } else {
            self.shared.record_drop(Reason::InvalidValue, 1);
        }
    }
}

impl<T> fmt::Debug for BoundUpDownCounter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundUpDownCounter")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// The last `f64` set per series.
///
/// Clone is cheap and every clone records into the same series. Any `f64` is stored, `NaN` and
/// the infinities included. A series reads `0.0` until its first set. `Debug` prints the name only.
#[derive(Clone)]
pub struct Gauge {
    shared: Arc<Shared<GaugeCell>>,
}

impl Gauge {
    /// Sets the series for `attrs` to `value`.
    pub fn set(&self, value: f64, attrs: &Attributes) {
        self.shared.cell(attrs).set(value);
    }

    /// Resolves the series for `attrs` once; the handle then sets with one atomic store.
    pub fn bind(&self, attrs: &Attributes) -> BoundGauge {
        BoundGauge {
            shared: Arc::clone(&self.shared),
            cell: self.shared.cell(attrs),
        }
    }
}

impl Collect for Gauge {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        self.shared
            .entries()
            .into_iter()
            .map(|(attrs, cell)| {
                GaugePoint::new(
                    attrs,
                    cell.start_time_unix_nano(),
                    time_unix_nano,
                    NumberValue::Float(cell.value()),
                )
                .into()
            })
            .collect()
    }
}

impl sealed::Create for Gauge {
    fn create(meter: &Meter, spec: Spec) -> Result<Self, TelemetryError> {
        meter.register_cells(
            &spec,
            InstrumentKind::Gauge,
            ValueType::Float,
            GaugeCell::new,
            |shared| Gauge { shared },
        )
    }
}

impl fmt::Debug for Gauge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gauge")
            .field("name", &self.shared.name())
            .finish()
    }
}

/// A [`Gauge`] bound to one series. Clone is cheap; `Debug` prints the name only.
#[derive(Clone)]
pub struct BoundGauge {
    shared: Arc<Shared<GaugeCell>>,
    cell: Arc<GaugeCell>,
}

impl BoundGauge {
    /// Sets the bound series to `value`.
    pub fn set(&self, value: f64) {
        self.cell.set(value);
    }
}

impl fmt::Debug for BoundGauge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundGauge")
            .field("name", &self.shared.name())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::snapshot::{Family, Point};
    use pawells_core::clock::ManualClock;
    use pawells_core::testing::XorShift;
    use std::collections::BTreeMap;
    use std::thread;

    const THREADS: u64 = 8;
    const PER_THREAD: u64 = 20_000;

    struct Fixture {
        meter: Meter,
        drops: Arc<DropCounters>,
        core: Arc<MeterCore>,
    }

    fn fixture_with(core: impl FnOnce(MeterCore) -> MeterCore) -> Fixture {
        let clock = Arc::new(ManualClock::new(1_000));
        let drops = Arc::new(DropCounters::new());
        let core = Arc::new(core(MeterCore::new(clock, Arc::clone(&drops))));
        Fixture {
            meter: Meter::new("test", Arc::clone(&core)),
            drops,
            core,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(|c| c)
    }

    #[test]
    fn monotonic_nanos_follows_the_injected_clock() {
        let clock = Arc::new(ManualClock::new(1_000));
        let core = Arc::new(MeterCore::new(
            Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
            Arc::new(DropCounters::new()),
        ));
        let meter = Meter::new("test", core);
        let start = meter.monotonic_nanos();
        clock.advance(std::time::Duration::from_micros(7));
        assert_eq!(meter.monotonic_nanos() - start, 7_000);
        assert_eq!(meter.clone().monotonic_nanos(), meter.monotonic_nanos());
    }

    fn attrs(pairs: &[(&str, &str)]) -> Attributes {
        Attributes::from_pairs(pairs.iter().map(|(k, v)| {
            (
                crate::attributes::Key::new(*k).expect("key"),
                Value::from(*v),
            )
        }))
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

    fn int_of(point: &Point) -> i64 {
        match point {
            Point::Sum(p) => match p.value() {
                NumberValue::Int(v) => v,
                other => panic!("not an int: {other:?}"),
            },
            other => panic!("not a sum: {other:?}"),
        }
    }

    fn float_of(point: &Point) -> f64 {
        match point {
            Point::Sum(p) => p.value().as_f64(),
            Point::Gauge(p) => p.value().as_f64(),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn handles_are_send_sync_clone() {
        fn check<T: Send + Sync + Clone + 'static>() {}
        check::<Meter>();
        check::<Counter<u64>>();
        check::<Counter<f64>>();
        check::<BoundCounter<u64>>();
        check::<UpDownCounter<i64>>();
        check::<UpDownCounter<f64>>();
        check::<BoundUpDownCounter<i64>>();
        check::<Gauge>();
        check::<BoundGauge>();
        fn send_sync<T: Send + Sync>() {}
        send_sync::<InstrumentBuilder<Gauge>>();
    }

    #[test]
    fn counter_adds_and_snapshots_in_attribute_order() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("jobs")
            .label_names(&["queue"])
            .build()
            .expect("build");
        c.add(2, &attrs(&[("queue", "b")]));
        c.add(3, &attrs(&[("queue", "a")]));
        c.add(4, &attrs(&[("queue", "a")]));
        let fam = family(&f, "jobs");
        assert_eq!(fam.scope(), "test");
        let got: Vec<(Attributes, i64)> = fam
            .points()
            .iter()
            .map(|p| (p.attributes().clone(), int_of(p)))
            .collect();
        assert_eq!(
            got,
            vec![(attrs(&[("queue", "a")]), 7), (attrs(&[("queue", "b")]), 2)]
        );
        let Point::Sum(point) = fam.points().first().expect("point") else {
            panic!("sum");
        };
        assert!(point.is_monotonic());
        assert_eq!(point.start_time_unix_nano(), 1_000);
        assert_eq!(point.time_unix_nano(), 1_000);
    }

    #[test]
    fn f64_counter_drops_invalid_values() {
        let f = fixture();
        let c = f.meter.counter::<f64>("bytes").build().expect("build");
        let none = Attributes::new();
        c.add(1.5, &none);
        c.add(-1.0, &none);
        c.add(f64::NAN, &none);
        c.add(f64::INFINITY, &none);
        c.add(f64::NEG_INFINITY, &none);
        c.add(0.0, &none);
        assert_eq!(dropped(&f, Reason::InvalidValue), 4);
        let fam = family(&f, "bytes");
        assert_eq!(fam.points().len(), 1);
        assert_eq!(float_of(fam.points().first().expect("p")), 1.5);
        let b = c.bind(&none);
        b.add(f64::NAN);
        b.add(-0.5);
        b.add(0.5);
        assert_eq!(dropped(&f, Reason::InvalidValue), 6);
        assert_eq!(
            float_of(family(&f, "bytes").points().first().expect("p")),
            2.0
        );
    }

    #[test]
    fn invalid_value_creates_no_series() {
        let f = fixture();
        let c = f
            .meter
            .counter::<f64>("x")
            .label_names(&["a"])
            .build()
            .expect("build");
        c.add(-1.0, &attrs(&[("a", "1")]));
        assert!(family(&f, "x").points().is_empty());
    }

    #[test]
    fn u64_counter_saturates_and_clamps_in_the_snapshot() {
        let f = fixture();
        let c = f.meter.counter::<u64>("big").build().expect("build");
        let none = Attributes::new();
        c.add(u64::MAX, &none);
        c.add(5, &none);
        assert_eq!(
            int_of(family(&f, "big").points().first().expect("p")),
            i64::MAX
        );
    }

    #[test]
    fn up_down_counter_goes_negative_and_is_not_monotonic() {
        let f = fixture();
        let u = f
            .meter
            .up_down_counter::<i64>("queue.depth")
            .build()
            .expect("build");
        let none = Attributes::new();
        u.add(5, &none);
        u.add(-8, &none);
        let fam = family(&f, "queue.depth");
        let Point::Sum(p) = fam.points().first().expect("p") else {
            panic!("sum");
        };
        assert!(!p.is_monotonic());
        assert_eq!(p.value(), NumberValue::Int(-3));
        let uf = f
            .meter
            .up_down_counter::<f64>("level")
            .build()
            .expect("build");
        uf.add(0.5, &none);
        uf.add(f64::NAN, &none);
        uf.add(-2.0, &none);
        assert_eq!(dropped(&f, Reason::InvalidValue), 1);
        assert_eq!(
            float_of(family(&f, "level").points().first().expect("p")),
            -1.5
        );
    }

    #[test]
    fn gauge_keeps_the_last_value() {
        let f = fixture();
        let g = f
            .meter
            .gauge("temp")
            .label_names(&["room"])
            .build()
            .expect("build");
        let room = attrs(&[("room", "a")]);
        g.set(1.0, &room);
        g.set(-4.5, &room);
        let b = g.bind(&attrs(&[("room", "b")]));
        b.set(9.0);
        let fam = family(&f, "temp");
        let got: Vec<f64> = fam.points().iter().map(float_of).collect();
        assert_eq!(got, vec![-4.5, 9.0]);
        assert!(matches!(fam.points().first(), Some(Point::Gauge(_))));
    }

    #[test]
    fn unknown_labels_are_dropped_and_counted() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("req")
            .label_names(&["method"])
            .build()
            .expect("build");
        c.add(
            1,
            &attrs(&[("method", "get"), ("user", "u1"), ("zone", "z")]),
        );
        c.add(1, &attrs(&[("method", "get")]));
        assert_eq!(dropped(&f, Reason::UnknownLabel), 2);
        let fam = family(&f, "req");
        assert_eq!(fam.points().len(), 1);
        assert_eq!(int_of(fam.points().first().expect("p")), 2);
        let bound = c.bind(&attrs(&[("nope", "x")]));
        bound.add(1);
        assert_eq!(dropped(&f, Reason::UnknownLabel), 3);
        assert_eq!(family(&f, "req").points().len(), 2);
    }

    #[test]
    fn over_long_values_are_cut_and_counted() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("req")
            .label_names(&["path"])
            .build()
            .expect("build");
        let wide = AttributeLimits {
            max_value_len: 10_000,
            ..AttributeLimits::default()
        };
        let long = "x".repeat(2_000);
        let (a, _) = Attributes::normalize(
            [(
                crate::attributes::Key::new("path").expect("key"),
                Value::from(long.as_str()),
            )],
            &wide,
        );
        c.add(1, &a);
        c.add(1, &a);
        assert_eq!(dropped(&f, Reason::Limits), 2);
        let fam = family(&f, "req");
        assert_eq!(fam.points().len(), 1);
        match fam.points().first().expect("p").attributes().get("path") {
            Some(Value::Str(s)) => assert!(s.len() <= AttributeLimits::default().max_value_len),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn duplicate_registration_shares_the_series() {
        let f = fixture();
        let a = f
            .meter
            .counter::<u64>("jobs")
            .description("d")
            .build()
            .expect("a");
        let b = f
            .meter
            .counter::<u64>("jobs")
            .description("d")
            .build()
            .expect("b");
        let none = Attributes::new();
        a.add(2, &none);
        b.add(3, &none);
        a.bind(&none).add(1);
        let fam = family(&f, "jobs");
        assert_eq!(fam.points().len(), 1);
        assert_eq!(int_of(fam.points().first().expect("p")), 6);
        assert_eq!(f.core.registry().len(), 1);
    }

    #[test]
    fn different_descriptor_conflicts() {
        let f = fixture();
        f.meter.counter::<u64>("jobs").build().expect("first");
        assert_eq!(
            f.meter.counter::<f64>("jobs").build().unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
        assert_eq!(
            f.meter
                .counter::<u64>("jobs")
                .unit("s")
                .build()
                .unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
        assert_eq!(
            f.meter.up_down_counter::<i64>("jobs").build().unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
        assert_eq!(
            f.meter.gauge("jobs").build().unwrap_err(),
            TelemetryError::ConflictingDescriptor
        );
    }

    #[test]
    fn invalid_descriptors_are_rejected_by_build() {
        let f = fixture();
        assert_eq!(
            f.meter.counter::<u64>("1bad").build().unwrap_err(),
            TelemetryError::InvalidName
        );
        assert_eq!(
            f.meter
                .counter::<u64>("ok")
                .label_names(&["le"])
                .build()
                .unwrap_err(),
            TelemetryError::InvalidLabel
        );
        assert_eq!(
            f.meter
                .counter::<u64>("ok")
                .buckets(&[1.0])
                .build()
                .unwrap_err(),
            TelemetryError::InvalidBuckets
        );
        assert_eq!(f.core.registry().len(), 0);
    }

    #[test]
    fn series_limit_folds_into_the_overflow_series() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("req")
            .label_names(&["id"])
            .series_limit(2)
            .build()
            .expect("build");
        for id in ["a", "b", "c", "d", "c"] {
            c.add(1, &attrs(&[("id", id)]));
        }
        assert_eq!(dropped(&f, Reason::Cardinality), 3);
        let fam = family(&f, "req");
        assert_eq!(fam.points().len(), 3);
        let total: i64 = fam.points().iter().map(int_of).sum();
        assert_eq!(total, 5);
        let folded = fam
            .points()
            .iter()
            .find(|p| p.attributes().get("otel.metric.overflow").is_some())
            .expect("overflow series");
        assert_eq!(int_of(folded), 3);
    }

    #[test]
    fn counter_threads_give_exact_totals() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("n")
            .label_names(&["k"])
            .build()
            .expect("build");
        let a = attrs(&[("k", "v")]);
        let bound = c.bind(&a);
        thread::scope(|s| {
            for t in 0..THREADS {
                let (c, bound, a) = (&c, &bound, &a);
                s.spawn(move || {
                    for _ in 0..PER_THREAD {
                        if t % 2 == 0 {
                            c.add(1, a);
                        } else {
                            bound.add(1);
                        }
                    }
                });
            }
        });
        let fam = family(&f, "n");
        assert_eq!(fam.points().len(), 1);
        assert_eq!(
            int_of(fam.points().first().expect("p")),
            i64::try_from(THREADS * PER_THREAD).expect("fits")
        );
    }

    #[test]
    fn up_down_and_float_threads_give_exact_totals() {
        let f = fixture();
        let u = f.meter.up_down_counter::<i64>("u").build().expect("build");
        let c = f.meter.counter::<f64>("c").build().expect("build");
        let none = Attributes::new();
        let bu = u.bind(&none);
        thread::scope(|s| {
            for t in 0..THREADS {
                let (u, c, bu, none) = (&u, &c, &bu, &none);
                s.spawn(move || {
                    for _ in 0..PER_THREAD {
                        if t % 2 == 0 {
                            u.add(2, none);
                        } else {
                            bu.add(-1);
                        }
                        c.add(0.5, none);
                    }
                });
            }
        });
        let n = i64::try_from(THREADS * PER_THREAD / 2).expect("fits");
        assert_eq!(
            int_of(family(&f, "u").points().first().expect("p")),
            2 * n - n
        );
        let total = f64::from(u32::try_from(THREADS * PER_THREAD).expect("fits")) * 0.5;
        assert_eq!(
            float_of(family(&f, "c").points().first().expect("p")),
            total
        );
    }

    #[test]
    fn concurrent_series_creation_is_exact() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("n")
            .label_names(&["k"])
            .build()
            .expect("build");
        thread::scope(|s| {
            for _ in 0..THREADS {
                let c = &c;
                s.spawn(move || {
                    for i in 0..50 {
                        c.add(1, &attrs(&[("k", &i.to_string())]));
                    }
                });
            }
        });
        let fam = family(&f, "n");
        assert_eq!(fam.points().len(), 50);
        assert!(fam.points().iter().all(|p| int_of(p) == 8));
    }

    #[test]
    fn concurrent_registration_returns_one_instrument() {
        let f = fixture();
        thread::scope(|s| {
            for _ in 0..THREADS {
                let meter = &f.meter;
                s.spawn(move || {
                    let c = meter.counter::<u64>("shared").build().expect("build");
                    for _ in 0..1_000 {
                        c.add(1, &Attributes::new());
                    }
                });
            }
        });
        assert_eq!(f.core.registry().len(), 1);
        assert_eq!(
            int_of(family(&f, "shared").points().first().expect("p")),
            8_000
        );
    }

    #[test]
    fn property_random_records_match_a_sequential_model() {
        let ids = ["a", "b", "c", "d", "e", "f"];
        for seed in 1..=20_u64 {
            let mut rng = XorShift::new(seed);
            let limit = usize::try_from(rng.below(5)).expect("small");
            let f = fixture();
            let c = f
                .meter
                .counter::<u64>("m")
                .label_names(&["id"])
                .series_limit(limit)
                .build()
                .expect("build");
            let g = f
                .meter
                .gauge("g")
                .label_names(&["id"])
                .build()
                .expect("build");
            let mut sums: BTreeMap<&str, u64> = BTreeMap::new();
            let mut gauges: BTreeMap<&str, f64> = BTreeMap::new();
            let mut overflow = 0_u64;
            let mut folds = 0_u64;
            let mut unknown = 0_u64;
            for _ in 0..1_500 {
                let id = ids
                    .get(usize::try_from(rng.below(6)).expect("small"))
                    .copied()
                    .expect("id");
                let n = rng.below(100);
                let extra = rng.below(4) == 0;
                let a = if extra {
                    unknown += 1;
                    attrs(&[("id", id), ("zz", "x")])
                } else {
                    attrs(&[("id", id)])
                };
                c.add(n, &a);
                if let Some(v) = sums.get_mut(id) {
                    *v += n;
                } else if sums.len() < limit {
                    sums.insert(id, n);
                } else {
                    overflow += n;
                    folds += 1;
                }
                let value = f64::from(u32::try_from(n).expect("small"));
                g.set(value, &attrs(&[("id", id)]));
                gauges.insert(id, value);
            }
            assert_eq!(dropped(&f, Reason::Cardinality), folds, "seed {seed}");
            assert_eq!(dropped(&f, Reason::UnknownLabel), unknown, "seed {seed}");
            let mut seen: BTreeMap<String, u64> = BTreeMap::new();
            let mut seen_overflow = 0_u64;
            for p in family(&f, "m").points() {
                let v = u64::try_from(int_of(p)).expect("non-negative");
                match p.attributes().get("id") {
                    Some(Value::Str(id)) => {
                        seen.insert(id.clone(), v);
                    }
                    _ => seen_overflow += v,
                }
            }
            let model: BTreeMap<String, u64> =
                sums.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
            assert_eq!(seen, model, "seed {seed}");
            assert_eq!(seen_overflow, overflow, "seed {seed}");
            let mut seen_gauges: BTreeMap<String, f64> = BTreeMap::new();
            for p in family(&f, "g").points() {
                if let Some(Value::Str(id)) = p.attributes().get("id") {
                    seen_gauges.insert(id.clone(), float_of(p));
                }
            }
            let model: BTreeMap<String, f64> =
                gauges.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
            assert_eq!(seen_gauges, model, "seed {seed}");
        }
    }

    #[test]
    fn debug_prints_names_only() {
        let f = fixture();
        let c = f
            .meter
            .counter::<u64>("jobs")
            .label_names(&["k"])
            .build()
            .expect("build");
        let a = attrs(&[("k", "sentinel-secret")]);
        c.add(1, &a);
        let bound = c.bind(&a);
        let g = f.meter.gauge("level").build().expect("build");
        let builder = f.meter.counter::<u64>("pending");
        for text in [
            format!("{c:?}"),
            format!("{bound:?}"),
            format!("{g:?}"),
            format!("{:?}", g.bind(&a)),
            format!("{builder:?}"),
            format!("{:?}", f.meter),
        ] {
            assert!(!text.contains("sentinel-secret"));
        }
        assert_eq!(format!("{c:?}"), "Counter { name: \"jobs\" }");
        assert_eq!(format!("{:?}", f.meter), "Meter { scope: \"test\" }");
    }

    #[cfg(feature = "redaction")]
    mod redaction {
        use super::*;

        const SECRET: &str = "sk-abcdefghijklmnopqrstuvwx";

        fn redacting() -> Fixture {
            fixture_with(|c| c.with_policy(AttributePolicy::new()))
        }

        fn all_text(fam: &Family) -> String {
            fam.points()
                .iter()
                .flat_map(|p| p.attributes().iter().map(|(_, v)| format!("{v:?}")))
                .collect()
        }

        #[test]
        fn label_values_are_redacted_before_the_series_is_keyed() {
            let f = redacting();
            let c = f
                .meter
                .counter::<u64>("req")
                .label_names(&["note"])
                .build()
                .expect("build");
            c.add(1, &attrs(&[("note", SECRET)]));
            c.add(1, &attrs(&[("note", SECRET)]));
            c.bind(&attrs(&[("note", SECRET)])).add(1);
            let fam = family(&f, "req");
            assert_eq!(fam.points().len(), 1);
            assert_eq!(int_of(fam.points().first().expect("p")), 3);
            match fam.points().first().expect("p").attributes().get("note") {
                Some(Value::Str(s)) => assert!(!s.contains(SECRET)),
                other => panic!("unexpected {other:?}"),
            }
            assert!(!all_text(&fam).contains(SECRET));
        }

        #[test]
        fn sensitive_label_names_are_rejected() {
            let f = redacting();
            assert_eq!(
                f.meter
                    .counter::<u64>("req")
                    .label_names(&["password"])
                    .build()
                    .unwrap_err(),
                TelemetryError::InvalidLabel
            );
        }

        #[test]
        fn policy_limits_are_counted() {
            let policy = AttributePolicy::new().with_limits(AttributeLimits {
                max_value_len: 16,
                ..AttributeLimits::default()
            });
            let f = fixture_with(|c| c.with_policy(policy));
            let c = f
                .meter
                .counter::<u64>("req")
                .label_names(&["p"])
                .build()
                .expect("build");
            c.add(1, &attrs(&[("p", &"y".repeat(100))]));
            assert_eq!(dropped(&f, Reason::Limits), 1);
            // A cut label set is never indexed: every record scans and counts again.
            c.add(1, &attrs(&[("p", &"y".repeat(100))]));
            assert_eq!(dropped(&f, Reason::Limits), 2);
            assert_eq!(c.shared.raw_len(), 0);
        }

        /// Calls of the counting deny predicate below; `apply` calls it once per kept key.
        static SCANS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

        fn counting_deny(_name: &str) -> bool {
            SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        }

        #[test]
        fn repeat_unbound_records_of_a_series_skip_the_policy() {
            use std::sync::atomic::Ordering;
            let f = fixture_with(|c| {
                c.with_policy(AttributePolicy::new().with_deny_keys(counting_deny))
            });
            let c = f
                .meter
                .counter::<u64>("req")
                .label_names(&["note"])
                .build()
                .expect("build");
            let secret = attrs(&[("note", SECRET), ("extra", "x")]);
            let first = c.shared.cell(&secret);
            assert_eq!(SCANS.load(Ordering::Relaxed), 1);
            for _ in 0..5 {
                c.add(1, &secret);
            }
            let again = c.shared.cell(&secret);
            assert!(Arc::ptr_eq(&first, &again));
            assert_eq!(SCANS.load(Ordering::Relaxed), 1, "a hit must not scan");
            // The undeclared key is still counted on every call.
            assert_eq!(dropped(&f, Reason::UnknownLabel), 7);
            c.add(1, &attrs(&[("note", "plain")]));
            assert_eq!(SCANS.load(Ordering::Relaxed), 2);
            assert_eq!(c.shared.raw_len(), 2);

            let fam = family(&f, "req");
            assert_eq!(fam.points().len(), 2);
            assert!(!all_text(&fam).contains(SECRET));
        }

        #[test]
        fn the_raw_index_is_bounded_and_overflow_is_unchanged() {
            let f = redacting();
            let c = f
                .meter
                .counter::<u64>("req")
                .label_names(&["note"])
                .series_limit(2)
                .build()
                .expect("build");
            // Distinct secrets redact to one clean key: one series, but the index stays capped.
            for i in 0..10 {
                c.add(
                    1,
                    &attrs(&[("note", &format!("sk-abcdefghijklmnopqrstuv{i:02}"))]),
                );
            }
            assert_eq!(family(&f, "req").points().len(), 1);
            assert_eq!(c.shared.raw_len(), 2);
            assert_eq!(dropped(&f, Reason::Cardinality), 0);

            c.add(1, &attrs(&[("note", "b")]));
            c.add(1, &attrs(&[("note", "c")]));
            c.add(1, &attrs(&[("note", "c")]));
            assert_eq!(dropped(&f, Reason::Cardinality), 2);
            assert_eq!(c.shared.raw_len(), 2);
            let fam = family(&f, "req");
            assert_eq!(fam.points().len(), 3);
            let overflow = fam
                .points()
                .iter()
                .find(|p| {
                    p.attributes()
                        .get(crate::metrics::descriptor::OVERFLOW_LABEL)
                        .is_some()
                })
                .expect("overflow series");
            assert_eq!(int_of(overflow), 2);
            assert!(!all_text(&fam).contains("sk-abcdefghijklmnopqrstuv"));
        }
    }
}
