//! Instrument descriptors and their validation.

use crate::error::TelemetryError;

/// Default maximum number of descriptors one registry holds.
pub const DEFAULT_MAX_DESCRIPTORS: usize = 1000;

/// Default maximum number of series (label combinations) one registry holds.
pub const DEFAULT_MAX_SERIES: usize = 2000;

/// Longest instrument name in bytes.
pub const MAX_NAME_LENGTH: usize = 255;

/// Longest label name in bytes.
pub const MAX_LABEL_NAME_LENGTH: usize = 255;

/// Most labels one descriptor declares.
pub const MAX_LABELS: usize = 32;

/// Most histogram bucket bounds one descriptor declares.
pub const MAX_BUCKETS: usize = 512;

/// Longest unit in bytes.
pub const MAX_UNIT_LENGTH: usize = 63;

/// Longest description in bytes.
pub const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// Label name reserved for the overflow series.
pub const OVERFLOW_LABEL: &str = "otel.metric.overflow";

/// Histogram bounds used when a histogram descriptor sets none (seconds, upper bounds inclusive).
pub const DEFAULT_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// What an instrument measures and how it aggregates.
///
/// # Examples
///
/// ```
/// use pawells_metrics::InstrumentKind;
///
/// assert!(InstrumentKind::Counter.is_monotonic());
/// assert!(!InstrumentKind::Gauge.is_monotonic());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum InstrumentKind {
    /// Monotonic sum.
    Counter,
    /// Sum that may fall.
    UpDownCounter,
    /// Last recorded value.
    Gauge,
    /// Distribution over buckets.
    Histogram,
    /// Gauge read by a callback.
    ObservableGauge,
    /// Monotonic sum read by a callback.
    ObservableCounter,
}

impl InstrumentKind {
    /// Whether the aggregated value never decreases.
    #[must_use]
    pub fn is_monotonic(self) -> bool {
        matches!(self, Self::Counter | Self::ObservableCounter)
    }

    /// Whether the kind carries bucket bounds.
    #[must_use]
    pub fn is_histogram(self) -> bool {
        matches!(self, Self::Histogram)
    }
}

/// Numeric type of the recorded values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum ValueType {
    /// Integer values.
    Int,
    /// Floating point values.
    #[default]
    Float,
}

/// Validated, immutable description of an instrument.
///
/// Built with [`Descriptor::builder`]; every field is checked at `build`, so a `Descriptor` in
/// hand is always valid. Labels are sorted. A histogram without explicit bounds gets
/// [`DEFAULT_BUCKETS`]; other kinds have no bounds.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Descriptor, InstrumentKind};
///
/// let d = Descriptor::builder("http.requests", InstrumentKind::Counter)
///     .unit("1")
///     .labels(["method", "code"])
///     .build()?;
/// assert_eq!(d.labels(), ["code", "method"]);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Descriptor {
    name: String,
    description: String,
    unit: String,
    kind: InstrumentKind,
    value_type: ValueType,
    labels: Vec<String>,
    buckets: Option<Vec<f64>>,
}

impl Descriptor {
    /// Starts a descriptor for `name` and `kind`.
    pub fn builder(name: impl Into<String>, kind: InstrumentKind) -> DescriptorBuilder {
        DescriptorBuilder {
            name: name.into(),
            description: String::new(),
            unit: String::new(),
            kind,
            value_type: ValueType::default(),
            labels: Vec::new(),
            buckets: None,
        }
    }

    /// Instrument name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Human readable description (may be empty).
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Unit (may be empty).
    #[must_use]
    pub fn unit(&self) -> &str {
        &self.unit
    }

    /// Instrument kind.
    #[must_use]
    pub fn kind(&self) -> InstrumentKind {
        self.kind
    }

    /// Value type.
    #[must_use]
    pub fn value_type(&self) -> ValueType {
        self.value_type
    }

    /// Declared label names, sorted and unique.
    #[must_use]
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// Histogram bounds, `None` for every other kind.
    #[must_use]
    pub fn buckets(&self) -> Option<&[f64]> {
        self.buckets.as_deref()
    }

    /// True iff every field equals the other's, description included.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{Descriptor, InstrumentKind};
    ///
    /// let a = Descriptor::builder("x", InstrumentKind::Gauge).build()?;
    /// let b = Descriptor::builder("x", InstrumentKind::Gauge).description("d").build()?;
    /// assert!(a.compatible(&a.clone()));
    /// assert!(!a.compatible(&b));
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    #[must_use]
    pub fn compatible(&self, other: &Descriptor) -> bool {
        self == other
    }
}

/// Builder for [`Descriptor`].
#[derive(Debug, Clone)]
#[must_use]
pub struct DescriptorBuilder {
    name: String,
    description: String,
    unit: String,
    kind: InstrumentKind,
    value_type: ValueType,
    labels: Vec<String>,
    buckets: Option<Vec<f64>>,
}

impl DescriptorBuilder {
    /// Sets the description.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Sets the unit.
    pub fn unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = unit.into();
        self
    }

    /// Sets the value type (default [`ValueType::Float`]).
    pub fn value_type(mut self, value_type: ValueType) -> Self {
        self.value_type = value_type;
        self
    }

    /// Adds label names.
    pub fn labels<I, S>(mut self, labels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.labels.extend(labels.into_iter().map(Into::into));
        self
    }

    /// Sets histogram bounds; `build` rejects them for other kinds.
    pub fn buckets(mut self, buckets: impl Into<Vec<f64>>) -> Self {
        self.buckets = Some(buckets.into());
        self
    }

    /// Validates and builds the descriptor.
    ///
    /// # Errors
    ///
    /// - [`TelemetryError::InvalidName`]: the name breaks the grammar, or the unit is too long or
    ///   has characters outside printable ASCII without spaces.
    /// - [`TelemetryError::InvalidLabel`]: a label breaks the grammar, is reserved, repeats, or (with
    ///   feature `redaction`) is a sensitive name.
    /// - [`TelemetryError::InvalidBuckets`]: bounds are empty, not finite, not strictly ascending,
    ///   too many, or set on a kind that is not a histogram.
    /// - [`TelemetryError::LimitExceeded`]: too many labels or an over-long description.
    pub fn build(self) -> Result<Descriptor, TelemetryError> {
        if !valid_name(&self.name) || !valid_unit(&self.unit) {
            return Err(TelemetryError::InvalidName);
        }
        if self.description.len() > MAX_DESCRIPTION_LENGTH {
            return Err(TelemetryError::LimitExceeded);
        }
        if self.labels.len() > MAX_LABELS {
            return Err(TelemetryError::LimitExceeded);
        }
        let mut labels = self.labels;
        for label in &labels {
            validate_label(label)?;
        }
        labels.sort();
        if labels.windows(2).any(|pair| pair.first() == pair.get(1)) {
            return Err(TelemetryError::InvalidLabel);
        }
        let buckets = if self.kind.is_histogram() {
            let bounds = self.buckets.unwrap_or_else(|| DEFAULT_BUCKETS.to_vec());
            validate_buckets(&bounds)?;
            Some(bounds)
        } else if self.buckets.is_some() {
            return Err(TelemetryError::InvalidBuckets);
        } else {
            None
        };
        Ok(Descriptor {
            name: self.name,
            description: self.description,
            unit: self.unit,
            kind: self.kind,
            value_type: self.value_type,
            labels,
            buckets,
        })
    }
}

fn valid_name(name: &str) -> bool {
    if name.len() > MAX_NAME_LENGTH {
        return false;
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    first_ok && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn valid_unit(unit: &str) -> bool {
    unit.len() <= MAX_UNIT_LENGTH && unit.chars().all(|c| c.is_ascii_graphic())
}

fn validate_label(label: &str) -> Result<(), TelemetryError> {
    if label.is_empty() || label.len() > MAX_LABEL_NAME_LENGTH {
        return Err(TelemetryError::InvalidLabel);
    }
    let mut chars = label.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !first_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(TelemetryError::InvalidLabel);
    }
    if label == "le" || label.starts_with("__") || label == OVERFLOW_LABEL {
        return Err(TelemetryError::InvalidLabel);
    }
    #[cfg(feature = "redaction")]
    if !crate::redaction::is_label_name_allowed(label) {
        return Err(TelemetryError::InvalidLabel);
    }
    Ok(())
}

fn validate_buckets(bounds: &[f64]) -> Result<(), TelemetryError> {
    if bounds.is_empty() || bounds.len() > MAX_BUCKETS {
        return Err(TelemetryError::InvalidBuckets);
    }
    if bounds.iter().any(|b| !b.is_finite()) {
        return Err(TelemetryError::InvalidBuckets);
    }
    if bounds
        .windows(2)
        .any(|pair| matches!((pair.first(), pair.get(1)), (Some(a), Some(b)) if a >= b))
    {
        return Err(TelemetryError::InvalidBuckets);
    }
    Ok(())
}
