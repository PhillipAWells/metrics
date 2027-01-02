//! Cumulative metric snapshot model.
//!
//! A [`MetricSnapshot`] is the immutable, deterministic view of every instrument at one moment:
//! the data model that aggregation produces and the encoders and exporters consume. All types are
//! `#[non_exhaustive]` with private fields; build them with the constructors. Construction sorts
//! families by name and points by attributes, so equal input gives equal output regardless of
//! insertion order. `Debug` prints names and counts only, never attribute values.

use std::fmt;
use std::sync::Arc;

use crate::attributes::Attributes;
use crate::error::TelemetryError;
use crate::ids::{SpanId, TraceId};
use crate::metrics::descriptor::{Descriptor, MAX_BUCKETS};
use crate::resource::Resource;

/// A recorded numeric value of a sum or gauge point.
///
/// # Examples
///
/// ```
/// use pawells_metrics::NumberValue;
///
/// assert_eq!(NumberValue::Int(3).as_f64(), 3.0);
/// assert_eq!(NumberValue::Float(1.5).as_f64(), 1.5);
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum NumberValue {
    /// A signed 64-bit integer.
    Int(i64),
    /// A 64-bit float.
    Float(f64),
}

impl NumberValue {
    /// The value as a float (integers beyond 2^53 lose precision).
    #[must_use]
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        }
    }
}

/// A sampled measurement that links a point to a trace.
///
/// The reservoir that fills exemplars is internal to the crate; this type is the snapshot-side
/// record. `filtered_attributes` are the attributes of the measurement that the series does not
/// carry as labels.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, Exemplar, SpanId, TraceId};
///
/// let trace: TraceId = "0af7651916cd43dd8448eb211c80319c".parse()?;
/// let span: SpanId = "b7ad6b7169203331".parse()?;
/// let e = Exemplar::new(0.25, 1_000, trace, span, Attributes::new());
/// assert_eq!(e.value(), 0.25);
/// assert_eq!(e.trace_id(), trace);
/// # Ok::<(), pawells_core::ids::IdError>(())
/// ```
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Exemplar {
    value: f64,
    time_unix_nano: u64,
    trace_id: TraceId,
    span_id: SpanId,
    filtered_attributes: Attributes,
}

impl Exemplar {
    /// An exemplar of `value` observed at `time_unix_nano` inside the given span.
    #[must_use]
    pub fn new(
        value: f64,
        time_unix_nano: u64,
        trace_id: TraceId,
        span_id: SpanId,
        filtered_attributes: Attributes,
    ) -> Self {
        Self {
            value,
            time_unix_nano,
            trace_id,
            span_id,
            filtered_attributes,
        }
    }

    /// The measured value.
    #[must_use]
    pub fn value(&self) -> f64 {
        self.value
    }

    /// Observation time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nano(&self) -> u64 {
        self.time_unix_nano
    }

    /// Trace the measurement belongs to.
    #[must_use]
    pub fn trace_id(&self) -> TraceId {
        self.trace_id
    }

    /// Span the measurement belongs to.
    #[must_use]
    pub fn span_id(&self) -> SpanId {
        self.span_id
    }

    /// Attributes of the measurement that the series does not carry.
    #[must_use]
    pub fn filtered_attributes(&self) -> &Attributes {
        &self.filtered_attributes
    }
}

/// Sorts exemplars by `(time, trace id, span id)`; the sort is stable.
fn sorted_exemplars(mut exemplars: Vec<Exemplar>) -> Vec<Exemplar> {
    exemplars.sort_by(|a, b| {
        (a.time_unix_nano, a.trace_id, a.span_id).cmp(&(b.time_unix_nano, b.trace_id, b.span_id))
    });
    exemplars
}

/// A cumulative sum point (counter, up-down counter, observable counter).
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, NumberValue, SumPoint};
///
/// let p = SumPoint::new(Attributes::new(), 10, 20, true, NumberValue::Int(7));
/// assert!(p.is_monotonic());
/// assert_eq!(p.value(), NumberValue::Int(7));
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct SumPoint {
    attributes: Attributes,
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    monotonic: bool,
    value: NumberValue,
    exemplars: Vec<Exemplar>,
}

impl SumPoint {
    /// A sum point without exemplars.
    #[must_use]
    pub fn new(
        attributes: Attributes,
        start_time_unix_nano: u64,
        time_unix_nano: u64,
        monotonic: bool,
        value: NumberValue,
    ) -> Self {
        Self {
            attributes,
            start_time_unix_nano,
            time_unix_nano,
            monotonic,
            value,
            exemplars: Vec::new(),
        }
    }

    /// Attaches exemplars, sorted by `(time, trace id, span id)`.
    #[must_use]
    pub fn with_exemplars(mut self, exemplars: Vec<Exemplar>) -> Self {
        self.exemplars = sorted_exemplars(exemplars);
        self
    }

    /// Series attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// Start of the cumulative interval, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn start_time_unix_nano(&self) -> u64 {
        self.start_time_unix_nano
    }

    /// Collection time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nano(&self) -> u64 {
        self.time_unix_nano
    }

    /// Whether the sum never decreases.
    #[must_use]
    pub fn is_monotonic(&self) -> bool {
        self.monotonic
    }

    /// The cumulative value.
    #[must_use]
    pub fn value(&self) -> NumberValue {
        self.value
    }

    /// Exemplars, sorted by `(time, trace id, span id)`.
    #[must_use]
    pub fn exemplars(&self) -> &[Exemplar] {
        &self.exemplars
    }
}

/// A gauge point (last recorded value).
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, GaugePoint, NumberValue};
///
/// let p = GaugePoint::new(Attributes::new(), 10, 20, NumberValue::Float(0.5));
/// assert_eq!(p.value(), NumberValue::Float(0.5));
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct GaugePoint {
    attributes: Attributes,
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    value: NumberValue,
}

impl GaugePoint {
    /// A gauge point.
    #[must_use]
    pub fn new(
        attributes: Attributes,
        start_time_unix_nano: u64,
        time_unix_nano: u64,
        value: NumberValue,
    ) -> Self {
        Self {
            attributes,
            start_time_unix_nano,
            time_unix_nano,
            value,
        }
    }

    /// Series attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// Start of the series, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn start_time_unix_nano(&self) -> u64 {
        self.start_time_unix_nano
    }

    /// Collection time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nano(&self) -> u64 {
        self.time_unix_nano
    }

    /// The last recorded value.
    #[must_use]
    pub fn value(&self) -> NumberValue {
        self.value
    }
}

/// A cumulative histogram point.
///
/// `bucket_counts` holds `bounds.len() + 1` entries (the last is the overflow bucket) and they
/// add up to `count`; upper bounds are inclusive.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, HistogramPoint, TelemetryError};
///
/// let p = HistogramPoint::new(Attributes::new(), 0, 5, vec![1.0, 2.0], vec![1, 2, 3], 9.5, 6)?;
/// assert_eq!(p.count(), 6);
///
/// let bad = HistogramPoint::new(Attributes::new(), 0, 5, vec![1.0, 2.0], vec![1, 2], 9.5, 3);
/// assert_eq!(bad, Err(TelemetryError::LimitExceeded));
/// # Ok::<(), TelemetryError>(())
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct HistogramPoint {
    attributes: Attributes,
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    bounds: Arc<[f64]>,
    bucket_counts: Vec<u64>,
    sum: f64,
    count: u64,
    exemplars: Vec<Exemplar>,
}

impl HistogramPoint {
    /// A histogram point without exemplars.
    ///
    /// # Errors
    ///
    /// - [`TelemetryError::InvalidBuckets`]: a bound is not finite or the bounds are not strictly
    ///   ascending.
    /// - [`TelemetryError::LimitExceeded`]: more than `MAX_BUCKETS` bounds, `bucket_counts` does
    ///   not have `bounds.len() + 1` entries, or their total differs from `count`.
    ///
    /// `bounds` is shared: an `Arc<[f64]>` (for example the bounds of a histogram instrument) is
    /// kept without copying, and a `Vec<f64>` is copied once into a shared allocation.
    pub fn new(
        attributes: Attributes,
        start_time_unix_nano: u64,
        time_unix_nano: u64,
        bounds: impl Into<Arc<[f64]>>,
        bucket_counts: Vec<u64>,
        sum: f64,
        count: u64,
    ) -> Result<Self, TelemetryError> {
        let bounds: Arc<[f64]> = bounds.into();
        if bounds.iter().any(|b| !b.is_finite())
            || bounds
                .windows(2)
                .any(|pair| matches!((pair.first(), pair.get(1)), (Some(a), Some(b)) if a >= b))
        {
            return Err(TelemetryError::InvalidBuckets);
        }
        if bounds.len() > MAX_BUCKETS || bucket_counts.len() != bounds.len().saturating_add(1) {
            return Err(TelemetryError::LimitExceeded);
        }
        let total = bucket_counts
            .iter()
            .try_fold(0_u64, |acc, n| acc.checked_add(*n))
            .ok_or(TelemetryError::LimitExceeded)?;
        if total != count {
            return Err(TelemetryError::LimitExceeded);
        }
        Ok(Self {
            attributes,
            start_time_unix_nano,
            time_unix_nano,
            bounds,
            bucket_counts,
            sum,
            count,
            exemplars: Vec::new(),
        })
    }

    /// Attaches exemplars, sorted by `(time, trace id, span id)`.
    #[must_use]
    pub fn with_exemplars(mut self, exemplars: Vec<Exemplar>) -> Self {
        self.exemplars = sorted_exemplars(exemplars);
        self
    }

    /// Series attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// Start of the cumulative interval, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn start_time_unix_nano(&self) -> u64 {
        self.start_time_unix_nano
    }

    /// Collection time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nano(&self) -> u64 {
        self.time_unix_nano
    }

    /// Bucket upper bounds (inclusive), strictly ascending.
    #[must_use]
    pub fn bounds(&self) -> &[f64] {
        &self.bounds
    }

    /// Per-bucket counts, `bounds().len() + 1` entries.
    #[must_use]
    pub fn bucket_counts(&self) -> &[u64] {
        &self.bucket_counts
    }

    /// Sum of all recorded values.
    #[must_use]
    pub fn sum(&self) -> f64 {
        self.sum
    }

    /// NumberValue of recorded values.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Exemplars, sorted by `(time, trace id, span id)`.
    #[must_use]
    pub fn exemplars(&self) -> &[Exemplar] {
        &self.exemplars
    }
}

/// One data point of a [`Family`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, GaugePoint, NumberValue, Point};
///
/// let p = Point::from(GaugePoint::new(Attributes::new(), 1, 2, NumberValue::Int(4)));
/// assert_eq!(p.time_unix_nano(), 2);
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum Point {
    /// Cumulative sum.
    Sum(SumPoint),
    /// Last value.
    Gauge(GaugePoint),
    /// Cumulative histogram.
    Histogram(HistogramPoint),
}

impl Point {
    /// Series attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        match self {
            Self::Sum(p) => p.attributes(),
            Self::Gauge(p) => p.attributes(),
            Self::Histogram(p) => p.attributes(),
        }
    }

    /// Start time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn start_time_unix_nano(&self) -> u64 {
        match self {
            Self::Sum(p) => p.start_time_unix_nano(),
            Self::Gauge(p) => p.start_time_unix_nano(),
            Self::Histogram(p) => p.start_time_unix_nano(),
        }
    }

    /// Collection time, nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nano(&self) -> u64 {
        match self {
            Self::Sum(p) => p.time_unix_nano(),
            Self::Gauge(p) => p.time_unix_nano(),
            Self::Histogram(p) => p.time_unix_nano(),
        }
    }
}

impl From<SumPoint> for Point {
    fn from(point: SumPoint) -> Self {
        Self::Sum(point)
    }
}

impl From<GaugePoint> for Point {
    fn from(point: GaugePoint) -> Self {
        Self::Gauge(point)
    }
}

impl From<HistogramPoint> for Point {
    fn from(point: HistogramPoint) -> Self {
        Self::Histogram(point)
    }
}

/// Prints the kind and the attribute count, never an attribute value.
impl fmt::Debug for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Sum(_) => "Sum",
            Self::Gauge(_) => "Gauge",
            Self::Histogram(_) => "Histogram",
        };
        f.debug_struct("Point")
            .field("kind", &kind)
            .field("attributes", &self.attributes().len())
            .finish()
    }
}

macro_rules! point_debug {
    ($($ty:ident),*) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($ty))
                    .field("attributes", &self.attributes.len())
                    .finish_non_exhaustive()
            }
        }
    )*};
}

point_debug!(SumPoint, GaugePoint, HistogramPoint);

/// All points of one instrument.
///
/// Points are sorted by attributes at construction (the sort is stable).
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, Descriptor, Family, InstrumentKind, NumberValue, SumPoint};
///
/// let d = Descriptor::builder("jobs", InstrumentKind::Counter).build()?;
/// let p = SumPoint::new(Attributes::new(), 0, 1, true, NumberValue::Int(2));
/// let family = Family::new("scope", d, vec![p.into()]);
/// assert_eq!(family.descriptor().name(), "jobs");
/// assert_eq!(family.points().len(), 1);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct Family {
    scope: Arc<str>,
    descriptor: Arc<Descriptor>,
    points: Vec<Point>,
}

impl Family {
    /// A family for `descriptor`, registered under the meter scope `scope`.
    ///
    /// The scope and the descriptor are shared: the registry passes its own `Arc`s, so a
    /// collection copies neither; a `String` or a `Descriptor` is put into a new `Arc` once.
    #[must_use]
    pub fn new(
        scope: impl Into<Arc<str>>,
        descriptor: impl Into<Arc<Descriptor>>,
        mut points: Vec<Point>,
    ) -> Self {
        points.sort_by(|a, b| a.attributes().cmp(b.attributes()));
        Self {
            scope: scope.into(),
            descriptor: descriptor.into(),
            points,
        }
    }

    /// Meter scope of the first registration.
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// The instrument descriptor.
    #[must_use]
    pub fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }

    /// Points, sorted by attributes.
    #[must_use]
    pub fn points(&self) -> &[Point] {
        &self.points
    }
}

/// Prints the name and the point count only.
impl fmt::Debug for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Family")
            .field("name", &self.descriptor.name())
            .field("points", &self.points.len())
            .finish()
    }
}

/// The cumulative state of every instrument at one moment.
///
/// Families are sorted by `(name, scope)` at construction. `Debug` prints the resource keys, the
/// family names and the point counts.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Descriptor, Family, InstrumentKind, MetricSnapshot, Resource};
///
/// let family = |n: &str| -> Result<Family, pawells_metrics::TelemetryError> {
///     Ok(Family::new("s", Descriptor::builder(n, InstrumentKind::Gauge).build()?, vec![]))
/// };
/// let snapshot = MetricSnapshot::new(Resource::builder("svc").build()?, vec![family("b")?, family("a")?]);
/// let names: Vec<_> = snapshot.families().iter().map(|f| f.descriptor().name()).collect();
/// assert_eq!(names, ["a", "b"]);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct MetricSnapshot {
    resource: Resource,
    families: Vec<Family>,
}

impl MetricSnapshot {
    /// A snapshot of `families` emitted by `resource`.
    #[must_use]
    pub fn new(resource: Resource, mut families: Vec<Family>) -> Self {
        families.sort_by(|a, b| {
            (a.descriptor.name(), &*a.scope).cmp(&(b.descriptor.name(), &*b.scope))
        });
        Self { resource, families }
    }

    /// The emitting service.
    #[must_use]
    pub fn resource(&self) -> &Resource {
        &self.resource
    }

    /// Families, sorted by name.
    #[must_use]
    pub fn families(&self) -> &[Family] {
        &self.families
    }
}

/// Prints the resource keys, family names and point counts only.
impl fmt::Debug for MetricSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetricSnapshot")
            .field("resource", &self.resource)
            .field("families", &self.families)
            .finish()
    }
}
