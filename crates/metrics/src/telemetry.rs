//! The `Telemetry` handle and its builder.
//!
//! [`Telemetry`] owns one registry of instruments, the injected clock, the resource, the drop
//! counters and the exporters. It is a cheap `Clone` handle (an `Arc` inside) that is `Send + Sync`.
//! [`Telemetry::meter`] hands out [`Meter`]s, [`Telemetry::collect`] returns a cumulative
//! [`MetricSnapshot`] and [`Telemetry::diagnostics`] the drop counts. Two self-metrics are real
//! instruments of the same registry: `pawells.telemetry.records.dropped{signal,reason}` and
//! `pawells.telemetry.series.overflow{instrument}`. A telemetry with a span exporter adds
//! `pawells.telemetry.exports{signal,outcome}`, `pawells.telemetry.export.duration{signal}` and
//! `pawells.telemetry.queue.size{signal}`.
//!
//! There is no default clock: `SystemClock` does not exist on wasm32, so the caller injects one.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(feature = "http")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pawells_core::clock::Clock;
use pawells_core::ids::Entropy;
use pawells_core::sync::lock;

use crate::attributes::{AttributeLimits, Attributes, Key, Value};
use crate::diagnostics::{DiagnosticHandler, Diagnostics, DropCounters, Reason, Signal};
use crate::error::TelemetryError;
#[cfg(feature = "http")]
use crate::export::RetryPolicy;
use crate::export::{
    Batch, BatchQueue, ExportError, ExporterReport, MetricExporter, Outcome, PushOutcome,
    QueueConfig, ShutdownReport, SpanExporter,
};
#[cfg(feature = "http")]
use crate::http::{CondvarParker, MetricReader, SenderLane};
use crate::ids::{EntropyIds, IdGenerator};
use crate::lifecycle::{Finish, Lane, StepOutcome, guard};
use crate::metrics::registry::{Collect, Registrant};
use crate::metrics::{
    BoundHistogram, Descriptor, Family, GaugePoint, InstrumentKind, Meter, MeterCore,
    MetricSnapshot, NumberValue, OVERFLOW_LABEL, Point, SumPoint, ValueType,
};
use crate::resource::Resource;
use crate::sampling::{AlwaysOff, AlwaysOn, ParentBased, Sampler};
use crate::trace::{SpanData, SpanLimits, SpanSink, Tracer, TracerParts};

#[cfg(feature = "redaction")]
use crate::redaction::AttributePolicy;
#[cfg(feature = "http")]
use pawells_core::resilience::CircuitBreakerConfig;

/// Scope recorded for the self-metrics.
const SELF_SCOPE: &str = "pawells-metrics";
/// Name of the dropped-records self-metric.
const DROPPED_NAME: &str = "pawells.telemetry.records.dropped";
/// Name of the series-overflow self-metric.
const OVERFLOW_NAME: &str = "pawells.telemetry.series.overflow";
/// Name of the export-outcome self-metric (spans, by outcome).
const EXPORTS_NAME: &str = "pawells.telemetry.exports";
/// Name of the export-duration self-metric.
const EXPORT_DURATION_NAME: &str = "pawells.telemetry.export.duration";
/// Name of the queue-size self-metric.
const QUEUE_SIZE_NAME: &str = "pawells.telemetry.queue.size";

/// The most sender threads (span lanes) one [`Telemetry`] runs.
#[cfg(feature = "http")]
pub(crate) const MAX_SENDER_THREADS: usize = 4;

/// Settings of a span lane served by its own thread (feature `http`).
///
/// Build it from [`Default`] and the `with_*` methods. The defaults are the default
/// [`QueueConfig`], the default [`RetryPolicy`], the default breaker and a 5 s shutdown bound.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use pawells_metrics::{QueueConfig, SenderConfig};
///
/// let config = SenderConfig::default()
///     .with_queue(QueueConfig::default().with_capacity(512))
///     .with_shutdown_bound(Duration::from_secs(2));
/// assert_eq!(config.queue().capacity(), 512);
/// assert_eq!(config.shutdown_bound(), Duration::from_secs(2));
/// ```
#[cfg(feature = "http")]
#[derive(Clone)]
#[non_exhaustive]
pub struct SenderConfig {
    queue: QueueConfig,
    retry: RetryPolicy,
    breaker: CircuitBreakerConfig,
    shutdown_bound: Duration,
    entropy: Option<Arc<dyn Entropy + Send + Sync>>,
}

/// Prints the settings; the entropy source is shown as a flag only.
#[cfg(feature = "http")]
impl fmt::Debug for SenderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SenderConfig")
            .field("queue", &self.queue)
            .field("retry", &self.retry)
            .field("breaker", &self.breaker)
            .field("shutdown_bound", &self.shutdown_bound)
            .field("entropy", &self.entropy.is_some())
            .finish()
    }
}

#[cfg(feature = "http")]
impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            queue: QueueConfig::default(),
            retry: RetryPolicy::default(),
            breaker: CircuitBreakerConfig::default(),
            shutdown_bound: Duration::from_secs(5),
            entropy: None,
        }
    }
}

#[cfg(feature = "http")]
impl SenderConfig {
    /// Sets the queue of the lane: capacity, batch size and batch age.
    #[must_use]
    pub fn with_queue(mut self, queue: QueueConfig) -> Self {
        self.queue = queue;
        self
    }

    /// Sets the retry policy of a failed export.
    #[must_use]
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Sets the circuit breaker of the lane's endpoint.
    #[must_use]
    pub fn with_breaker(mut self, breaker: CircuitBreakerConfig) -> Self {
        self.breaker = breaker;
        self
    }

    /// Sets the longest `shutdown` waits for the thread to stop (also capped by the time left
    /// of the shutdown deadline).
    #[must_use]
    pub fn with_shutdown_bound(mut self, bound: Duration) -> Self {
        self.shutdown_bound = bound;
        self
    }

    /// Sets the entropy behind the retry jitter. Without it the jitter comes from a
    /// process-wide counter: deterministic and the same for every process, which lets many
    /// processes retry in step. Production callers inject real entropy.
    #[must_use]
    pub fn with_entropy(mut self, entropy: Arc<dyn Entropy + Send + Sync>) -> Self {
        self.entropy = Some(entropy);
        self
    }

    /// The queue configuration.
    #[must_use]
    pub const fn queue(&self) -> QueueConfig {
        self.queue
    }

    /// The retry policy.
    #[must_use]
    pub const fn retry(&self) -> RetryPolicy {
        self.retry
    }

    /// The circuit breaker configuration.
    #[must_use]
    pub const fn breaker(&self) -> CircuitBreakerConfig {
        self.breaker
    }

    /// The longest `shutdown` waits for the thread.
    #[must_use]
    pub const fn shutdown_bound(&self) -> Duration {
        self.shutdown_bound
    }

    /// The injected entropy for the retry jitter, if any.
    #[must_use]
    pub fn entropy(&self) -> Option<Arc<dyn Entropy + Send + Sync>> {
        self.entropy.clone()
    }
}

/// A span exporter waiting to become a lane.
struct PendingLane {
    exporter: Arc<dyn SpanExporter>,
    #[cfg(feature = "http")]
    sender: Option<SenderConfig>,
}

/// Builds a [`Telemetry`].
///
/// A clock is required, and so is at least one way to read the metrics: an exporter or
/// [`metrics_pull(true)`](Self::metrics_pull). `Debug` prints counts and flags only.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::{Resource, Telemetry, TelemetryError};
///
/// let resource = Resource::builder("svc").build()?;
/// let missing_clock = Telemetry::builder(resource.clone()).metrics_pull(true).build();
/// assert_eq!(missing_clock.err(), Some(TelemetryError::MissingClock));
///
/// let telemetry = Telemetry::builder(resource)
///     .clock(Arc::new(ManualClock::new(0)))
///     .metrics_pull(true)
///     .build()?;
/// assert_eq!(telemetry.diagnostics().total(), 0);
/// # Ok::<(), TelemetryError>(())
/// ```
#[must_use]
pub struct TelemetryBuilder {
    resource: Resource,
    clock: Option<Arc<dyn Clock + Send + Sync>>,
    exporters: Vec<Arc<dyn MetricExporter>>,
    metrics_pull: bool,
    limits: Option<AttributeLimits>,
    handler: Option<Arc<dyn DiagnosticHandler>>,
    span_exporters: Vec<PendingLane>,
    sampler: Option<Arc<dyn Sampler>>,
    ids: Option<Arc<dyn IdGenerator>>,
    span_limits: Option<SpanLimits>,
    trust_remote_sampling: Option<bool>,
    span_queue: Option<QueueConfig>,
    #[cfg(feature = "http")]
    reader: Option<(Duration, RetryPolicy)>,
    #[cfg(feature = "redaction")]
    policy: Option<AttributePolicy>,
    /// Set by [`TelemetryBuilder::no_attribute_policy`]: label values are stored as given.
    #[cfg(feature = "redaction")]
    policy_off: bool,
}

impl TelemetryBuilder {
    fn new(resource: Resource) -> Self {
        Self {
            resource,
            clock: None,
            exporters: Vec::new(),
            metrics_pull: false,
            limits: None,
            handler: None,
            span_exporters: Vec::new(),
            sampler: None,
            ids: None,
            span_limits: None,
            trust_remote_sampling: None,
            span_queue: None,
            #[cfg(feature = "http")]
            reader: None,
            #[cfg(feature = "redaction")]
            policy: None,
            #[cfg(feature = "redaction")]
            policy_off: false,
        }
    }

    /// Sets the clock (mandatory). Time is read only through it.
    pub fn clock(mut self, clock: Arc<dyn Clock + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Adds an exporter; exporters are served in the order they were added.
    pub fn exporter(mut self, exporter: Arc<dyn MetricExporter>) -> Self {
        self.exporters.push(exporter);
        self
    }

    /// Pushes a cumulative snapshot to every metric exporter each `interval` from a reader thread
    /// (feature `http`). A retryable failure is retried with the
    /// default [`RetryPolicy`] inside the interval. Nothing starts without a metric exporter;
    /// `Duration::ZERO` makes `build` fail with [`TelemetryError::Config`].
    /// The thread ends on shutdown or when the last handle drops.
    #[cfg(feature = "http")]
    pub fn periodic_reader(mut self, interval: Duration) -> Self {
        let policy = self.reader.map_or_else(RetryPolicy::default, |(_, p)| p);
        self.reader = Some((interval, policy));
        self
    }

    /// Replaces the retry policy of the periodic reader (feature `http`); use it after
    /// [`periodic_reader`](Self::periodic_reader).
    #[cfg(feature = "http")]
    pub fn periodic_reader_retry(mut self, policy: RetryPolicy) -> Self {
        let interval = self.reader.map_or(Duration::ZERO, |(i, _)| i);
        self.reader = Some((interval, policy));
        self
    }

    /// Declares that the metrics are read by pulling [`Telemetry::collect`] (for example a scrape
    /// endpoint), which satisfies the need for an exporter.
    pub fn metrics_pull(mut self, enabled: bool) -> Self {
        self.metrics_pull = enabled;
        self
    }

    /// Redacts label values with `policy` (feature `redaction`). The policy runs when a series is
    /// created; a repeat unbound record of an existing series finds it by its raw label set and
    /// skips the scan.
    ///
    /// Without this call the default [`AttributePolicy`] applies, so label values and the
    /// filtered attributes of exemplars are always scanned for secrets and URL credentials are
    /// stripped, in the Prometheus scrape output as in every export. When
    /// [`attribute_limits`](Self::attribute_limits) is set it replaces the policy's own limits.
    /// The last of `attribute_policy` and [`no_attribute_policy`](Self::no_attribute_policy)
    /// wins. Without feature `redaction` there is no policy and label values are stored as given.
    #[cfg(feature = "redaction")]
    pub fn attribute_policy(mut self, policy: AttributePolicy) -> Self {
        self.policy = Some(policy);
        self.policy_off = false;
        self
    }

    /// Turns the attribute policy off (feature `redaction`): label values and exemplar filtered
    /// attributes are stored and scraped as given, within the
    /// [`attribute_limits`](Self::attribute_limits) (the defaults when unset).
    ///
    /// This is the explicit opt-out of the default redaction; use it only when every label value
    /// is known to carry no secret. The OTLP metric exporter still redacts with its own policy.
    /// The last of [`attribute_policy`](Self::attribute_policy) and `no_attribute_policy` wins.
    #[cfg(feature = "redaction")]
    pub fn no_attribute_policy(mut self) -> Self {
        self.policy = None;
        self.policy_off = true;
        self
    }

    /// Sets the attribute limits applied to the label set of every series.
    ///
    /// Cut values and dropped keys are counted as `limits` in the diagnostics. With feature
    /// `redaction` and an `attribute_policy` (the builder method is gated by `redaction`), these
    /// limits replace the policy's own. [`Telemetry::attribute_limits`] reports them.
    pub fn attribute_limits(mut self, limits: AttributeLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Observes every dropped record synchronously on the thread that raised it (for drops inside
    /// a `span_sender` lane, that lane's sender thread); see
    /// [`DiagnosticHandler`].
    pub fn diagnostic_handler(mut self, handler: Arc<dyn DiagnosticHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    /// Adds a span exporter. Each exporter gets its own lane (queue), served in the order added;
    /// every ended span is offered to every lane.
    pub fn span_exporter(mut self, exporter: Arc<dyn SpanExporter>) -> Self {
        self.span_exporters.push(PendingLane {
            exporter,
            #[cfg(feature = "http")]
            sender: None,
        });
        self
    }

    /// Adds a span exporter served by its own thread (feature `http`, native only).
    ///
    /// The lane batches ended spans, exports them from a thread named `pawells-metrics-traces`,
    /// retries per `config` and counts drops. [`Telemetry::force_flush`] and
    /// [`Telemetry::shutdown`] drain it on the calling thread within their deadline. A
    /// `Telemetry` runs at most four sender threads: [`build`](Self::build) fails with
    /// [`TelemetryError::LimitExceeded`] beyond that. Exporters added with
    /// [`span_exporter`](Self::span_exporter) keep flush-only lanes. Lanes are served in the
    /// order added.
    #[cfg(feature = "http")]
    pub fn span_sender(mut self, exporter: Arc<dyn SpanExporter>, config: SenderConfig) -> Self {
        self.span_exporters.push(PendingLane {
            exporter,
            sender: Some(config),
        });
        self
    }

    /// Sets the sampler. Without one, spans use `ParentBased(AlwaysOn)` (every root is sampled).
    /// Needs a span exporter.
    pub fn sampler(mut self, sampler: Arc<dyn Sampler>) -> Self {
        self.sampler = Some(sampler);
        self
    }

    /// Sets the generator of trace and span ids (mandatory with a span exporter).
    pub fn id_generator(mut self, ids: Arc<dyn IdGenerator>) -> Self {
        self.ids = Some(ids);
        self
    }

    /// Sets the per-span attribute, event and link limits. Needs a span exporter.
    pub fn span_limits(mut self, limits: SpanLimits) -> Self {
        self.span_limits = Some(limits);
        self
    }

    /// Whether the default sampler trusts the sampled flag of a remote parent (default `false`).
    /// It configures the default sampler only: a sampler given with
    /// [`sampler`](Self::sampler) decides on its own. Needs a span exporter.
    pub fn trust_remote_sampling(mut self, trust: bool) -> Self {
        self.trust_remote_sampling = Some(trust);
        self
    }

    /// Sets the queue configuration of every span lane (the defaults when unset).
    pub fn span_queue(mut self, config: QueueConfig) -> Self {
        self.span_queue = Some(config);
        self
    }

    /// Builds the handle.
    ///
    /// # Errors
    ///
    /// - [`TelemetryError::MissingClock`]: no clock was set.
    /// - [`TelemetryError::NoExporter`]: there is no metric or span exporter and no
    ///   `metrics_pull(true)`.
    /// - [`TelemetryError::MissingIdGenerator`]: a span exporter without an id generator.
    /// - [`TelemetryError::SpanOptionsWithoutExporter`]: a sampler, span limits or
    ///   `trust_remote_sampling` without a span exporter.
    /// - [`TelemetryError::LimitExceeded`]: more than four `span_sender` lanes (feature `http`).
    /// - [`TelemetryError::Config`]: a sender lane has an invalid breaker or poll interval, or
    ///   its thread cannot start (feature `http`).
    /// - Any error of registering the self-metrics (cannot happen with a fresh registry).
    pub fn build(self) -> Result<Telemetry, TelemetryError> {
        let clock = self.clock.ok_or(TelemetryError::MissingClock)?;
        let spans = !self.span_exporters.is_empty();
        if self.exporters.is_empty() && !spans && !self.metrics_pull {
            return Err(TelemetryError::NoExporter);
        }
        if spans && self.ids.is_none() {
            return Err(TelemetryError::MissingIdGenerator);
        }
        if !spans
            && (self.sampler.is_some()
                || self.span_limits.is_some()
                || self.trust_remote_sampling.is_some())
        {
            return Err(TelemetryError::SpanOptionsWithoutExporter);
        }
        #[cfg(feature = "http")]
        if self
            .span_exporters
            .iter()
            .filter(|lane| lane.sender.is_some())
            .count()
            > MAX_SENDER_THREADS
        {
            return Err(TelemetryError::LimitExceeded);
        }
        #[cfg(feature = "http")]
        if self.reader.is_some_and(|(interval, _)| interval.is_zero()) {
            return Err(TelemetryError::Config);
        }
        let drops = Arc::new(match self.handler {
            Some(handler) => DropCounters::with_handler(handler),
            None => DropCounters::new(),
        });
        let core = MeterCore::new(Arc::clone(&clock), Arc::clone(&drops));
        let core = match self.limits {
            Some(limits) => core.with_limits(limits),
            None => core,
        };
        // With feature `redaction` label values are redacted unless `no_attribute_policy` was
        // called: an unset policy is the default `AttributePolicy`, so a scrape never carries a
        // secret by default.
        #[cfg(feature = "redaction")]
        let core = if self.policy_off {
            core
        } else {
            let mut policy = self.policy.unwrap_or_default();
            if let Some(limits) = self.limits {
                policy.limits = limits;
            }
            core.with_policy(policy)
        };
        let core = Arc::new(core);
        let started = u64::try_from(clock.now_unix_nanos()).unwrap_or(0);
        register_self_metrics(&core, &drops, started)?;
        let export_metrics = if spans {
            Some(register_export_metrics(&core, &drops, started)?)
        } else {
            None
        };
        let queue_config = self.span_queue.unwrap_or_default();
        let closed = Arc::new(AtomicBool::new(false));
        let mut span_lanes = Vec::with_capacity(self.span_exporters.len());
        for pending in self.span_exporters {
            let exporter: Arc<dyn SpanExporter> = match &export_metrics {
                Some(metrics) => Arc::new(MeteredExporter {
                    inner: pending.exporter,
                    clock: Arc::clone(&clock),
                    counts: Arc::clone(&metrics.counts),
                    duration: metrics.duration.clone(),
                }),
                None => pending.exporter,
            };
            #[cfg(feature = "http")]
            if let Some(config) = pending.sender {
                let sender = SenderLane::new(
                    Arc::clone(&exporter),
                    &config,
                    config.entropy().unwrap_or_else(|| Arc::new(CounterEntropy)),
                    Arc::clone(&drops),
                    Arc::clone(&closed),
                    Arc::clone(&clock),
                )?;
                span_lanes.push(SpanLane {
                    exporter,
                    kind: LaneKind::Sender(sender),
                });
                continue;
            }
            span_lanes.push(SpanLane {
                exporter,
                kind: LaneKind::Queue(Mutex::new(BatchQueue::new(queue_config))),
            });
        }
        let lanes = Arc::new(Lanes {
            lanes: span_lanes,
            closed: Arc::clone(&closed),
            clock: Arc::clone(&clock),
            drops: Arc::clone(&drops),
        });
        if spans {
            register_queue_size(&core, &lanes)?;
        }
        let sampler: Arc<dyn Sampler> = match (spans, self.sampler) {
            (false, _) => Arc::new(AlwaysOff),
            (true, Some(sampler)) => sampler,
            (true, None) => Arc::new(
                ParentBased::new(AlwaysOn)
                    .with_trust_remote_sampling(self.trust_remote_sampling.unwrap_or(false)),
            ),
        };
        let ids = self
            .ids
            .unwrap_or_else(|| Arc::new(EntropyIds::new(CounterEntropy)));
        #[cfg(feature = "http")]
        let reader_config = self.reader;
        let inner = Arc::new(Inner {
            resource: Arc::new(self.resource),
            core,
            exporters: self.exporters,
            metrics_pull: self.metrics_pull,
            limits: self.limits.unwrap_or_default(),
            closed,
            shutdown_report: Mutex::new(None),
            lanes,
            sampler,
            ids,
            span_limits: self.span_limits.unwrap_or_default(),
            #[cfg(feature = "http")]
            reader: OnceLock::new(),
        });
        #[cfg(feature = "http")]
        if let Some((interval, policy)) = reader_config
            && !inner.exporters.is_empty()
        {
            let reader = MetricReader::start(
                Arc::downgrade(&inner),
                interval,
                policy,
                Arc::clone(&clock),
                Arc::new(CondvarParker::new()),
            )?;
            let _ = inner.reader.set(reader);
        }
        Ok(Telemetry { inner })
    }
}

/// Prints flags and counts only: no resource value, no exporter name.
impl fmt::Debug for TelemetryBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryBuilder")
            .field("clock", &self.clock.is_some())
            .field("exporters", &self.exporters.len())
            .field("metrics_pull", &self.metrics_pull)
            .field("span_exporters", &self.span_exporters.len())
            .finish_non_exhaustive()
    }
}

/// State shared by every clone of a [`Telemetry`].
///
/// The fields are crate-visible so `lifecycle.rs` can implement flush, shutdown and global install
/// without owning this file. Dropping the last handle flushes with a [`DROP_FLUSH_BOUND`] bound.
pub(crate) struct Inner {
    /// The resource, shared by every tracer and so by every span they start.
    pub(crate) resource: Arc<Resource>,
    pub(crate) core: Arc<MeterCore>,
    pub(crate) exporters: Vec<Arc<dyn MetricExporter>>,
    metrics_pull: bool,
    limits: AttributeLimits,
    /// Set once `shutdown` starts (or the last handle is dropped); exports and span ends are
    /// refused from then on. Shared with the span lanes, which check it under their queue lock.
    pub(crate) closed: Arc<AtomicBool>,
    /// The report of the first `shutdown`, returned again by later calls.
    pub(crate) shutdown_report: Mutex<Option<ShutdownReport>>,
    /// One queue and exporter per span exporter; also the span sink.
    lanes: Arc<Lanes>,
    sampler: Arc<dyn Sampler>,
    ids: Arc<dyn IdGenerator>,
    span_limits: SpanLimits,
    /// The periodic metric reader, when one was configured and there is a metric exporter.
    #[cfg(feature = "http")]
    reader: OnceLock<MetricReader>,
}

/// Process-wide counter behind [`CounterEntropy`], shared by every telemetry built without an id
/// generator. It wraps at `u64::MAX`; an all-zero draw is redrawn by [`EntropyIds`].
static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Entropy for the ids of a telemetry that has no id generator (so no span exporter). It is a
/// process-wide counter, not randomness: ids are distinct within the process, even across
/// handles, and nothing reads the OS. Such spans never record. Production correlation needs an
/// [`IdGenerator`] backed by real entropy.
struct CounterEntropy;

impl Entropy for CounterEntropy {
    fn fill(&self, dest: &mut [u8]) {
        let n = FALLBACK_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let bytes = n.to_be_bytes();
        for (slot, byte) in dest.iter_mut().rev().zip(bytes.iter().rev().cycle()) {
            *slot = *byte;
        }
    }
}

/// How a lane holds and delivers its spans.
enum LaneKind {
    /// A queue drained only by `force_flush` and `shutdown`.
    Queue(Mutex<BatchQueue<SpanData>>),
    /// A queue served by its own thread.
    #[cfg(feature = "http")]
    Sender(SenderLane),
}

impl LaneKind {
    /// Spans held by the lane: queued plus in flight.
    fn len(&self) -> usize {
        match self {
            Self::Queue(queue) => lock(queue).len(),
            #[cfg(feature = "http")]
            Self::Sender(sender) => sender.held(),
        }
    }

    fn queue(&self) -> Option<&Mutex<BatchQueue<SpanData>>> {
        match self {
            Self::Queue(queue) => Some(queue),
            #[cfg(feature = "http")]
            Self::Sender(_) => None,
        }
    }
}

/// One span exporter with its queue.
struct SpanLane {
    exporter: Arc<dyn SpanExporter>,
    kind: LaneKind,
}

/// The span lanes, shared by the handle and the span sink.
struct Lanes {
    lanes: Vec<SpanLane>,
    closed: Arc<AtomicBool>,
    clock: Arc<dyn Clock + Send + Sync>,
    drops: Arc<DropCounters>,
}

impl SpanSink for Lanes {
    fn on_end(&self, span: SpanData) {
        let now = self.clock.monotonic_nanos();
        let Some((last, rest)) = self.lanes.split_last() else {
            return;
        };
        for lane in rest {
            // A `SpanData` clone shares its fields: every lane gets the same allocation.
            self.offer(lane, span.clone(), now);
        }
        self.offer(last, span, now);
    }
}

/// The name of a lane's exporter, or a fixed fallback when its `name` panics.
fn lane_name(lane: &SpanLane) -> String {
    catch_unwind(AssertUnwindSafe(|| lane.exporter.name().to_owned()))
        .unwrap_or_else(|_| String::from("span_exporter"))
}

impl Lanes {
    /// Spans held by every lane.
    fn queued(&self) -> usize {
        self.lanes
            .iter()
            .fold(0_usize, |total, lane| total.saturating_add(lane.kind.len()))
    }

    /// Tells every sender thread to stop, so that joining them one by one shares the wait.
    #[cfg(feature = "http")]
    fn signal_senders(&self) {
        for lane in &self.lanes {
            if let LaneKind::Sender(sender) = &lane.kind {
                sender.signal_stop();
            }
        }
    }

    /// Queues `span` in `lane`. The closed flag is read under the lane's lock, so a span that
    /// ends after a shutdown has begun is refused and counted as `rejected`, and a span queued
    /// before it is seen by the drain that follows.
    fn offer(&self, lane: &SpanLane, span: SpanData, now: u64) {
        #[cfg(feature = "http")]
        if let LaneKind::Sender(sender) = &lane.kind {
            return sender.offer(span, now);
        }
        let Some(queue) = lane.kind.queue() else {
            return;
        };
        let mut queue = lock(queue);
        if self.closed.load(Ordering::SeqCst) {
            drop(queue);
            self.drops.record(Signal::Traces, Reason::Rejected, 1);
        } else if queue.push(span, now) == PushOutcome::DroppedNewest {
            drop(queue);
            self.drops.record(Signal::Traces, Reason::QueueFull, 1);
        }
    }

    /// Drains `lane` through its exporter, then runs its `force_flush` or `shutdown` step. The
    /// deadline is on the injected monotonic clock and shared with the metric exporters.
    ///
    /// The report counts spans for the batches (`exported`, `dropped`, `timed_out`); a failed or
    /// late finish step adds one to `dropped` or `timed_out`, as a metric step does.
    fn drain(&self, lane: &SpanLane, deadline: u64, finish: Finish) -> ExporterReport {
        match &lane.kind {
            LaneKind::Queue(queue) => self.drain_queue(lane, queue, deadline, finish),
            #[cfg(feature = "http")]
            LaneKind::Sender(sender) => self.drain_sender(lane, sender, deadline, finish),
        }
    }

    /// Drains a sender lane in force mode on the calling thread. At shutdown the thread is
    /// stopped first (within the time left, at most the configured bound); a thread that did not
    /// join leaves its spans uncounted as exported and reports them `timed_out`.
    #[cfg(feature = "http")]
    fn drain_sender(
        &self,
        lane: &SpanLane,
        sender: &SenderLane,
        deadline: u64,
        finish: Finish,
    ) -> ExporterReport {
        let name = lane_name(lane);
        let (mut exported, mut dropped, mut timed_out) = (0_u64, 0_u64, 0_u64);
        if matches!(finish, Finish::Shutdown) {
            let left = Duration::from_nanos(deadline.saturating_sub(self.clock.monotonic_nanos()));
            if !sender.stop(left.min(sender.shutdown_bound())).joined {
                // A thread that is merely slow to leave, with nothing held, loses no span.
                let n = u64::try_from(sender.held()).unwrap_or(u64::MAX);
                if n > 0 {
                    self.drops.record(Signal::Traces, Reason::ExportFailed, n);
                    return ExporterReport::new(name, 0, 0, n);
                }
            }
        }
        let left_over = match sender.force(self.clock.as_ref(), deadline) {
            Some(tick) => {
                exported = tick.sent;
                dropped = tick.dropped;
                u64::try_from(sender.held()).unwrap_or(u64::MAX)
            }
            None => u64::try_from(sender.held()).unwrap_or(u64::MAX),
        };
        if left_over > 0 {
            timed_out = left_over;
            if matches!(finish, Finish::Shutdown) {
                self.drops
                    .record(Signal::Traces, Reason::ExportFailed, left_over);
            }
        }
        let (step_dropped, step_timed_out) = self.finish_step(lane, deadline, finish);
        ExporterReport::new(
            name,
            exported,
            dropped.saturating_add(step_dropped),
            timed_out.saturating_add(step_timed_out),
        )
    }

    fn drain_queue(
        &self,
        lane: &SpanLane,
        queue: &Mutex<BatchQueue<SpanData>>,
        deadline: u64,
        finish: Finish,
    ) -> ExporterReport {
        let (mut exported, mut dropped, mut timed_out) = (0_u64, 0_u64, 0_u64);
        loop {
            let now = self.clock.monotonic_nanos();
            let Some(batch) = lock(queue).poll_force(now) else {
                break;
            };
            let n = u64::try_from(batch.len()).unwrap_or(u64::MAX);
            if now > deadline {
                timed_out = timed_out.saturating_add(n);
                self.drops.record(Signal::Traces, Reason::ExportFailed, n);
                lock(queue).complete(batch, Outcome::Drop);
                continue;
            }
            let result = export_batch(lane.exporter.as_ref(), &batch);
            let late = self.clock.monotonic_nanos() > deadline;
            let outcome = match result {
                Ok(()) if !late => {
                    exported = exported.saturating_add(n);
                    Outcome::Done
                }
                Ok(()) | Err(Some(ExportError::Timeout)) => {
                    timed_out = timed_out.saturating_add(n);
                    self.drops.record(Signal::Traces, Reason::ExportFailed, n);
                    Outcome::Drop
                }
                Err(Some(error)) => {
                    dropped = dropped.saturating_add(n);
                    self.drops
                        .record(Signal::Traces, Lane::Span.failure_reason(&error), n);
                    Outcome::Drop
                }
                Err(None) => {
                    dropped = dropped.saturating_add(n);
                    self.drops.record(Signal::Traces, Reason::ExportFailed, n);
                    Outcome::Drop
                }
            };
            lock(queue).complete(batch, outcome);
        }
        let (step_dropped, step_timed_out) = self.finish_step(lane, deadline, finish);
        dropped = dropped.saturating_add(step_dropped);
        timed_out = timed_out.saturating_add(step_timed_out);
        ExporterReport::new(lane_name(lane), exported, dropped, timed_out)
    }

    /// Runs the exporter's `force_flush` or `shutdown`; returns the `(dropped, timed_out)` it adds.
    fn finish_step(&self, lane: &SpanLane, deadline: u64, finish: Finish) -> (u64, u64) {
        let left = Duration::from_nanos(deadline.saturating_sub(self.clock.monotonic_nanos()));
        let exporter = lane.exporter.as_ref();
        let step = match finish {
            Finish::Flush => guard(self.clock.as_ref(), deadline, Lane::Span, || {
                exporter.force_flush(left)
            }),
            Finish::Shutdown => guard(self.clock.as_ref(), deadline, Lane::Span, || {
                exporter.shutdown(left)
            }),
        };
        if let Some(reason) = step.failure() {
            self.drops.record(Signal::Traces, reason, 1);
        }
        match step {
            StepOutcome::Done => (0, 0),
            StepOutcome::Dropped(_) => (1, 0),
            StepOutcome::TimedOut => (0, 1),
        }
    }
}

/// Calls `export` with panic containment; `Err(None)` is a panic.
fn export_batch(
    exporter: &dyn SpanExporter,
    batch: &Batch<SpanData>,
) -> Result<(), Option<ExportError>> {
    match catch_unwind(AssertUnwindSafe(|| exporter.export(batch.items()))) {
        Ok(result) => result.map_err(Some),
        Err(payload) => {
            // A payload whose destructor panics must not escape either.
            let _ = catch_unwind(AssertUnwindSafe(move || drop(payload)));
            Err(None)
        }
    }
}

/// Time bound of the flush that runs when the last handle is dropped without a shutdown.
pub(crate) const DROP_FLUSH_BOUND: Duration = Duration::from_secs(1);

impl Inner {
    /// Runs the observables and returns the cumulative state with the resource attached.
    pub(crate) fn collect(&self) -> MetricSnapshot {
        let mut families = self.core.registry().collect();
        let overflow = overflow_points(&families, &self.core);
        for family in &mut families {
            if family.descriptor().name() == OVERFLOW_NAME {
                *family = Family::new(
                    family.scope(),
                    family.descriptor().clone(),
                    overflow.clone(),
                );
            }
        }
        MetricSnapshot::new(Resource::clone(&self.resource), families)
    }

    /// Drains every span lane through `poll_force` into its exporter, then runs each exporter's
    /// `finish` step, and returns one report per lane in registration order. `deadline_nanos` is
    /// on the injected monotonic clock; spans reached after it are dropped and counted as timed
    /// out.
    pub(crate) fn flush_spans(&self, deadline_nanos: u64, finish: Finish) -> Vec<ExporterReport> {
        #[cfg(feature = "http")]
        if matches!(finish, Finish::Shutdown) {
            self.lanes.signal_senders();
        }
        self.lanes
            .lanes
            .iter()
            .map(|lane| self.lanes.drain(lane, deadline_nanos, finish))
            .collect()
    }

    /// Signals the periodic reader thread to stop, without waiting.
    #[cfg(feature = "http")]
    pub(crate) fn signal_reader(&self) {
        if let Some(reader) = self.reader.get() {
            reader.signal_stop();
        }
    }

    /// Signals every sender thread to stop and waits at most `bound` in total for them.
    #[cfg(feature = "http")]
    pub(crate) fn stop_senders(&self, bound: Duration) {
        let start = self.core.clock().monotonic_nanos();
        self.signal_reader();
        self.lanes.signal_senders();
        for lane in &self.lanes.lanes {
            if let LaneKind::Sender(sender) = &lane.kind {
                let used = self.core.clock().monotonic_nanos().saturating_sub(start);
                let left = bound.saturating_sub(Duration::from_nanos(used));
                let _ = sender.stop(left);
            }
        }
        if let Some(reader) = self.reader.get() {
            let used = self.core.clock().monotonic_nanos().saturating_sub(start);
            let _ = reader.stop(bound.saturating_sub(Duration::from_nanos(used)));
        }
    }

    /// The number of span exporters (lanes).
    pub(crate) fn span_lane_count(&self) -> usize {
        self.lanes.lanes.len()
    }

    /// One report per lane that dropped its (refused) flush without being called.
    pub(crate) fn span_refusals(&self) -> Vec<ExporterReport> {
        self.lanes
            .lanes
            .iter()
            .map(|lane| ExporterReport::new(lane_name(lane), 0, 1, 0))
            .collect()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        crate::lifecycle::flush_on_drop(self);
    }
}

/// The entry point of the metrics pipeline.
///
/// A cheap handle: cloning shares one registry, so every clone records into and collects the same
/// instruments. `Debug` prints counts and flags only, never resource or attribute values.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::{Attributes, Resource, Telemetry, TelemetryError};
///
/// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
///     .clock(Arc::new(ManualClock::new(1_000)))
///     .metrics_pull(true)
///     .build()?;
/// let jobs = telemetry.meter("my.crate").counter::<u64>("jobs.done").build()?;
/// jobs.add(2, &Attributes::new());
/// jobs.add(3, &Attributes::new());
///
/// let snapshot = telemetry.collect();
/// let family = snapshot
///     .families()
///     .iter()
///     .find(|f| f.descriptor().name() == "jobs.done")
///     .map(|f| f.points().len());
/// assert_eq!(family, Some(1));
/// # Ok::<(), TelemetryError>(())
/// ```
#[derive(Clone)]
pub struct Telemetry {
    pub(crate) inner: Arc<Inner>,
}

impl Telemetry {
    /// A builder for a handle emitting as `resource`.
    pub fn builder(resource: Resource) -> TelemetryBuilder {
        TelemetryBuilder::new(resource)
    }

    /// A [`Meter`] for the instrumentation scope `scope`.
    ///
    /// Instrument names are global to this handle; the scope is metadata of the first registration.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{Attributes, Resource, Telemetry, TelemetryError};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .metrics_pull(true)
    ///     .build()?;
    /// let queue = telemetry.meter("queue").gauge("queue.depth").build()?;
    /// queue.set(4.0, &Attributes::new());
    /// # Ok::<(), TelemetryError>(())
    /// ```
    #[must_use]
    pub fn meter(&self, scope: &'static str) -> Meter {
        Meter::new(scope, Arc::clone(&self.inner.core))
    }

    /// A [`Tracer`] for the instrumentation scope `scope`.
    ///
    /// Spans carry this handle's resource, so metrics and traces share one. Without a span
    /// exporter the spans are non-recording (they still carry ids). Ended spans are queued in
    /// every span lane; a full lane drops the newest and counts `Signal::Traces` /
    /// `Reason::QueueFull`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use pawells_core::clock::ManualClock;
    /// use pawells_core::ids::SeededEntropy;
    /// use pawells_metrics::{EntropyIds, NullSpanExporter, Resource, Telemetry, TelemetryError};
    ///
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(0)))
    ///     .span_exporter(Arc::new(NullSpanExporter))
    ///     .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(1))))
    ///     .build()?;
    /// let span = telemetry.tracer("my.crate").span("work").start();
    /// assert!(span.is_recording());
    /// span.end();
    /// # Ok::<(), TelemetryError>(())
    /// ```
    #[must_use]
    pub fn tracer(&self, scope: &'static str) -> Tracer {
        let inner = &self.inner;
        Tracer::new(TracerParts {
            scope_name: Arc::from(scope),
            resource: Arc::clone(&inner.resource),
            sampler: Arc::clone(&inner.sampler),
            ids: Arc::clone(&inner.ids),
            clock: Arc::clone(inner.core.clock()),
            sink: Arc::clone(&inner.lanes) as Arc<dyn SpanSink>,
            drops: Arc::clone(inner.core.drops()),
            limits: inner.span_limits,
        })
    }

    /// Runs the observable callbacks and returns the cumulative state of every instrument.
    ///
    /// The snapshot carries the resource, families sorted by name and points sorted by attributes,
    /// so equal state gives an equal snapshot. The self-metrics are included.
    #[must_use]
    pub fn collect(&self) -> MetricSnapshot {
        self.inner.collect()
    }

    /// An owned snapshot of the drop counts (the same numbers as
    /// `pawells.telemetry.records.dropped`).
    #[must_use]
    pub fn diagnostics(&self) -> Diagnostics {
        self.inner.core.drops().snapshot()
    }

    /// The attribute limits set with [`TelemetryBuilder::attribute_limits`], else the defaults.
    #[must_use]
    pub fn attribute_limits(&self) -> AttributeLimits {
        self.inner.limits
    }
}

/// Prints counts and flags only.
impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Telemetry")
            .field("registry", self.inner.core.registry())
            .field("exporters", &self.inner.exporters.len())
            .field("metrics_pull", &self.inner.metrics_pull)
            .field("span_exporters", &self.inner.lanes.lanes.len())
            .finish_non_exhaustive()
    }
}

/// One gauge point of value 1 per instrument with an overflow series, sorted by instrument name
/// (families arrive sorted by name).
fn overflow_points(families: &[Family], core: &MeterCore) -> Vec<Point> {
    let time = u64::try_from(core.clock().now_unix_nanos()).unwrap_or(0);
    let Ok(key) = Key::new("instrument") else {
        return Vec::new();
    };
    families
        .iter()
        .filter(|f| {
            f.points()
                .iter()
                .any(|p| p.attributes().get(OVERFLOW_LABEL).is_some())
        })
        .map(|f| {
            let attrs = Attributes::from_pairs([(key.clone(), Value::from(f.descriptor().name()))]);
            Point::from(GaugePoint::new(attrs, time, time, NumberValue::Int(1)))
        })
        .collect()
}

/// Source of `pawells.telemetry.records.dropped`: one sum point per non-zero `(signal, reason)`.
struct DroppedCollector {
    drops: Arc<DropCounters>,
    started: u64,
}

impl Collect for DroppedCollector {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        let (Ok(signal_key), Ok(reason_key)) = (Key::new("signal"), Key::new("reason")) else {
            return Vec::new();
        };
        self.drops
            .snapshot()
            .entries()
            .iter()
            .map(|entry| {
                let attrs = Attributes::from_pairs([
                    (signal_key.clone(), Value::from(entry.signal().as_str())),
                    (reason_key.clone(), Value::from(entry.reason().as_str())),
                ]);
                let count = i64::try_from(entry.count()).unwrap_or(i64::MAX);
                SumPoint::new(
                    attrs,
                    self.started,
                    time_unix_nano,
                    true,
                    NumberValue::Int(count),
                )
                .into()
            })
            .collect()
    }
}

/// Source of the overflow self-metric. [`Telemetry::collect`] fills its points from the other
/// families, so the registry-level collector yields none.
struct OverflowCollector;

impl Collect for OverflowCollector {
    fn collect(&self, _time_unix_nano: u64) -> Vec<Point> {
        Vec::new()
    }
}

/// Span counts by export outcome, fed by [`MeteredExporter`]. The `dropped` outcome adds the
/// spans an open circuit refused, read from the drop counters.
#[derive(Default)]
struct ExportCounts {
    ok: AtomicU64,
    retried: AtomicU64,
    rejected: AtomicU64,
    dropped: AtomicU64,
}

/// Source of `pawells.telemetry.exports`: one sum point per non-zero outcome, in a fixed order.
struct ExportsCollector {
    counts: Arc<ExportCounts>,
    drops: Arc<DropCounters>,
    started: u64,
}

impl Collect for ExportsCollector {
    fn collect(&self, time_unix_nano: u64) -> Vec<Point> {
        let (Ok(signal_key), Ok(outcome_key)) = (Key::new("signal"), Key::new("outcome")) else {
            return Vec::new();
        };
        let snapshot = self.drops.snapshot();
        let dropped = self
            .counts
            .dropped
            .load(Ordering::Relaxed)
            .saturating_add(snapshot.count(Signal::Traces, Reason::CircuitOpen));
        [
            ("ok", self.counts.ok.load(Ordering::Relaxed)),
            ("retried", self.counts.retried.load(Ordering::Relaxed)),
            ("rejected", self.counts.rejected.load(Ordering::Relaxed)),
            ("dropped", dropped),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(outcome, count)| {
            let attrs = Attributes::from_pairs([
                (signal_key.clone(), Value::from(Signal::Traces.as_str())),
                (outcome_key.clone(), Value::from(outcome)),
            ]);
            SumPoint::new(
                attrs,
                self.started,
                time_unix_nano,
                true,
                NumberValue::Int(i64::try_from(count).unwrap_or(i64::MAX)),
            )
            .into()
        })
        .collect()
    }
}

/// What the lanes feed: the outcome counts and the duration series of the traces signal.
struct ExportMetrics {
    counts: Arc<ExportCounts>,
    duration: BoundHistogram,
}

/// Registers `pawells.telemetry.exports` and `pawells.telemetry.export.duration` (a telemetry with a span
/// exporter).
fn register_export_metrics(
    core: &Arc<MeterCore>,
    drops: &Arc<DropCounters>,
    started: u64,
) -> Result<ExportMetrics, TelemetryError> {
    let counts = Arc::new(ExportCounts::default());
    let exports = Descriptor::builder(EXPORTS_NAME, InstrumentKind::Counter)
        .description(
            "Spans by export outcome: ok, retried (attempt failed, may be retried), rejected \
             (refused for good), dropped (no verdict: exporter panic, open circuit).",
        )
        .unit("{span}")
        .value_type(ValueType::Int)
        .labels(["signal", "outcome"])
        .build()?;
    core.registry()
        .register(SELF_SCOPE, exports, || Registrant {
            collector: Arc::new(ExportsCollector {
                counts: Arc::clone(&counts),
                drops: Arc::clone(drops),
                started,
            }),
            handle: Arc::new(()),
        })?;
    let histogram = Meter::new(SELF_SCOPE, Arc::clone(core))
        .histogram(EXPORT_DURATION_NAME)
        .description("Duration of one export call, on the injected monotonic clock.")
        .unit("s")
        .label_names(&["signal"])
        .build()?;
    let attrs =
        Attributes::from_pairs([(Key::new("signal")?, Value::from(Signal::Traces.as_str()))]);
    Ok(ExportMetrics {
        counts,
        duration: histogram.bind(&attrs),
    })
}

/// Registers `pawells.telemetry.queue.size`, which sums the spans held by the lanes.
fn register_queue_size(core: &Arc<MeterCore>, lanes: &Arc<Lanes>) -> Result<(), TelemetryError> {
    let attrs =
        Attributes::from_pairs([(Key::new("signal")?, Value::from(Signal::Traces.as_str()))]);
    // Weak: the registry lives in the core, and the lanes (exporters, transports, credentials)
    // must not stay reachable from it once the last handle is gone.
    let lanes = Arc::downgrade(lanes);
    Meter::new(SELF_SCOPE, Arc::clone(core))
        .observable_gauge(QUEUE_SIZE_NAME, move |observer| {
            let Some(lanes) = lanes.upgrade() else {
                return;
            };
            let held = u32::try_from(lanes.queued()).unwrap_or(u32::MAX);
            observer.observe(f64::from(held), &attrs);
        })
        .description("Spans waiting in the lanes of a signal, in flight included.")
        .unit("{span}")
        .label_names(&["signal"])
        .build()?;
    Ok(())
}

/// A span exporter that counts the outcome of every export and times it on the injected
/// monotonic clock. Everything else is the inner exporter's.
struct MeteredExporter {
    inner: Arc<dyn SpanExporter>,
    clock: Arc<dyn Clock + Send + Sync>,
    counts: Arc<ExportCounts>,
    duration: BoundHistogram,
}

/// Times one export and counts its spans when dropped, so a panicking exporter is timed and
/// counted as `dropped` too: `counter` starts as the dropped one and moves once there is a verdict.
struct ExportTimer<'a> {
    owner: &'a MeteredExporter,
    start: u64,
    spans: u64,
    counter: &'a AtomicU64,
}

impl Drop for ExportTimer<'_> {
    fn drop(&mut self) {
        let elapsed = self
            .owner
            .clock
            .monotonic_nanos()
            .saturating_sub(self.start);
        self.owner
            .duration
            .record(Duration::from_nanos(elapsed).as_secs_f64());
        let spans = self.spans;
        let _ = self
            .counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(spans))
            });
    }
}

impl MeteredExporter {
    /// The exporter's `rejected` stat, `0` when its `stats` panics.
    fn rejected_total(&self) -> u64 {
        catch_unwind(AssertUnwindSafe(|| self.inner.stats().rejected())).unwrap_or(0)
    }
}

impl SpanExporter for MeteredExporter {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        let mut timer = ExportTimer {
            owner: self,
            start: self.clock.monotonic_nanos(),
            spans: u64::try_from(spans.len()).unwrap_or(u64::MAX),
            counter: &self.counts.dropped,
        };
        let before = self.rejected_total();
        let result = self.inner.export(spans);
        timer.counter = match &result {
            Ok(()) => {
                // A partial success is `Ok` with the refused spans in the exporter's stats: move
                // them from `ok` to `rejected`. One lane serves one exporter one batch at a time.
                let refused = self
                    .rejected_total()
                    .saturating_sub(before)
                    .min(timer.spans);
                timer.spans -= refused;
                let _ = self.counts.rejected.try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |total| Some(total.saturating_add(refused)),
                );
                &self.counts.ok
            }
            Err(ExportError::Retryable { .. } | ExportError::Timeout) => &self.counts.retried,
            Err(ExportError::Permanent | ExportError::Shutdown) => &self.counts.rejected,
        };
        result
    }

    fn force_flush(&self, timeout: Duration) -> Result<(), ExportError> {
        self.inner.force_flush(timeout)
    }

    fn shutdown(&self, timeout: Duration) -> Result<(), ExportError> {
        self.inner.shutdown(timeout)
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stats(&self) -> crate::export::ExporterStats {
        self.inner.stats()
    }
}

/// Registers the two self-metrics in the registry of `core`.
fn register_self_metrics(
    core: &MeterCore,
    drops: &Arc<DropCounters>,
    started: u64,
) -> Result<(), TelemetryError> {
    let dropped = Descriptor::builder(DROPPED_NAME, InstrumentKind::Counter)
        .description("Records dropped by the telemetry pipeline.")
        .unit("{record}")
        .value_type(ValueType::Int)
        .labels(["signal", "reason"])
        .build()?;
    core.registry()
        .register(SELF_SCOPE, dropped, || Registrant {
            collector: Arc::new(DroppedCollector {
                drops: Arc::clone(drops),
                started,
            }),
            handle: Arc::new(()),
        })?;
    let overflow = Descriptor::builder(OVERFLOW_NAME, InstrumentKind::Gauge)
        .description("Instruments that fold series into their overflow series (1 each).")
        .value_type(ValueType::Int)
        .labels(["instrument"])
        .build()?;
    core.registry()
        .register(SELF_SCOPE, overflow, || Registrant {
            collector: Arc::new(OverflowCollector),
            handle: Arc::new(()),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::SpanContext;
    use crate::export::NullExporter;
    use crate::ids::{SpanId, TraceId};
    use crate::sampling::Decision;
    use crate::trace::SpanKind;
    use pawells_core::clock::ManualClock;
    use pawells_core::ids::SeededEntropy;

    /// Keeps what it is given, in order.
    #[derive(Default)]
    struct Recorder {
        spans: Mutex<Vec<SpanData>>,
    }

    impl SpanExporter for Recorder {
        fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
            self.spans
                .lock()
                .expect("lock")
                .extend(spans.iter().cloned());
            Ok(())
        }
        fn force_flush(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
        fn shutdown(&self, _: Duration) -> Result<(), ExportError> {
            Ok(())
        }
    }

    fn ids() -> Arc<dyn IdGenerator> {
        Arc::new(EntropyIds::new(SeededEntropy::new(9)))
    }

    fn with_spans(recorders: &[&Arc<Recorder>]) -> TelemetryBuilder {
        let mut builder = Telemetry::builder(resource())
            .clock(Arc::new(ManualClock::new(0)))
            .id_generator(ids());
        for recorder in recorders {
            builder = builder.span_exporter(Arc::<Recorder>::clone(recorder));
        }
        builder
    }

    #[test]
    fn tracer_without_exporter_gives_non_recording_spans() {
        let telemetry = Telemetry::builder(resource())
            .clock(Arc::new(ManualClock::new(0)))
            .metrics_pull(true)
            .build()
            .expect("builds");
        let span = telemetry.tracer("t").span("op").start();
        assert!(!span.is_recording());
        assert!(!span.context().sampled);
        let other = telemetry.tracer("t").span("op").start();
        assert_ne!(span.context().span_id, other.context().span_id);
    }

    #[test]
    fn handles_without_id_generator_never_repeat_trace_ids() {
        let build = || {
            Telemetry::builder(resource())
                .clock(Arc::new(ManualClock::new(0)))
                .metrics_pull(true)
                .build()
                .expect("builds")
        };
        let (first, second) = (build(), build());
        let ids = |telemetry: &Telemetry| {
            let tracer = telemetry.tracer("t");
            (0..8)
                .map(|_| tracer.span("op").start().context().trace_id.to_string())
                .collect::<Vec<String>>()
        };
        let (a, b) = (ids(&first), ids(&second));
        let distinct: std::collections::BTreeSet<&String> = a.iter().chain(&b).collect();
        assert_eq!(distinct.len(), a.len() + b.len());
    }

    #[test]
    fn spans_without_id_generator_is_rejected() {
        let result = Telemetry::builder(resource())
            .clock(Arc::new(ManualClock::new(0)))
            .span_exporter(Arc::new(Recorder::default()))
            .build();
        assert_eq!(result.err(), Some(TelemetryError::MissingIdGenerator));
    }

    #[test]
    fn sampler_without_exporter_is_rejected() {
        let base = || {
            Telemetry::builder(resource())
                .clock(Arc::new(ManualClock::new(0)))
                .metrics_pull(true)
        };
        for builder in [
            base().sampler(Arc::new(AlwaysOn)),
            base().span_limits(SpanLimits::default()),
            base().trust_remote_sampling(true),
        ] {
            assert_eq!(
                builder.build().err(),
                Some(TelemetryError::SpanOptionsWithoutExporter)
            );
        }
    }

    #[test]
    fn span_exporter_alone_is_a_valid_telemetry() {
        let recorder = Arc::new(Recorder::default());
        assert!(with_spans(&[&recorder]).build().is_ok());
    }

    #[test]
    fn metrics_only_telemetry_is_unchanged() {
        let telemetry = Telemetry::builder(resource())
            .clock(Arc::new(ManualClock::new(0)))
            .metrics_pull(true)
            .build()
            .expect("builds");
        assert!(telemetry.inner.lanes.lanes.is_empty());
        assert!(
            telemetry
                .inner
                .flush_spans(u64::MAX, Finish::Flush)
                .is_empty()
        );
        assert_eq!(telemetry.inner.core.registry().len(), 2);
    }

    #[test]
    fn ended_span_reaches_every_lane() {
        let (a, b) = (Arc::new(Recorder::default()), Arc::new(Recorder::default()));
        let telemetry = with_spans(&[&a, &b]).build().expect("builds");
        telemetry.tracer("t").span("op").start().end();
        let reports = telemetry.inner.flush_spans(u64::MAX, Finish::Flush);
        assert_eq!(reports.len(), 2);
        assert!(reports.iter().all(|r| r.exported() == 1));
        for recorder in [&a, &b] {
            let spans = recorder.spans.lock().expect("lock");
            assert_eq!(spans.len(), 1);
            assert_eq!(spans.first().map(SpanData::name), Some("op"));
        }
    }

    #[test]
    fn full_lane_drops_newest_and_counts_queue_full() {
        let recorder = Arc::new(Recorder::default());
        let telemetry = with_spans(&[&recorder])
            .span_queue(QueueConfig::default().with_capacity(2))
            .build()
            .expect("builds");
        let tracer = telemetry.tracer("t");
        for _ in 0..5 {
            tracer.span("op").start().end();
        }
        assert_eq!(
            telemetry
                .diagnostics()
                .count(Signal::Traces, Reason::QueueFull),
            3
        );
        let reports = telemetry.inner.flush_spans(u64::MAX, Finish::Flush);
        assert_eq!(reports.first().map(ExporterReport::exported), Some(2));
    }

    #[test]
    fn default_sampler_samples_everything() {
        let recorder = Arc::new(Recorder::default());
        let telemetry = with_spans(&[&recorder]).build().expect("builds");
        let tracer = telemetry.tracer("t");
        assert!((0..50).all(|_| tracer.span("op").start().is_recording()));
    }

    #[test]
    fn remote_parent_is_not_trusted_by_default() {
        let remote = |telemetry: &Telemetry| {
            let parent = SpanContext::new(
                TraceId::from_bytes([1; 16]).expect("id"),
                SpanId::from_bytes([1; 8]).expect("id"),
                false,
            )
            .with_remote(true);
            let ctx = crate::context::Context::with_span(parent);
            telemetry
                .tracer("t")
                .span("op")
                .parent(&ctx)
                .start()
                .is_recording()
        };
        let recorder = Arc::new(Recorder::default());
        let untrusted = with_spans(&[&recorder]).build().expect("builds");
        assert!(remote(&untrusted));
        let trusted = with_spans(&[&recorder])
            .trust_remote_sampling(true)
            .build()
            .expect("builds");
        assert!(!remote(&trusted));
    }

    #[test]
    fn explicit_sampler_is_used() {
        struct Never;
        impl Sampler for Never {
            fn should_sample(
                &self,
                _: Option<&SpanContext>,
                _: TraceId,
                _: &str,
                _: SpanKind,
                _: &Attributes,
            ) -> Decision {
                Decision::Drop
            }
        }
        let recorder = Arc::new(Recorder::default());
        let telemetry = with_spans(&[&recorder])
            .sampler(Arc::new(Never))
            .build()
            .expect("builds");
        assert!(!telemetry.tracer("t").span("op").start().is_recording());
    }

    #[test]
    fn debug_is_value_free() {
        let recorder = Arc::new(Recorder::default());
        let telemetry = with_spans(&[&recorder]).build().expect("builds");
        let text = format!("{telemetry:?} {:?}", with_spans(&[&recorder]));
        assert!(!text.contains("svc"));
        assert!(text.contains("span_exporters"));
    }

    fn resource() -> Resource {
        Resource::builder("svc").build().expect("valid resource")
    }

    #[test]
    fn accessors_expose_the_inner_state() {
        let telemetry = Telemetry::builder(resource())
            .clock(Arc::new(ManualClock::new(0)))
            .exporter(Arc::new(NullExporter))
            .build()
            .expect("builds");
        assert_eq!(telemetry.inner.exporters.len(), 1);
        assert!(!telemetry.inner.metrics_pull);
        assert_eq!(telemetry.inner.resource.service_name(), "svc");
        assert_eq!(telemetry.inner.core.registry().len(), 2);
    }
}
