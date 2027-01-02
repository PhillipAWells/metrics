//! UCUM unit codes and their English names: the words used in Prometheus name suffixes.

/// One row of the unit table.
pub(super) struct Unit {
    ucum: &'static str,
    /// The plural English word, such as `bytes`.
    pub(super) plural: &'static str,
    /// The singular English word used after `per`, such as `byte`.
    pub(super) singular: &'static str,
}

const fn row(ucum: &'static str, plural: &'static str, singular: &'static str) -> Unit {
    Unit {
        ucum,
        plural,
        singular,
    }
}

static UNITS: [Unit; 27] = [
    row("d", "days", "day"),
    row("h", "hours", "hour"),
    row("min", "minutes", "minute"),
    row("s", "seconds", "second"),
    row("ms", "milliseconds", "millisecond"),
    row("us", "microseconds", "microsecond"),
    row("ns", "nanoseconds", "nanosecond"),
    row("By", "bytes", "byte"),
    row("B", "bytes", "byte"),
    row("KiBy", "kibibytes", "kibibyte"),
    row("MiBy", "mebibytes", "mebibyte"),
    row("GiBy", "gibibytes", "gibibyte"),
    row("TiBy", "tebibytes", "tebibyte"),
    row("KBy", "kilobytes", "kilobyte"),
    row("MBy", "megabytes", "megabyte"),
    row("GBy", "gigabytes", "gigabyte"),
    row("TBy", "terabytes", "terabyte"),
    row("m", "meters", "meter"),
    row("V", "volts", "volt"),
    row("A", "amperes", "ampere"),
    row("J", "joules", "joule"),
    row("W", "watts", "watt"),
    row("g", "grams", "gram"),
    row("Cel", "celsius", "celsius"),
    row("Hz", "hertz", "hertz"),
    row("%", "percent", "percent"),
    row("bit", "bits", "bit"),
];

/// The row whose code equals `ucum` exactly. Case-sensitive and untrimmed; `1`, annotations such
/// as `{request}` and compound codes such as `By/s` are not in the table.
pub(super) fn lookup(ucum: &str) -> Option<&'static Unit> {
    UNITS.iter().find(|unit| unit.ucum == ucum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_matched_exactly() {
        for (index, unit) in UNITS.iter().enumerate() {
            assert!(UNITS.iter().skip(index + 1).all(|u| u.ucum != unit.ucum));
        }
        assert_eq!(lookup("By").map(|u| u.plural), Some("bytes"));
        assert_eq!(lookup("ms").map(|u| u.singular), Some("millisecond"));
        for unknown in ["S", " s", "1", "", "{request}", "By/s"] {
            assert!(lookup(unknown).is_none(), "{unknown:?}");
        }
    }
}
