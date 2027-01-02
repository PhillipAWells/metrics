//! Writers of the text 0.0.4 encoder.
//!
//! Everything here writes straight into the output `String` through `fmt::Write`: a series'
//! escaped label body is rendered once per point and reused for every sample of that point, and
//! translated label names are cached per encode call, so the encoders allocate no temporary
//! string per sample or bucket.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::names::translate_label;
use crate::{Attributes, InstrumentKind, NumberValue, Resource, Value};

/// Translated label names by attribute key, filled lazily during one encode call.
#[derive(Default)]
pub(crate) struct LabelNames<'a> {
    names: BTreeMap<&'a str, Option<String>>,
}

impl<'a> LabelNames<'a> {
    /// An empty cache.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Translated `(name, value)` pairs sorted by name; an attribute whose key does not translate,
    /// or whose translated name repeats an earlier one (in key order), is dropped.
    pub(crate) fn labels(&mut self, attributes: &'a Attributes) -> Vec<(&str, &'a Value)> {
        for (key, _) in attributes.iter() {
            let key = key.as_str();
            if !self.names.contains_key(key) {
                self.names.insert(key, translate_label(key).ok());
            }
        }
        let names = &self.names;
        let mut labels: Vec<(&str, &'a Value)> = attributes
            .iter()
            .filter_map(|(key, value)| Some((names.get(key.as_str())?.as_deref()?, value)))
            .collect();
        // Stable: equal names keep key order, so the first in key order survives the dedup.
        labels.sort_by(|a, b| a.0.cmp(b.0));
        labels.dedup_by(|later, earlier| later.0 == earlier.0);
        labels
    }
}

/// How the points of a family are written, by instrument kind.
///
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shape {
    /// A monotonic sum (`Counter`, `ObservableCounter`): type `counter`.
    Counter,
    /// A non-monotonic sum (`UpDownCounter`): type `gauge`.
    UpDownSum,
    /// A gauge (`Gauge`, `ObservableGauge`): type `gauge`.
    Gauge,
    /// A histogram: type `histogram`.
    Histogram,
}

impl Shape {
    /// The shape of an instrument kind.
    pub(crate) fn of(kind: InstrumentKind) -> Self {
        match kind {
            InstrumentKind::Counter | InstrumentKind::ObservableCounter => Self::Counter,
            InstrumentKind::UpDownCounter => Self::UpDownSum,
            InstrumentKind::Gauge | InstrumentKind::ObservableGauge => Self::Gauge,
            InstrumentKind::Histogram => Self::Histogram,
        }
    }

    /// The word on the `# TYPE` line.
    pub(crate) fn type_word(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::UpDownSum | Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// Writes the `target_info` sample (`target_info{<resource labels>} 1` and a newline); the caller
/// writes the format's `# TYPE` and `# HELP` lines before it.
pub(crate) fn push_target_info<'a>(
    out: &mut String,
    resource: &'a Resource,
    labels: &mut LabelNames<'a>,
) {
    let mut body = String::new();
    push_label_body(&mut body, &labels.labels(resource.attributes()));
    push_series(out, TARGET_INFO, "", &body, None);
    out.push_str(" 1\n");
}

/// Sample name of the resource info metric.
pub(crate) const TARGET_INFO: &str = "target_info";

/// The `le` label of a histogram bucket sample.
#[derive(Clone, Copy)]
pub(crate) enum Le {
    /// A finite upper bound.
    Bound(f64),
    /// The `+Inf` bucket.
    Inf,
}

/// Writes `a="1",b="2"` (no braces), values escaped.
pub(crate) fn push_label_body(out: &mut String, labels: &[(&str, &Value)]) {
    let mut first = true;
    for (name, value) in labels {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(name);
        out.push_str("=\"");
        push_value(out, value, true);
        out.push('"');
    }
}

/// Writes `<name><suffix>` and the label set `{<body>,le="..."}`; no braces when the body is empty
/// and there is no `le`.
pub(crate) fn push_series(out: &mut String, name: &str, suffix: &str, body: &str, le: Option<Le>) {
    out.push_str(name);
    out.push_str(suffix);
    if body.is_empty() && le.is_none() {
        return;
    }
    out.push('{');
    out.push_str(body);
    if let Some(le) = le {
        if !body.is_empty() {
            out.push(',');
        }
        out.push_str("le=\"");
        match le {
            Le::Bound(bound) => push_float(out, bound),
            Le::Inf => out.push_str("+Inf"),
        }
        out.push('"');
    }
    out.push('}');
}

/// Writes `text` escaping `\` and newline, and `"` too when `quote` is set.
pub(crate) fn push_escaped(out: &mut String, text: &str, quote: bool) {
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '"' if quote => out.push_str("\\\""),
            other => out.push(other),
        }
    }
}

/// Writes the text of an attribute value (a string list joined with `,`), label-escaped when
/// `escape` is set.
pub(crate) fn push_value(out: &mut String, value: &Value, escape: bool) {
    let text = |out: &mut String, s: &str| {
        if escape {
            push_escaped(out, s, true);
        } else {
            out.push_str(s);
        }
    };
    match value {
        Value::Str(s) => text(out, s),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Float(f) => push_float(out, *f),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Strs(items) => {
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                text(out, item);
            }
        }
    }
}

/// Writes a sample value.
pub(crate) fn push_number(out: &mut String, value: NumberValue) {
    match value {
        NumberValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        NumberValue::Float(f) => push_float(out, f),
    }
}

/// Writes an unsigned count.
pub(crate) fn push_count(out: &mut String, value: u64) {
    let _ = write!(out, "{value}");
}

/// Writes a float the way the exposition format reads it: `NaN`, `+Inf`, `-Inf`, plain decimal
/// for ordinary magnitudes (so `3.0` is `3`) and exponent form beyond `1e21` or below `1e-6`.
pub(crate) fn push_float(out: &mut String, value: f64) {
    if value.is_nan() {
        out.push_str("NaN");
        return;
    }
    if value.is_infinite() {
        out.push_str(if value > 0.0 { "+Inf" } else { "-Inf" });
        return;
    }
    let magnitude = value.abs();
    let _ = if magnitude != 0.0 && !(1e-6..1e21).contains(&magnitude) {
        write!(out, "{value:e}")
    } else {
        write!(out, "{value}")
    };
}

#[cfg(test)]
mod tests {
    use super::{
        LabelNames, Le, Shape, push_escaped, push_float, push_series, push_target_info, push_value,
    };
    use crate::{InstrumentKind, Resource, Value};

    #[test]
    fn shapes() {
        let cases = [
            (InstrumentKind::Counter, Shape::Counter, "counter"),
            (InstrumentKind::ObservableCounter, Shape::Counter, "counter"),
            (InstrumentKind::UpDownCounter, Shape::UpDownSum, "gauge"),
            (InstrumentKind::Gauge, Shape::Gauge, "gauge"),
            (InstrumentKind::ObservableGauge, Shape::Gauge, "gauge"),
            (InstrumentKind::Histogram, Shape::Histogram, "histogram"),
        ];
        for (kind, shape, word) in cases {
            assert_eq!(Shape::of(kind), shape);
            assert_eq!(shape.type_word(), word);
            assert_eq!(shape == Shape::Counter, kind.is_monotonic());
        }
    }

    #[test]
    fn target_info_sample() {
        let resource = Resource::builder("svc")
            .service_version("a\"b")
            .build()
            .unwrap();
        let mut labels = LabelNames::new();
        let mut out = String::new();
        push_target_info(&mut out, &resource, &mut labels);
        assert!(out.starts_with("target_info{"), "{out}");
        assert!(out.contains("service_version=\"a\\\"b\""), "{out}");
        assert!(out.contains("service_name=\"svc\""), "{out}");
        assert!(out.ends_with("} 1\n"), "{out}");
    }

    fn escaped(text: &str, quote: bool) -> String {
        let mut out = String::new();
        push_escaped(&mut out, text, quote);
        out
    }

    #[test]
    fn escaping() {
        let raw = "a\"}\nforged_metric 1\n\\";
        assert_eq!(escaped(raw, true), "a\\\"}\\nforged_metric 1\\n\\\\");
        assert_eq!(escaped(raw, false), "a\"}\\nforged_metric 1\\n\\\\");
        assert!(!escaped(raw, true).contains('\n'));
    }

    #[test]
    fn floats() {
        let cases = [
            (0.0, "0"),
            (-0.0, "-0"),
            (3.0, "3"),
            (-2.5, "-2.5"),
            (0.005, "0.005"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1e21, "1e21"),
            (1.5e300, "1.5e300"),
            (123_456_789.0, "123456789"),
            (f64::INFINITY, "+Inf"),
            (f64::NEG_INFINITY, "-Inf"),
            (f64::NAN, "NaN"),
        ];
        for (value, expected) in cases {
            let mut out = String::new();
            push_float(&mut out, value);
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn values() {
        let list = Value::Strs(vec!["a\"".to_owned(), "b".to_owned()]);
        let mut out = String::new();
        push_value(&mut out, &list, true);
        assert_eq!(out, "a\\\",b");
        out.clear();
        push_value(&mut out, &list, false);
        assert_eq!(out, "a\",b");
    }

    #[test]
    fn series() {
        let mut out = String::new();
        push_series(&mut out, "m", "_bucket", "", Some(Le::Inf));
        push_series(&mut out, " m", "", "a=\"1\"", Some(Le::Bound(0.5)));
        push_series(&mut out, " m", "_sum", "", None);
        assert_eq!(out, "m_bucket{le=\"+Inf\"} m{a=\"1\",le=\"0.5\"} m_sum");
    }
}
