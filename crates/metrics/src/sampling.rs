//! Head sampling decisions for traces.
//!
//! A [`Sampler`] decides at span start whether a span records. [`TraceIdRatio`] derives the
//! decision from the trace id with an integer rule defined by this crate (see
//! `SPEC.md`), so the same id and ratio give the same answer on every platform.

use std::fmt;

use crate::attributes::Attributes;
use crate::context::SpanContext;
use crate::error::TelemetryError;
use crate::ids::TraceId;
use crate::trace::SpanKind;

/// The number of low trace id bits [`TraceIdRatio`] compares: 56 (the 7 rightmost bytes).
const RATIO_BITS: u32 = 56;
/// `2^56` as an `f64`; multiplying by a power of two is exact.
const RATIO_SCALE: f64 = 72_057_594_037_927_936.0;

/// The outcome of a [`Sampler`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::Decision;
///
/// assert!(Decision::Sample.is_sampled());
/// assert!(!Decision::Drop.is_sampled());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Decision {
    /// Do not record the span.
    Drop,
    /// Record the span and mark its context sampled.
    Sample,
}

impl Decision {
    /// Whether the decision is [`Decision::Sample`].
    #[must_use]
    pub const fn is_sampled(self) -> bool {
        matches!(self, Self::Sample)
    }
}

/// Decides whether a new span is recorded.
///
/// Implementations are pure functions of their inputs: no clock, no entropy.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{AlwaysOn, Attributes, Decision, Sampler, SpanKind, TraceId};
///
/// let id = TraceId::from_bytes([1; 16]).unwrap();
/// let sampler: Box<dyn Sampler> = Box::new(AlwaysOn);
/// let decision = sampler.should_sample(None, id, "work", SpanKind::Internal, &Attributes::new());
/// assert_eq!(decision, Decision::Sample);
/// ```
pub trait Sampler: Send + Sync {
    /// Decides for a span named `name` of `kind` in trace `trace_id`.
    ///
    /// `parent` is the resolved parent context, if any, and `attributes` are the attributes set
    /// before the span starts.
    fn should_sample(
        &self,
        parent: Option<&SpanContext>,
        trace_id: TraceId,
        name: &str,
        kind: SpanKind,
        attributes: &Attributes,
    ) -> Decision;
}

/// Samples every span.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{AlwaysOn, Attributes, Decision, Sampler, SpanKind, TraceId};
///
/// let id = TraceId::from_bytes([1; 16]).unwrap();
/// let d = AlwaysOn.should_sample(None, id, "n", SpanKind::Server, &Attributes::new());
/// assert_eq!(d, Decision::Sample);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AlwaysOn;

impl Sampler for AlwaysOn {
    fn should_sample(
        &self,
        _parent: Option<&SpanContext>,
        _trace_id: TraceId,
        _name: &str,
        _kind: SpanKind,
        _attributes: &Attributes,
    ) -> Decision {
        Decision::Sample
    }
}

/// Samples no span.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{AlwaysOff, Attributes, Decision, Sampler, SpanKind, TraceId};
///
/// let id = TraceId::from_bytes([1; 16]).unwrap();
/// let d = AlwaysOff.should_sample(None, id, "n", SpanKind::Server, &Attributes::new());
/// assert_eq!(d, Decision::Drop);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AlwaysOff;

impl Sampler for AlwaysOff {
    fn should_sample(
        &self,
        _parent: Option<&SpanContext>,
        _trace_id: TraceId,
        _name: &str,
        _kind: SpanKind,
        _attributes: &Attributes,
    ) -> Decision {
        Decision::Drop
    }
}

/// Samples a fixed fraction of traces, chosen deterministically from the trace id.
///
/// Let `R` be the low 56 bits of the trace id (its 7 rightmost bytes, big-endian) and the
/// threshold `T = floor(ratio * 2^56)`. The trace is sampled iff `R < T`. Ratio 0 never samples,
/// ratio 1 always does, and a higher ratio only adds traces.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, Decision, Sampler, SpanKind, TraceId, TraceIdRatio};
///
/// let half = TraceIdRatio::new(0.5).unwrap();
/// let low = TraceId::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
/// let d = half.should_sample(None, low, "n", SpanKind::Internal, &Attributes::new());
/// assert_eq!(d, Decision::Sample);
/// assert!(TraceIdRatio::new(1.5).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceIdRatio {
    threshold: u64,
}

impl TraceIdRatio {
    /// Creates a sampler for `ratio`, which must be finite and within `0.0..=1.0`.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] for NaN, an infinity or a value outside `0.0..=1.0`.
    pub fn new(ratio: f64) -> Result<Self, TelemetryError> {
        if !ratio.is_finite() || !(0.0..=1.0).contains(&ratio) {
            return Err(TelemetryError::Config);
        }
        // Scaling by 2^56 is exact in binary floating point and the product is at most 2^56, so
        // the floor and the cast are exact and identical on every platform (the product is within
        // 0..=2^56, so the cast neither truncates nor loses a sign).
        let threshold = (ratio * RATIO_SCALE).floor() as u64;
        Ok(Self { threshold })
    }

    /// The integer threshold `floor(ratio * 2^56)`; a trace is sampled iff its `R` is below it.
    #[must_use]
    pub const fn threshold(&self) -> u64 {
        self.threshold
    }

    /// Whether `trace_id` is sampled at this ratio.
    #[must_use]
    pub fn samples(&self, trace_id: TraceId) -> bool {
        trace_value(trace_id) < self.threshold
    }
}

/// The low 56 bits of the trace id, big-endian.
fn trace_value(trace_id: TraceId) -> u64 {
    let mut value = 0_u64;
    for byte in trace_id
        .as_bytes()
        .iter()
        .skip(16 - (RATIO_BITS as usize / 8))
    {
        value = (value << 8) | u64::from(*byte);
    }
    value
}

impl Sampler for TraceIdRatio {
    fn should_sample(
        &self,
        _parent: Option<&SpanContext>,
        trace_id: TraceId,
        _name: &str,
        _kind: SpanKind,
        _attributes: &Attributes,
    ) -> Decision {
        if self.samples(trace_id) {
            Decision::Sample
        } else {
            Decision::Drop
        }
    }
}

/// Follows the parent's sampled flag and delegates root spans to a root sampler.
///
/// The four parent branches default to the OpenTelemetry behaviour: a sampled parent (remote or
/// local) gives [`AlwaysOn`], an unsampled one [`AlwaysOff`]. A `remote` parent is treated as no
/// parent, so the root sampler decides, unless [`with_trust_remote_sampling`] is enabled.
///
/// [`with_trust_remote_sampling`]: ParentBased::with_trust_remote_sampling
///
/// # Examples
///
/// ```
/// use pawells_metrics::{
///     AlwaysOff, AlwaysOn, Attributes, Decision, ParentBased, Sampler, SpanContext, SpanId,
///     SpanKind, TraceId,
/// };
///
/// let sampler = ParentBased::new(AlwaysOn);
/// let id = TraceId::from_bytes([1; 16]).unwrap();
/// let parent = SpanContext::new(id, SpanId::from_bytes([2; 8]).unwrap(), false);
/// let d = sampler.should_sample(Some(&parent), id, "n", SpanKind::Internal, &Attributes::new());
/// assert_eq!(d, Decision::Drop);
/// let root = ParentBased::new(AlwaysOff);
/// let d = root.should_sample(None, id, "n", SpanKind::Internal, &Attributes::new());
/// assert_eq!(d, Decision::Drop);
/// ```
pub struct ParentBased {
    root: Box<dyn Sampler>,
    remote_sampled: Box<dyn Sampler>,
    remote_not_sampled: Box<dyn Sampler>,
    local_sampled: Box<dyn Sampler>,
    local_not_sampled: Box<dyn Sampler>,
    trust_remote_sampling: bool,
}

impl ParentBased {
    /// Creates a sampler whose root spans are decided by `root`.
    #[must_use]
    pub fn new(root: impl Sampler + 'static) -> Self {
        Self {
            root: Box::new(root),
            remote_sampled: Box::new(AlwaysOn),
            remote_not_sampled: Box::new(AlwaysOff),
            local_sampled: Box::new(AlwaysOn),
            local_not_sampled: Box::new(AlwaysOff),
            trust_remote_sampling: false,
        }
    }

    /// Sets the sampler for a sampled remote parent (used only when remote sampling is trusted).
    #[must_use]
    pub fn with_remote_parent_sampled(mut self, sampler: impl Sampler + 'static) -> Self {
        self.remote_sampled = Box::new(sampler);
        self
    }

    /// Sets the sampler for an unsampled remote parent (used only when remote sampling is
    /// trusted).
    #[must_use]
    pub fn with_remote_parent_not_sampled(mut self, sampler: impl Sampler + 'static) -> Self {
        self.remote_not_sampled = Box::new(sampler);
        self
    }

    /// Sets the sampler for a sampled local parent.
    #[must_use]
    pub fn with_local_parent_sampled(mut self, sampler: impl Sampler + 'static) -> Self {
        self.local_sampled = Box::new(sampler);
        self
    }

    /// Sets the sampler for an unsampled local parent.
    #[must_use]
    pub fn with_local_parent_not_sampled(mut self, sampler: impl Sampler + 'static) -> Self {
        self.local_not_sampled = Box::new(sampler);
        self
    }

    /// Whether a `remote` parent's sampled flag is honoured (default `false`).
    #[must_use]
    pub fn with_trust_remote_sampling(mut self, trust: bool) -> Self {
        self.trust_remote_sampling = trust;
        self
    }

    /// Whether a `remote` parent's sampled flag is honoured.
    #[must_use]
    pub const fn trust_remote_sampling(&self) -> bool {
        self.trust_remote_sampling
    }
}

impl fmt::Debug for ParentBased {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParentBased")
            .field("trust_remote_sampling", &self.trust_remote_sampling)
            .finish_non_exhaustive()
    }
}

impl Sampler for ParentBased {
    fn should_sample(
        &self,
        parent: Option<&SpanContext>,
        trace_id: TraceId,
        name: &str,
        kind: SpanKind,
        attributes: &Attributes,
    ) -> Decision {
        let chosen = match parent {
            Some(p) if !p.remote => {
                if p.sampled {
                    &self.local_sampled
                } else {
                    &self.local_not_sampled
                }
            }
            Some(p) if self.trust_remote_sampling => {
                if p.sampled {
                    &self.remote_sampled
                } else {
                    &self.remote_not_sampled
                }
            }
            _ => &self.root,
        };
        chosen.should_sample(parent, trace_id, name, kind, attributes)
    }
}
