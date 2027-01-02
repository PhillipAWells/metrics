//! Test support: fixed ids and the exporter contract suite (feature `testing`).
//!
//! - [`FixedIds`]: an [`IdGenerator`] that reproduces the same trace and span ids from a seed.
//! - [`run_exporter_contract`]: the cases every [`MetricExporter`] must pass. An implementation
//!   provides an [`ExporterHarness`] that builds a fresh exporter for each case; the suite returns an
//!   [`ExporterContractReport`] naming every failing case instead of panicking at the first, and
//!   every case it skipped because the exporter offers no read-back or scripted failures.
//! - [`run_span_exporter_contract`]: the same shape for [`SpanExporter`], with a
//!   [`SpanExporterHarness`] that builds the exporter with the suite's clock.
//!
//! The suite never fails a case with a recorded value: details name the operation and the error
//! class only. Metric cases are named with the `exporter_` prefix; span cases use the names in
//! [`span_exporter_case_names`].
//!
//! # Examples
//!
//! ```
//! use std::sync::Arc;
//! use pawells_core::clock::ManualClock;
//! use pawells_metrics::testing::{ExporterHarness, ExporterUnderTest, run_exporter_contract};
//! use pawells_metrics::NullExporter;
//!
//! struct Null;
//!
//! impl ExporterHarness for Null {
//!     fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
//!         ExporterUnderTest::new(Arc::new(NullExporter)).accepts_after_shutdown()
//!     }
//! }
//!
//! run_exporter_contract(&Null).assert_success();
//! ```

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_core::ids::SeededEntropy;
use pawells_core::testing::ContractReport;

use crate::{
    AlwaysOff, AlwaysOn, Attributes, EntropyIds, ExportError, IdGenerator, Key, MetricExporter,
    MetricSnapshot, OVERFLOW_LABEL, Point, Reason, Resource, Sampler, Signal, SpanContext,
    SpanData, SpanExporter, SpanId, SpanKind, SpanLimits, Telemetry, TraceId, Value,
};

/// An [`IdGenerator`] that yields the same ids for the same seed.
///
/// It draws from [`SeededEntropy`] through [`EntropyIds`], so ids are never all-zero and two
/// generators with one seed produce identical sequences. Not for production ids. `Debug` prints no
/// generator state.
///
/// # Examples
///
/// ```
/// use pawells_metrics::IdGenerator;
/// use pawells_metrics::testing::FixedIds;
///
/// let (a, b) = (FixedIds::new(42), FixedIds::new(42));
/// assert_eq!(a.new_trace_id(), b.new_trace_id());
/// assert_eq!(a.new_span_id(), b.new_span_id());
/// assert_ne!(a.new_trace_id(), a.new_trace_id());
/// ```
pub struct FixedIds {
    inner: EntropyIds<SeededEntropy>,
}

impl FixedIds {
    /// A generator whose sequence is fixed by `seed`; any seed, including zero, is valid.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            inner: EntropyIds::new(SeededEntropy::new(seed)),
        }
    }
}

impl IdGenerator for FixedIds {
    fn new_trace_id(&self) -> TraceId {
        self.inner.new_trace_id()
    }

    fn new_span_id(&self) -> SpanId {
        self.inner.new_span_id()
    }
}

impl fmt::Debug for FixedIds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedIds").finish_non_exhaustive()
    }
}

type Received = Box<dyn Fn() -> Vec<MetricSnapshot> + Send + Sync>;
type Script = Box<dyn Fn(ExportError) + Send + Sync>;

/// One exporter built by an [`ExporterHarness`], with the optional hooks the suite uses.
///
/// Without [`with_received`](Self::with_received) the cases that read back what the exporter
/// accepted are reported as skipped once their other checks pass. Without
/// [`with_scripted_failures`](Self::with_scripted_failures) the scripted-failure cases are
/// skipped. By default the exporter must return
/// [`ExportError::Shutdown`] from `export` after `shutdown`; an exporter that accepts and discards
/// everything opts out with [`accepts_after_shutdown`](Self::accepts_after_shutdown).
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_metrics::NullExporter;
/// use pawells_metrics::testing::ExporterUnderTest;
///
/// let under_test = ExporterUnderTest::new(Arc::new(NullExporter)).accepts_after_shutdown();
/// assert!(format!("{under_test:?}").contains("ExporterUnderTest"));
/// ```
pub struct ExporterUnderTest {
    exporter: Arc<dyn MetricExporter>,
    received: Option<Received>,
    script: Option<Script>,
    rejects_after_shutdown: bool,
}

impl ExporterUnderTest {
    /// Wraps `exporter` with no hooks.
    #[must_use]
    pub fn new(exporter: Arc<dyn MetricExporter>) -> Self {
        Self {
            exporter,
            received: None,
            script: None,
            rejects_after_shutdown: true,
        }
    }

    /// Sets how the suite reads the snapshots the exporter accepted, oldest first.
    #[must_use]
    pub fn with_received(
        mut self,
        received: impl Fn() -> Vec<MetricSnapshot> + Send + Sync + 'static,
    ) -> Self {
        self.received = Some(Box::new(received));
        self
    }

    /// Sets how the suite makes the next `export` call fail with a given error.
    #[must_use]
    pub fn with_scripted_failures(
        mut self,
        script: impl Fn(ExportError) + Send + Sync + 'static,
    ) -> Self {
        self.script = Some(Box::new(script));
        self
    }

    /// Declares that `export` after `shutdown` is not an error for this exporter.
    #[must_use]
    pub fn accepts_after_shutdown(mut self) -> Self {
        self.rejects_after_shutdown = false;
        self
    }
}

impl fmt::Debug for ExporterUnderTest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExporterUnderTest")
            .field("reads_back", &self.received.is_some())
            .field("scripted_failures", &self.script.is_some())
            .field("rejects_after_shutdown", &self.rejects_after_shutdown)
            .finish_non_exhaustive()
    }
}

/// Builds the exporter under test for each case of [`run_exporter_contract`].
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::InMemoryMetricExporter;
/// use pawells_metrics::testing::{ExporterHarness, ExporterUnderTest, run_exporter_contract};
///
/// struct Memory;
///
/// impl ExporterHarness for Memory {
///     fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
///         let exporter = Arc::new(InMemoryMetricExporter::new());
///         let reader = Arc::clone(&exporter);
///         let script = Arc::clone(&exporter);
///         ExporterUnderTest::new(exporter)
///             .with_received(move || reader.snapshots())
///             .with_scripted_failures(move |error| script.fail_with(error))
///     }
/// }
///
/// run_exporter_contract(&Memory).assert_success();
/// ```
pub trait ExporterHarness {
    /// A fresh exporter for one case. `clock` is the suite's clock for that case; an exporter
    /// that reads time should use it.
    fn create(&self, clock: Arc<ManualClock>) -> ExporterUnderTest;
}

/// The result of an exporter contract run ([`run_exporter_contract`] or
/// [`run_span_exporter_contract`]).
///
/// [`report`](Self::report) holds one pass or fail outcome per case that ran, in run order.
/// [`skipped`](Self::skipped) names, in run order, the cases that could not run their read-back
/// or scripted-failure part because the exporter under test offers no such hook; a skipped case
/// is neither passed nor failed. Every case is either in the report or skipped, so
/// [`len`](Self::len) equals the number of case names.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::NullExporter;
/// use pawells_metrics::testing::{
///     ExporterHarness, ExporterUnderTest, exporter_case_names, run_exporter_contract,
/// };
///
/// struct Null;
///
/// impl ExporterHarness for Null {
///     fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
///         ExporterUnderTest::new(Arc::new(NullExporter)).accepts_after_shutdown()
///     }
/// }
///
/// let run = run_exporter_contract(&Null);
/// assert!(run.is_success());
/// // A null exporter offers no read-back, so those cases are skipped, not passed.
/// assert!(run.skipped().contains(&"exporter_accepts_a_large_snapshot"));
/// assert_eq!(run.len(), exporter_case_names().len());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExporterContractReport {
    report: ContractReport,
    skipped: Vec<&'static str>,
}

impl ExporterContractReport {
    fn new(suite: &str) -> Self {
        Self {
            report: ContractReport::new(suite),
            skipped: Vec::new(),
        }
    }

    fn record(&mut self, name: &'static str, outcome: Result<Outcome, ()>) {
        match outcome {
            Ok(Ok(())) => self.report.pass(name),
            Ok(Err(CaseError::Skipped)) => self.skipped.push(name),
            Ok(Err(CaseError::Failed(reason))) => self.report.fail(name, reason),
            Err(()) => self.report.fail(name, "the case panicked"),
        }
    }

    /// The pass and fail outcomes of the cases that ran, in run order.
    #[must_use]
    pub fn report(&self) -> &ContractReport {
        &self.report
    }

    /// The cases skipped for a missing read-back or scripted-failure hook, in run order.
    #[must_use]
    pub fn skipped(&self) -> &[&'static str] {
        &self.skipped
    }

    /// The failing outcomes, in run order.
    pub fn failures(&self) -> impl Iterator<Item = &pawells_core::testing::ContractOutcome> {
        self.report.failures()
    }

    /// Whether no case failed. Skipped cases do not count as failures.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.report.is_success()
    }

    /// The number of cases: those that ran plus those skipped.
    #[must_use]
    pub fn len(&self) -> usize {
        self.report.len().saturating_add(self.skipped.len())
    }

    /// Whether no case was recorded (never true for a finished run).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Panics with the full report when any case failed.
    ///
    /// # Panics
    ///
    /// When [`is_success`](Self::is_success) is false.
    pub fn assert_success(&self) {
        assert!(self.is_success(), "{self}");
    }
}

impl fmt::Display for ExporterContractReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.report)?;
        for name in &self.skipped {
            write!(f, "\nSKIP {name}")?;
        }
        Ok(())
    }
}

/// The time budget the suite passes to `force_flush` and `shutdown`.
const BUDGET: Duration = Duration::from_secs(1);

/// How many distinct series the large-snapshot case records.
const LARGE_SERIES: usize = 300;

/// What a case receives.
struct Ctx {
    clock: Arc<ManualClock>,
    sut: ExporterUnderTest,
}

/// Why a case did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CaseError {
    /// A check failed; the detail names the operation and error class only.
    Failed(String),
    /// The checks that could run held, but the case's read-back or scripted part needs a hook the
    /// exporter under test does not offer.
    Skipped,
}

impl From<String> for CaseError {
    fn from(detail: String) -> Self {
        Self::Failed(detail)
    }
}

/// `Ok` when every check of the case ran and held.
type Outcome = Result<(), CaseError>;
type CaseFn = fn(&Ctx) -> Outcome;

const CASES: &[(&str, CaseFn)] = &[
    ("exporter_name_is_non_empty", name_is_non_empty),
    ("exporter_is_send_and_sync", is_send_and_sync),
    ("exporter_accepts_an_empty_snapshot", accepts_empty_snapshot),
    ("exporter_accepts_a_large_snapshot", accepts_large_snapshot),
    (
        "exporter_receives_a_registered_and_recorded_instrument",
        receives_recorded_instrument,
    ),
    (
        "exporter_never_receives_an_undeclared_label",
        never_receives_undeclared_label,
    ),
    (
        "exporter_receives_the_cardinality_overflow_series",
        receives_overflow_series,
    ),
    (
        "exporter_force_flush_is_idempotent",
        force_flush_is_idempotent,
    ),
    (
        "exporter_force_flush_succeeds_after_an_export",
        force_flush_after_export,
    ),
    ("exporter_shutdown_is_idempotent", shutdown_is_idempotent),
    (
        "exporter_rejects_export_after_shutdown",
        rejects_export_after_shutdown,
    ),
    (
        "exporter_surfaces_a_scripted_failure_class",
        surfaces_scripted_failure,
    ),
    (
        "exporter_failure_is_counted_by_the_pipeline",
        failure_is_counted_by_pipeline,
    ),
];

/// The names of the cases [`run_exporter_contract`] runs, in order.
///
/// # Examples
///
/// ```
/// use pawells_metrics::testing::exporter_case_names;
///
/// let names = exporter_case_names();
/// assert!(names.iter().all(|n| n.starts_with("exporter_")));
/// ```
#[must_use]
pub fn exporter_case_names() -> Vec<&'static str> {
    CASES.iter().map(|(name, _)| *name).collect()
}

/// Runs every exporter contract case against fresh exporters from `harness`.
///
/// Each case gets its own exporter and `ManualClock`. A case that panics is reported as failed. The
/// report is never empty, so `is_success` cannot hold for a suite that ran nothing.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::InMemoryMetricExporter;
/// use pawells_metrics::testing::{
///     ExporterHarness, ExporterUnderTest, exporter_case_names, run_exporter_contract,
/// };
///
/// struct Memory;
///
/// impl ExporterHarness for Memory {
///     fn create(&self, _clock: Arc<ManualClock>) -> ExporterUnderTest {
///         ExporterUnderTest::new(Arc::new(InMemoryMetricExporter::new()))
///     }
/// }
///
/// let report = run_exporter_contract(&Memory);
/// assert_eq!(report.len(), exporter_case_names().len());
/// ```
#[must_use]
pub fn run_exporter_contract(harness: &dyn ExporterHarness) -> ExporterContractReport {
    let mut report = ExporterContractReport::new("metric_exporter");
    for (name, case) in CASES {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let clock = Arc::new(ManualClock::new(1_000));
            let sut = harness.create(Arc::clone(&clock));
            case(&Ctx { clock, sut })
        }));
        match result {
            Ok(outcome) => report.record(name, Ok(outcome)),
            Err(payload) => {
                let _ = catch_unwind(AssertUnwindSafe(move || drop(payload)));
                report.record(name, Err(()));
            }
        }
    }
    report
}

fn check(condition: bool, what: &str) -> Outcome {
    if condition {
        Ok(())
    } else {
        Err(CaseError::Failed(what.to_owned()))
    }
}

fn expect_ok(operation: &str, result: Result<(), ExportError>) -> Outcome {
    result.map_err(|error| CaseError::Failed(format!("{operation} failed with {error:?}")))
}

fn empty_snapshot() -> Result<MetricSnapshot, String> {
    let resource = Resource::builder("contract")
        .build()
        .map_err(|_| "building the resource failed".to_owned())?;
    Ok(MetricSnapshot::new(resource, Vec::new()))
}

fn telemetry(ctx: &Ctx) -> Result<Telemetry, String> {
    let resource = Resource::builder("contract")
        .build()
        .map_err(|_| "building the resource failed".to_owned())?;
    Telemetry::builder(resource)
        .clock(Arc::clone(&ctx.clock) as _)
        .exporter(Arc::clone(&ctx.sut.exporter))
        .build()
        .map_err(|_| "building the telemetry handle failed".to_owned())
}

fn label(name: &str, value: &str) -> Result<(Key, Value), String> {
    let key = Key::new(name).map_err(|_| "building a label key failed".to_owned())?;
    Ok((key, Value::from(value)))
}

/// The points of the family `name` in the latest snapshot the exporter accepted, or `None` when
/// the exporter cannot be read back.
fn latest_points(ctx: &Ctx, name: &str) -> Result<Option<Vec<Point>>, String> {
    let Some(received) = &ctx.sut.received else {
        return Ok(None);
    };
    let snapshots = received();
    let latest = snapshots
        .last()
        .ok_or_else(|| "the exporter holds no snapshot after a flush".to_owned())?;
    let family = latest
        .families()
        .iter()
        .find(|f| f.descriptor().name() == name)
        .ok_or_else(|| "the instrument is missing from the received snapshot".to_owned())?;
    Ok(Some(family.points().to_vec()))
}

fn name_is_non_empty(ctx: &Ctx) -> Outcome {
    check(
        !ctx.sut.exporter.name().is_empty(),
        "name() returned an empty string",
    )
}

fn is_send_and_sync(_ctx: &Ctx) -> Outcome {
    fn assert_send_sync<T: Send + Sync + ?Sized>() {}
    assert_send_sync::<dyn MetricExporter>();
    assert_send_sync::<Arc<dyn MetricExporter>>();
    Ok(())
}

fn accepts_empty_snapshot(ctx: &Ctx) -> Outcome {
    expect_ok("export", ctx.sut.exporter.export(&empty_snapshot()?))
}

fn accepts_large_snapshot(ctx: &Ctx) -> Outcome {
    let telemetry = telemetry(ctx)?;
    let counter = telemetry
        .meter("contract")
        .counter::<u64>("contract.large")
        .label_names(&["series"])
        .series_limit(LARGE_SERIES * 2)
        .build()
        .map_err(|_| "registering the counter failed".to_owned())?;
    for i in 0..LARGE_SERIES {
        let attrs = Attributes::from_pairs([label("series", &format!("s{i}"))?]);
        counter.add(1, &attrs);
    }
    let snapshot = telemetry.collect();
    expect_ok("export", ctx.sut.exporter.export(&snapshot))?;
    match latest_points(ctx, "contract.large")? {
        Some(points) => check(
            points.len() == LARGE_SERIES,
            "the received snapshot lost series",
        ),
        None => Err(CaseError::Skipped),
    }
}

fn receives_recorded_instrument(ctx: &Ctx) -> Outcome {
    let telemetry = telemetry(ctx)?;
    let counter = telemetry
        .meter("contract")
        .counter::<u64>("contract.jobs")
        .build()
        .map_err(|_| "registering the counter failed".to_owned())?;
    counter.add(3, &Attributes::new());
    let report = telemetry.force_flush(BUDGET);
    check(
        report.exported() == 1 && report.dropped() == 0,
        "force_flush did not report one delivered export",
    )?;
    let Some(points) = latest_points(ctx, "contract.jobs")? else {
        return Err(CaseError::Skipped);
    };
    match points.as_slice() {
        [Point::Sum(sum)] => check(
            (sum.value().as_f64() - 3.0).abs() < f64::EPSILON,
            "the received counter value differs from the recorded one",
        ),
        _ => Err(CaseError::Failed(
            "the received counter is not exactly one sum point".to_owned(),
        )),
    }
}

fn never_receives_undeclared_label(ctx: &Ctx) -> Outcome {
    let telemetry = telemetry(ctx)?;
    let counter = telemetry
        .meter("contract")
        .counter::<u64>("contract.labels")
        .label_names(&["known"])
        .build()
        .map_err(|_| "registering the counter failed".to_owned())?;
    counter.add(
        1,
        &Attributes::from_pairs([label("known", "a")?, label("undeclared", "b")?]),
    );
    check(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::UnknownLabel)
            >= 1,
        "the undeclared label was not counted as dropped",
    )?;
    let _ = telemetry.force_flush(BUDGET);
    let Some(points) = latest_points(ctx, "contract.labels")? else {
        return Err(CaseError::Skipped);
    };
    check(
        points
            .iter()
            .all(|p| p.attributes().get("undeclared").is_none()),
        "an undeclared label reached the exporter",
    )
}

fn receives_overflow_series(ctx: &Ctx) -> Outcome {
    let telemetry = telemetry(ctx)?;
    let counter = telemetry
        .meter("contract")
        .counter::<u64>("contract.busy")
        .label_names(&["id"])
        .series_limit(2)
        .build()
        .map_err(|_| "registering the counter failed".to_owned())?;
    for i in 0..5 {
        counter.add(1, &Attributes::from_pairs([label("id", &format!("v{i}"))?]));
    }
    check(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::Cardinality)
            == 3,
        "the folded records were not counted as cardinality drops",
    )?;
    let _ = telemetry.force_flush(BUDGET);
    let Some(points) = latest_points(ctx, "contract.busy")? else {
        return Err(CaseError::Skipped);
    };
    check(
        points
            .iter()
            .any(|p| p.attributes().get(OVERFLOW_LABEL).is_some()),
        "the overflow series did not reach the exporter",
    )
}

fn force_flush_is_idempotent(ctx: &Ctx) -> Outcome {
    expect_ok("first force_flush", ctx.sut.exporter.force_flush(BUDGET))?;
    expect_ok("second force_flush", ctx.sut.exporter.force_flush(BUDGET))
}

fn force_flush_after_export(ctx: &Ctx) -> Outcome {
    expect_ok("export", ctx.sut.exporter.export(&empty_snapshot()?))?;
    expect_ok("force_flush", ctx.sut.exporter.force_flush(BUDGET))?;
    expect_ok("second force_flush", ctx.sut.exporter.force_flush(BUDGET))
}

fn shutdown_is_idempotent(ctx: &Ctx) -> Outcome {
    expect_ok("first shutdown", ctx.sut.exporter.shutdown(BUDGET))?;
    expect_ok("second shutdown", ctx.sut.exporter.shutdown(BUDGET))
}

fn rejects_export_after_shutdown(ctx: &Ctx) -> Outcome {
    expect_ok("shutdown", ctx.sut.exporter.shutdown(BUDGET))?;
    let result = ctx.sut.exporter.export(&empty_snapshot()?);
    if ctx.sut.rejects_after_shutdown {
        check(
            result == Err(ExportError::Shutdown),
            "export after shutdown did not return Shutdown",
        )
    } else {
        Ok(())
    }
}

fn surfaces_scripted_failure(ctx: &Ctx) -> Outcome {
    let Some(script) = &ctx.sut.script else {
        return Err(CaseError::Skipped);
    };
    let classes = [
        ExportError::Retryable { after: None },
        ExportError::Permanent,
        ExportError::Timeout,
    ];
    for class in classes {
        script(class);
        check(
            ctx.sut.exporter.export(&empty_snapshot()?) == Err(class),
            "export did not return the scripted error class",
        )?;
    }
    expect_ok(
        "export after the scripted failures",
        ctx.sut.exporter.export(&empty_snapshot()?),
    )
}

fn failure_is_counted_by_pipeline(ctx: &Ctx) -> Outcome {
    let Some(script) = &ctx.sut.script else {
        return Err(CaseError::Skipped);
    };
    let telemetry = telemetry(ctx)?;
    script(ExportError::Permanent);
    let report = telemetry.force_flush(BUDGET);
    check(
        report.dropped() >= 1,
        "the failed export was not reported as dropped",
    )?;
    check(
        telemetry
            .diagnostics()
            .count(Signal::Metrics, Reason::ExportFailed)
            >= 1,
        "the failed export was not counted as export_failed",
    )
}

type SpanReceived = Box<dyn Fn() -> Vec<SpanData> + Send + Sync>;
type SpanScript = Box<dyn Fn(ExportError) + Send + Sync>;

/// One span exporter built by a [`SpanExporterHarness`], with the optional hooks the suite uses.
///
/// Without [`with_received`](Self::with_received) the cases that read back accepted spans are
/// reported as skipped once their other checks pass. Without
/// [`with_scripted_failures`](Self::with_scripted_failures) the `error_classification` case is
/// skipped. By default `export` after `shutdown`
/// must return [`ExportError::Shutdown`]; an exporter that accepts and discards everything opts out
/// with [`accepts_after_shutdown`](Self::accepts_after_shutdown).
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_metrics::NullSpanExporter;
/// use pawells_metrics::testing::SpanExporterUnderTest;
///
/// let under_test = SpanExporterUnderTest::new(Arc::new(NullSpanExporter)).accepts_after_shutdown();
/// assert!(format!("{under_test:?}").contains("SpanExporterUnderTest"));
/// ```
pub struct SpanExporterUnderTest {
    exporter: Arc<dyn SpanExporter>,
    received: Option<SpanReceived>,
    script: Option<SpanScript>,
    rejects_after_shutdown: bool,
}

impl SpanExporterUnderTest {
    /// Wraps `exporter` with no hooks.
    #[must_use]
    pub fn new(exporter: Arc<dyn SpanExporter>) -> Self {
        Self {
            exporter,
            received: None,
            script: None,
            rejects_after_shutdown: true,
        }
    }

    /// Sets how the suite reads the spans the exporter accepted, oldest first.
    #[must_use]
    pub fn with_received(
        mut self,
        received: impl Fn() -> Vec<SpanData> + Send + Sync + 'static,
    ) -> Self {
        self.received = Some(Box::new(received));
        self
    }

    /// Sets how the suite makes the next `export` call fail with a given error.
    #[must_use]
    pub fn with_scripted_failures(
        mut self,
        script: impl Fn(ExportError) + Send + Sync + 'static,
    ) -> Self {
        self.script = Some(Box::new(script));
        self
    }

    /// Declares that `export` after `shutdown` is not an error for this exporter.
    #[must_use]
    pub fn accepts_after_shutdown(mut self) -> Self {
        self.rejects_after_shutdown = false;
        self
    }
}

impl fmt::Debug for SpanExporterUnderTest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanExporterUnderTest")
            .field("reads_back", &self.received.is_some())
            .field("scripted_failures", &self.script.is_some())
            .field("rejects_after_shutdown", &self.rejects_after_shutdown)
            .finish_non_exhaustive()
    }
}

/// Builds the span exporter under test for each case of [`run_span_exporter_contract`].
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::InMemorySpanExporter;
/// use pawells_metrics::testing::{SpanExporterHarness, SpanExporterUnderTest, run_span_exporter_contract};
///
/// struct Memory;
///
/// impl SpanExporterHarness for Memory {
///     fn create(&self, _clock: Arc<ManualClock>) -> SpanExporterUnderTest {
///         let exporter = Arc::new(InMemorySpanExporter::new());
///         let reader = Arc::clone(&exporter);
///         let script = Arc::clone(&exporter);
///         SpanExporterUnderTest::new(exporter)
///             .with_received(move || reader.spans())
///             .with_scripted_failures(move |error| script.fail_with(error))
///     }
/// }
///
/// run_span_exporter_contract(&Memory).assert_success();
/// ```
pub trait SpanExporterHarness {
    /// A fresh exporter for one case. `clock` is the suite's clock for that case.
    fn create(&self, clock: Arc<ManualClock>) -> SpanExporterUnderTest;
}

/// What a span case receives.
struct SpanCtx {
    clock: Arc<ManualClock>,
    sut: SpanExporterUnderTest,
}

type SpanCaseFn = fn(&SpanCtx) -> Outcome;

const SPAN_CASES: &[(&str, SpanCaseFn)] = &[
    ("export_then_read", export_then_read),
    ("limits_counts_visible", limits_counts_visible),
    ("flush_is_idempotent", flush_is_idempotent),
    ("shutdown_is_idempotent", span_shutdown_is_idempotent),
    ("error_classification", error_classification),
    ("unsampled_never_exported", unsampled_never_exported),
    (
        "export_after_shutdown_is_shutdown_error",
        export_after_shutdown_is_shutdown_error,
    ),
    (
        "concurrent_export_is_lossless",
        concurrent_export_is_lossless,
    ),
];

/// The live sender threads `pawells-metrics-<signal>` of this process (feature `http`), for
/// example `live_sender_threads("traces")`.
///
/// A test hook, not API: the count is kept by the sender-thread machinery itself, so it works on
/// every platform. A thread counts from before its spawn until its loop returns.
#[cfg(feature = "http")]
#[doc(hidden)]
#[must_use]
pub fn live_sender_threads(signal: &str) -> usize {
    crate::http::live::count(signal)
}

/// Waits until [`live_sender_threads`] of `signal` equals `expected` or `timeout` passes, without
/// polling; returns whether the count was reached (feature `http`). A test hook, not API.
#[cfg(feature = "http")]
#[doc(hidden)]
#[must_use]
pub fn wait_for_sender_threads(signal: &str, expected: usize, timeout: Duration) -> bool {
    crate::http::live::wait_for(signal, expected, timeout)
}

/// The names of the cases [`run_span_exporter_contract`] runs, in order.
///
/// # Examples
///
/// ```
/// use pawells_metrics::testing::span_exporter_case_names;
///
/// assert!(span_exporter_case_names().contains(&"export_then_read"));
/// ```
#[must_use]
pub fn span_exporter_case_names() -> Vec<&'static str> {
    SPAN_CASES.iter().map(|(name, _)| *name).collect()
}

/// Runs every span exporter contract case against fresh exporters from `harness`.
///
/// Each case gets its own exporter and `ManualClock`. A case that panics is reported as failed
/// with the detail `the case panicked`. The report is never empty. Failure details never carry a
/// span value.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::NullSpanExporter;
/// use pawells_metrics::testing::{
///     SpanExporterHarness, SpanExporterUnderTest, run_span_exporter_contract,
///     span_exporter_case_names,
/// };
///
/// struct Null;
///
/// impl SpanExporterHarness for Null {
///     fn create(&self, _clock: Arc<ManualClock>) -> SpanExporterUnderTest {
///         SpanExporterUnderTest::new(Arc::new(NullSpanExporter)).accepts_after_shutdown()
///     }
/// }
///
/// let report = run_span_exporter_contract(&Null);
/// assert_eq!(report.len(), span_exporter_case_names().len());
/// report.assert_success();
/// ```
#[must_use]
pub fn run_span_exporter_contract(harness: &dyn SpanExporterHarness) -> ExporterContractReport {
    let mut report = ExporterContractReport::new("span_exporter");
    for (name, case) in SPAN_CASES {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let clock = Arc::new(ManualClock::new(1_000));
            let sut = harness.create(Arc::clone(&clock));
            case(&SpanCtx { clock, sut })
        }));
        match result {
            Ok(outcome) => report.record(name, Ok(outcome)),
            Err(payload) => {
                let _ = catch_unwind(AssertUnwindSafe(move || drop(payload)));
                report.record(name, Err(()));
            }
        }
    }
    report
}

fn assert_send_sync<T: Send + Sync + ?Sized>() {}

/// A span with `n` as its trace and span id byte (`n` is never zero), one attribute and fixed
/// times, so a read-back can compare it field by field.
fn span_data(n: u8, name: &str) -> Result<SpanData, String> {
    let context = SpanContext::new(
        TraceId::from_bytes([n; 16]).ok_or_else(|| "building a trace id failed".to_owned())?,
        SpanId::from_bytes([n; 8]).ok_or_else(|| "building a span id failed".to_owned())?,
        true,
    );
    let resource = Resource::builder("contract")
        .build()
        .map_err(|_| "building the resource failed".to_owned())?;
    let span = SpanData::new(
        "contract",
        context,
        name,
        SpanKind::Internal,
        1_000 + u64::from(n),
        2_000 + u64::from(n),
        resource,
    );
    Ok(span.with_attributes(Attributes::from_pairs([label("span", name)?])))
}

/// A telemetry handle that exports spans to the exporter under test, with `FixedIds` as the
/// required id generator and the given sampler and span limits.
fn span_telemetry(
    ctx: &SpanCtx,
    limits: Option<SpanLimits>,
    sampler: Arc<dyn Sampler>,
) -> Result<Telemetry, String> {
    let resource = Resource::builder("contract")
        .build()
        .map_err(|_| "building the resource failed".to_owned())?;
    let mut builder = Telemetry::builder(resource)
        .clock(Arc::clone(&ctx.clock) as _)
        .span_exporter(Arc::clone(&ctx.sut.exporter))
        .sampler(sampler)
        .id_generator(Arc::new(FixedIds::new(7)));
    if let Some(limits) = limits {
        builder = builder.span_limits(limits);
    }
    builder
        .build()
        .map_err(|_| "building the telemetry handle failed".to_owned())
}

fn read_back(ctx: &SpanCtx) -> Option<Vec<SpanData>> {
    ctx.sut.received.as_ref().map(|received| received())
}

fn export_then_read(ctx: &SpanCtx) -> Outcome {
    expect_ok("export of an empty batch", ctx.sut.exporter.export(&[]))?;
    let batch = [
        span_data(1, "first")?,
        span_data(2, "second")?,
        span_data(3, "third")?,
    ];
    expect_ok("export", ctx.sut.exporter.export(&batch))?;
    let Some(received) = read_back(ctx) else {
        return Err(CaseError::Skipped);
    };
    check(
        received.as_slice() == batch.as_slice(),
        "the received spans differ from the exported batch in order or data",
    )
}

fn limits_counts_visible(ctx: &SpanCtx) -> Outcome {
    let limits = SpanLimits::default()
        .with_max_attributes(2)
        .map_err(|_| "building the span limits failed".to_owned())?;
    let before = ctx.sut.exporter.stats();
    let telemetry = span_telemetry(ctx, Some(limits), Arc::new(AlwaysOn))?;
    let span = telemetry
        .tracer("contract")
        .span("limited")
        .attribute("a", "1")
        .attribute("b", "2")
        .attribute("c", "3")
        .attribute("d", "4")
        .start();
    span.end();
    let _ = telemetry.force_flush(BUDGET);
    let after = ctx.sut.exporter.stats();
    check(
        after.sent() >= before.sent()
            && after.rejected() >= before.rejected()
            && after.failed() >= before.failed(),
        "the exporter stats decreased",
    )?;
    check(
        after.sent().saturating_sub(before.sent()) <= 1,
        "the exporter stats count more spans than were exported",
    )?;
    let Some(received) = read_back(ctx) else {
        return Err(CaseError::Skipped);
    };
    match received.as_slice() {
        [span] => check(
            span.attributes().len() == 2 && span.dropped_attributes_count() == 2,
            "the span limit was not applied or its dropped count is not visible",
        ),
        _ => Err(CaseError::Failed(
            "the exporter did not receive exactly one span".to_owned(),
        )),
    }
}

fn flush_is_idempotent(ctx: &SpanCtx) -> Outcome {
    expect_ok("first force_flush", ctx.sut.exporter.force_flush(BUDGET))?;
    expect_ok("second force_flush", ctx.sut.exporter.force_flush(BUDGET))?;
    expect_ok(
        "export",
        ctx.sut.exporter.export(&[span_data(1, "flushed")?]),
    )?;
    expect_ok(
        "force_flush after an export",
        ctx.sut.exporter.force_flush(BUDGET),
    )?;
    expect_ok(
        "second force_flush after an export",
        ctx.sut.exporter.force_flush(BUDGET),
    )
}

fn span_shutdown_is_idempotent(ctx: &SpanCtx) -> Outcome {
    expect_ok("first shutdown", ctx.sut.exporter.shutdown(BUDGET))?;
    expect_ok("second shutdown", ctx.sut.exporter.shutdown(BUDGET))
}

fn error_classification(ctx: &SpanCtx) -> Outcome {
    let Some(script) = &ctx.sut.script else {
        return Err(CaseError::Skipped);
    };
    let classes = [
        ExportError::Retryable { after: None },
        ExportError::Permanent,
        ExportError::Timeout,
    ];
    for class in classes {
        script(class);
        check(
            ctx.sut.exporter.export(&[span_data(1, "failing")?]) == Err(class),
            "export did not return the scripted error class",
        )?;
    }
    expect_ok(
        "export after the scripted failures",
        ctx.sut.exporter.export(&[span_data(2, "after")?]),
    )
}

fn unsampled_never_exported(ctx: &SpanCtx) -> Outcome {
    let telemetry = span_telemetry(ctx, None, Arc::new(AlwaysOff))?;
    let before = ctx.sut.exporter.stats();
    let span = telemetry.tracer("contract").span("unsampled").start();
    check(
        !span.is_recording(),
        "a span the sampler dropped reports as recording",
    )?;
    span.end();
    let _ = telemetry.force_flush(BUDGET);
    check(
        ctx.sut.exporter.stats().sent() == before.sent(),
        "an unsampled span was counted as exported",
    )?;
    match read_back(ctx) {
        Some(received) => check(
            received.is_empty(),
            "an unsampled span reached the exporter",
        ),
        None => Err(CaseError::Skipped),
    }
}

fn export_after_shutdown_is_shutdown_error(ctx: &SpanCtx) -> Outcome {
    expect_ok("shutdown", ctx.sut.exporter.shutdown(BUDGET))?;
    let result = ctx.sut.exporter.export(&[span_data(1, "late")?]);
    if ctx.sut.rejects_after_shutdown {
        check(
            result == Err(ExportError::Shutdown),
            "export after shutdown did not return Shutdown",
        )
    } else {
        Ok(())
    }
}

/// Send and Sync are checked on every target. The threaded export runs only where threads exist;
/// on wasm32 the case checks the trait bounds alone.
#[cfg(target_arch = "wasm32")]
fn concurrent_export_is_lossless(_ctx: &SpanCtx) -> Outcome {
    assert_send_sync::<dyn SpanExporter>();
    assert_send_sync::<Arc<dyn SpanExporter>>();
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn concurrent_export_is_lossless(ctx: &SpanCtx) -> Outcome {
    assert_send_sync::<dyn SpanExporter>();
    assert_send_sync::<Arc<dyn SpanExporter>>();
    const THREADS: u8 = 4;
    const PER_THREAD: u8 = 25;
    let exporter: &dyn SpanExporter = &*ctx.sut.exporter;
    let outcomes: Vec<Outcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                scope.spawn(move || -> Outcome {
                    for i in 0..PER_THREAD {
                        // Ids are `t * PER_THREAD + i + 1`, at most 100, so each span is distinct.
                        let n = t * PER_THREAD + i + 1;
                        exporter
                            .export(&[span_data(n, "concurrent")?])
                            .map_err(|error| format!("export failed with {error:?}"))?;
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(CaseError::Failed("a thread panicked".to_owned())))
            })
            .collect()
    });
    outcomes.into_iter().collect::<Outcome>()?;
    match read_back(ctx) {
        Some(received) => check(
            received.len() == usize::from(THREADS) * usize::from(PER_THREAD),
            "concurrent exports lost spans",
        ),
        None => Err(CaseError::Skipped),
    }
}
