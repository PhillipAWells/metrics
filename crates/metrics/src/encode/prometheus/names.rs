//! Prometheus name translation and collision detection.

use crate::{Descriptor, InstrumentKind, MAX_LABEL_NAME_LENGTH, MAX_NAME_LENGTH, TelemetryError};

/// Suffix the text 0.0.4 format adds to the sample name of a monotonic sum.
const TOTAL_SUFFIX: &str = "_total";

/// The Prometheus names an instrument is exposed under.
///
/// Built by [`translate_name`]. The `family` is the Metric family name (and the `# HELP` /
/// `# TYPE` name of text 0.0.4); it never ends in `_total` for a monotonic sum. The `sample` is
/// the text 0.0.4 sample name: the family plus `_total` for a monotonic sum, the family itself
/// otherwise. A histogram additionally exposes `_bucket`, `_sum` and `_count` series under the
/// family.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Descriptor, InstrumentKind};
/// use pawells_metrics::prometheus::translate_name;
///
/// let d = Descriptor::builder("http.server.requests", InstrumentKind::Counter).build()?;
/// let n = translate_name(&d)?;
/// assert_eq!(n.family(), "http_server_requests");
/// assert_eq!(n.sample(), "http_server_requests_total");
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TranslatedName {
    family: String,
    sample: String,
    histogram: bool,
}

impl TranslatedName {
    /// Metric family name, without `_total`.
    #[must_use]
    pub fn family(&self) -> &str {
        &self.family
    }

    /// Text 0.0.4 sample name (`_total` appended for a monotonic sum).
    #[must_use]
    pub fn sample(&self) -> &str {
        &self.sample
    }

    /// Every metric name this instrument exposes, sorted and unique: the family, the sample and,
    /// for a histogram, the `_bucket`, `_count` and `_sum` series.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{Descriptor, InstrumentKind};
    /// use pawells_metrics::prometheus::translate_name;
    ///
    /// let d = Descriptor::builder("rpc.latency", InstrumentKind::Histogram).unit("s").build()?;
    /// let n = translate_name(&d)?;
    /// assert_eq!(
    ///     n.exposed_names(),
    ///     [
    ///         "rpc_latency_seconds",
    ///         "rpc_latency_seconds_bucket",
    ///         "rpc_latency_seconds_count",
    ///         "rpc_latency_seconds_sum",
    ///     ]
    /// );
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    #[must_use]
    pub fn exposed_names(&self) -> Vec<String> {
        let mut names = vec![self.family.clone(), self.sample.clone()];
        if self.histogram {
            for suffix in ["_bucket", "_count", "_sum"] {
                names.push(format!("{}{suffix}", self.family));
            }
        }
        names.sort();
        names.dedup();
        names
    }

    /// True iff the two instruments expose at least one metric name in common.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{Descriptor, InstrumentKind};
    /// use pawells_metrics::prometheus::translate_name;
    ///
    /// let a = translate_name(&Descriptor::builder("a.b", InstrumentKind::Counter).build()?)?;
    /// let b = translate_name(&Descriptor::builder("a_b", InstrumentKind::Counter).build()?)?;
    /// let c = translate_name(&Descriptor::builder("a.c", InstrumentKind::Counter).build()?)?;
    /// assert!(a.collides_with(&b));
    /// assert!(!a.collides_with(&c));
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    #[must_use]
    pub fn collides_with(&self, other: &TranslatedName) -> bool {
        let theirs = other.exposed_names();
        self.exposed_names()
            .iter()
            .any(|name| theirs.binary_search(name).is_ok())
    }
}

/// Translates an OpenTelemetry style descriptor to its Prometheus names.
///
/// Rules, applied in order:
///
/// 1. Characters outside `[a-zA-Z0-9_:]` become `_` (so dots become underscores) and a leading
///    digit gets a `_` prefix.
/// 2. For a monotonic sum a trailing `_total` is removed from the family and re-added to the
///    sample name.
/// 3. The UCUM unit becomes a suffix: `s` is `_seconds`, `By` is `_bytes`, `a/b` is `_a_per_b`
///    (the part after `/` is singular), `{annotation}` parts are dropped and `1` is dropped, except
///    on a gauge where it is `_ratio`. Units without a known word are sanitised and appended.
/// 4. A suffix the name already ends with is not added twice.
///
/// # Errors
///
/// [`TelemetryError::InvalidName`] when the translated sample name is longer than
/// [`MAX_NAME_LENGTH`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Descriptor, InstrumentKind};
/// use pawells_metrics::prometheus::translate_name;
///
/// let d = Descriptor::builder("http.server.request.duration", InstrumentKind::Histogram)
///     .unit("s")
///     .build()?;
/// assert_eq!(translate_name(&d)?.family(), "http_server_request_duration_seconds");
///
/// let g = Descriptor::builder("cache.hit", InstrumentKind::Gauge).unit("1").build()?;
/// assert_eq!(translate_name(&g)?.sample(), "cache_hit_ratio");
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
pub fn translate_name(descriptor: &Descriptor) -> Result<TranslatedName, TelemetryError> {
    let kind = descriptor.kind();
    let monotonic = kind.is_monotonic();
    let mut family = sanitize(descriptor.name());
    if monotonic && let Some(stripped) = family.strip_suffix(TOTAL_SUFFIX) {
        let stripped = stripped.to_owned();
        if !stripped.is_empty() {
            family = stripped;
        }
    }
    let suffix = unit_suffix(descriptor.unit(), kind);
    if !suffix.is_empty() && family != suffix && !family.ends_with(&format!("_{suffix}")) {
        family.push('_');
        family.push_str(&suffix);
    }
    let sample = if monotonic {
        format!("{family}{TOTAL_SUFFIX}")
    } else {
        family.clone()
    };
    if sample.len() > MAX_NAME_LENGTH {
        return Err(TelemetryError::InvalidName);
    }
    Ok(TranslatedName {
        family,
        sample,
        histogram: kind.is_histogram(),
    })
}

/// Translates a label name or attribute key to a Prometheus label name.
///
/// Characters outside `[a-zA-Z0-9_]` (dots, dashes and colons included) become `_` and a leading
/// digit gets a `_` prefix.
///
/// # Errors
///
/// [`TelemetryError::InvalidLabel`] when the input is empty, the result is longer than
/// [`MAX_LABEL_NAME_LENGTH`], is the reserved `le`, or begins with `__`.
///
/// # Examples
///
/// ```
/// use pawells_metrics::prometheus::translate_label;
///
/// assert_eq!(translate_label("http.request.method")?, "http_request_method");
/// assert_eq!(translate_label("9lives")?, "_9lives");
/// assert!(translate_label("le").is_err());
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
pub fn translate_label(name: &str) -> Result<String, TelemetryError> {
    if name.is_empty() {
        return Err(TelemetryError::InvalidLabel);
    }
    let translated: String = sanitize(name)
        .chars()
        .map(|c| if c == ':' { '_' } else { c })
        .collect();
    let translated = if translated.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{translated}")
    } else {
        translated
    };
    if translated.len() > MAX_LABEL_NAME_LENGTH
        || translated == "le"
        || translated.starts_with("__")
    {
        return Err(TelemetryError::InvalidLabel);
    }
    Ok(translated)
}

/// Reports whether two descriptors expose a metric name in common once translated.
///
/// The registry calls this when feature `prometheus` is on and rejects the newer instrument with
/// [`TelemetryError::ConflictingDescriptor`]. Two descriptors of the same name collide.
///
/// # Errors
///
/// The error of [`translate_name`] for either descriptor.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Descriptor, InstrumentKind};
/// use pawells_metrics::prometheus::names_collide;
///
/// let a = Descriptor::builder("jobs.done", InstrumentKind::Counter).build()?;
/// let b = Descriptor::builder("jobs_done_total", InstrumentKind::Gauge).build()?;
/// assert!(names_collide(&a, &b)?);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
pub fn names_collide(a: &Descriptor, b: &Descriptor) -> Result<bool, TelemetryError> {
    Ok(translate_name(a)?.collides_with(&translate_name(b)?))
}

/// Replaces characters outside `[a-zA-Z0-9_:]` with `_` and prefixes a leading digit.
fn sanitize(input: &str) -> String {
    let mut out: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == ':' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Removes `{annotation}` parts; an unclosed `{` drops the rest.
fn strip_annotations(unit: &str) -> String {
    let mut out = String::with_capacity(unit.len());
    let mut depth = 0usize;
    for c in unit.chars() {
        match c {
            '{' => depth = depth.saturating_add(1),
            '}' if depth > 0 => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Word for one side of a unit; `plural` selects the numerator form.
fn unit_word(unit: &str, plural: bool) -> String {
    let unit = unit.trim();
    if unit == "1" {
        return String::new();
    }
    if let Some(known) = super::units::lookup(unit) {
        return (if plural { known.plural } else { known.singular }).to_owned();
    }
    sanitize(unit).trim_matches('_').to_owned()
}

/// Unit suffix words joined by `_`, without a leading underscore; empty when none applies.
fn unit_suffix(unit: &str, kind: InstrumentKind) -> String {
    let stripped = strip_annotations(unit);
    let (numerator, denominator) = match stripped.split_once('/') {
        Some((left, right)) => (left, Some(right)),
        None => (stripped.as_str(), None),
    };
    let mut numerator_word = unit_word(numerator, true);
    if denominator.is_none()
        && numerator.trim() == "1"
        && matches!(
            kind,
            InstrumentKind::Gauge | InstrumentKind::ObservableGauge
        )
    {
        numerator_word = "ratio".to_owned();
    }
    let denominator_word = denominator.map(|d| unit_word(d, false)).unwrap_or_default();
    let mut parts: Vec<&str> = Vec::new();
    if !numerator_word.is_empty() {
        parts.push(&numerator_word);
    }
    if !denominator_word.is_empty() {
        parts.push("per");
        parts.push(&denominator_word);
    }
    parts.join("_")
}
