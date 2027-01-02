//! Prometheus text 0.0.4 encoder.

use std::collections::BTreeSet;

use super::names::{TranslatedName, translate_name};
use super::render::{
    LabelNames, Le, Shape, TARGET_INFO, push_count, push_escaped, push_float, push_label_body,
    push_number, push_series, push_target_info,
};
use crate::{Family, HistogramPoint, MetricSnapshot, NumberValue, Point, Resource};

/// Content type of the text 0.0.4 exposition, for the `Content-Type` header of a scrape response.
pub const TEXT_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Options of [`encode_text`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::prometheus::TextOptions;
///
/// assert!(!TextOptions::new().includes_target_info());
/// assert!(TextOptions::new().target_info(true).includes_target_info());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TextOptions {
    target_info: bool,
}

impl TextOptions {
    /// Default options: no `target_info` gauge.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the encoder emits the `target_info` gauge built from the snapshot resource.
    #[must_use]
    pub fn target_info(mut self, enabled: bool) -> Self {
        self.target_info = enabled;
        self
    }

    /// True iff the `target_info` gauge is emitted.
    #[must_use]
    pub fn includes_target_info(&self) -> bool {
        self.target_info
    }
}

/// Encodes a snapshot as Prometheus text exposition format 0.0.4.
///
/// The output is deterministic: families are ordered by their `# TYPE` name and series by their
/// attributes. Each family has one `# TYPE` line (and one `# HELP` line when its description is
/// not empty). A monotonic sum is exposed as a `counter` named with `_total`; a histogram as
/// cumulative `_bucket{le="..."}` series ending in `+Inf`, then `_sum` and `_count`. Exemplars and
/// timestamps are never written. Label values escape `\`, `"` and newline, `# HELP` text escapes
/// `\` and newline, so a value cannot forge a series.
///
/// The function is total. A family whose name does not translate, whose points do not match its
/// instrument kind, or whose exposed names clash with an earlier family is left out; an attribute
/// whose key does not translate to a label name (or repeats an earlier translated name) is left
/// out of its series; a series that repeats the label set of an earlier one is left out. The
/// registry rejects such input at registration, so this only matters for hand-built snapshots.
///
/// # Examples
///
/// ```
/// use pawells_metrics::prometheus::{TextOptions, encode_text};
/// use pawells_metrics::{
///     Attributes, Descriptor, Family, InstrumentKind, MetricSnapshot, NumberValue, Resource,
///     SumPoint,
/// };
///
/// let d = Descriptor::builder("jobs.done", InstrumentKind::Counter).build()?;
/// let point = SumPoint::new(Attributes::new(), 0, 1, true, NumberValue::Int(3));
/// let snapshot = MetricSnapshot::new(
///     Resource::builder("svc").build()?,
///     vec![Family::new("scope", d, vec![point.into()])],
/// );
/// assert_eq!(
///     encode_text(&snapshot, &TextOptions::new()),
///     "# TYPE jobs_done_total counter\njobs_done_total 3\n"
/// );
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[must_use]
pub fn encode_text(snapshot: &MetricSnapshot, options: &TextOptions) -> String {
    let mut out = String::new();
    let mut labels = LabelNames::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    if options.target_info {
        write_target_info(&mut out, snapshot.resource(), &mut labels);
        taken.insert(TARGET_INFO.to_owned());
    }
    let mut prepared: Vec<(&Family, TranslatedName)> = snapshot
        .families()
        .iter()
        .filter_map(|family| Some((family, translate_name(family.descriptor()).ok()?)))
        .collect();
    // Stable: families with equal names keep the snapshot order (name, then scope).
    prepared.sort_by(|a, b| type_name(a.0, &a.1).cmp(type_name(b.0, &b.1)));
    for (family, name) in &prepared {
        let exposed = name.exposed_names();
        if exposed.iter().any(|n| taken.contains(n)) {
            continue;
        }
        if write_family(&mut out, family, name, &mut labels) {
            taken.extend(exposed);
        }
    }
    out
}

/// The name on the `# TYPE` line: the sample name of a monotonic sum, the family otherwise.
fn type_name<'a>(family: &Family, name: &'a TranslatedName) -> &'a str {
    if family.descriptor().kind().is_monotonic() {
        name.sample()
    } else {
        name.family()
    }
}

/// The `target_info` gauge: `# HELP` and `# TYPE ... gauge`, then the shared sample.
fn write_target_info<'a>(out: &mut String, resource: &'a Resource, labels: &mut LabelNames<'a>) {
    out.push_str("# HELP target_info Target metadata\n# TYPE target_info gauge\n");
    push_target_info(out, resource, labels);
}

/// Writes one family; false (and nothing written) when it has no valid point.
fn write_family<'a>(
    out: &mut String,
    family: &'a Family,
    name: &TranslatedName,
    labels: &mut LabelNames<'a>,
) -> bool {
    let descriptor = family.descriptor();
    let shape = Shape::of(descriptor.kind());
    let metric = type_name(family, name);
    let mut body = String::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for point in family.points() {
        // The escaped label body of the point, rendered once for all of its samples.
        let mut series = String::new();
        push_label_body(&mut series, &labels.labels(point.attributes()));
        if seen.contains(&series) {
            continue;
        }
        let written = match (shape, point) {
            (Shape::Counter | Shape::UpDownSum, Point::Sum(p)) => {
                write_sample(&mut body, metric, &series, p.value());
                true
            }
            (Shape::Gauge, Point::Gauge(p)) => {
                write_sample(&mut body, metric, &series, p.value());
                true
            }
            (Shape::Histogram, Point::Histogram(p)) => {
                write_histogram(&mut body, metric, &series, p);
                true
            }
            _ => false,
        };
        if written {
            seen.insert(series);
        }
    }
    if body.is_empty() {
        return false;
    }
    if !descriptor.description().is_empty() {
        out.push_str("# HELP ");
        out.push_str(metric);
        out.push(' ');
        push_escaped(out, descriptor.description(), false);
        out.push('\n');
    }
    out.push_str("# TYPE ");
    out.push_str(metric);
    out.push(' ');
    out.push_str(shape.type_word());
    out.push('\n');
    out.push_str(&body);
    true
}

fn write_histogram(out: &mut String, metric: &str, series: &str, point: &HistogramPoint) {
    let mut cumulative = 0_u64;
    for (bound, count) in point.bounds().iter().zip(point.bucket_counts()) {
        cumulative = cumulative.saturating_add(*count);
        push_series(out, metric, "_bucket", series, Some(Le::Bound(*bound)));
        out.push(' ');
        push_count(out, cumulative);
        out.push('\n');
    }
    push_series(out, metric, "_bucket", series, Some(Le::Inf));
    out.push(' ');
    push_count(out, point.count());
    out.push('\n');
    push_series(out, metric, "_sum", series, None);
    out.push(' ');
    push_float(out, point.sum());
    out.push('\n');
    push_series(out, metric, "_count", series, None);
    out.push(' ');
    push_count(out, point.count());
    out.push('\n');
}

fn write_sample(out: &mut String, name: &str, series: &str, value: NumberValue) {
    push_series(out, name, "", series, None);
    out.push(' ');
    push_number(out, value);
    out.push('\n');
}
