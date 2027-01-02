//! Tests for `TelemetryError`, `Key`, `Value`, `Attributes` and `AttributeLimits`.

use std::collections::BTreeMap;

use pawells_core::testing::{XorShift, assert_debug_no_sentinel, assert_error_no_sentinel};
use pawells_metrics::{AttributeLimits, Attributes, Key, TelemetryError, Value, ValueKind};

const SENTINEL: &str = "sk-live-SENTINEL-4242";

fn key(s: &str) -> Key {
    Key::new(s).unwrap()
}

fn assert_send_sync<T: Send + Sync + 'static>() {}

#[test]
fn types_are_send_and_sync() {
    assert_send_sync::<TelemetryError>();
    assert_send_sync::<Key>();
    assert_send_sync::<Value>();
    assert_send_sync::<Attributes>();
    assert_send_sync::<AttributeLimits>();
}

#[test]
fn every_error_is_value_free() {
    let all = [
        TelemetryError::InvalidName,
        TelemetryError::InvalidLabel,
        TelemetryError::InvalidBuckets,
        TelemetryError::ConflictingDescriptor,
        TelemetryError::LimitExceeded,
        TelemetryError::MissingClock,
        TelemetryError::NoExporter,
        TelemetryError::MissingIdGenerator,
        TelemetryError::SpanOptionsWithoutExporter,
        TelemetryError::InvalidEndpoint,
        TelemetryError::Config,
        TelemetryError::AlreadyInstalled,
    ];
    for err in &all {
        assert_error_no_sentinel(err, SENTINEL);
        assert!(!err.to_string().is_empty());
    }
    // An invalid key carrying a sentinel yields an error that does not echo it.
    let err = Key::new(format!("{SENTINEL}\n")).unwrap_err();
    assert_eq!(err, TelemetryError::InvalidLabel);
    assert_error_no_sentinel(&err, SENTINEL);
}

#[test]
fn key_validation() {
    assert!(Key::new("").is_err());
    assert!(Key::new("a\u{0}b").is_err());
    assert!(Key::new("a\u{7f}").is_err());
    assert!(Key::new("a".repeat(Key::MAX_LEN + 1)).is_err());
    assert!(Key::new("a".repeat(Key::MAX_LEN)).is_ok());
    assert!(Key::new("http.method").is_ok());
    assert_eq!(Key::try_from("x").unwrap().as_str(), "x");
    assert_eq!(
        Key::try_from(String::new()),
        Err(TelemetryError::InvalidLabel)
    );
}

#[test]
fn value_conversions() {
    assert_eq!(Value::from("a"), Value::Str("a".into()));
    assert_eq!(Value::from(String::from("a")), Value::Str("a".into()));
    assert_eq!(Value::from(true), Value::Bool(true));
    assert_eq!(Value::from(-3_i32), Value::Int(-3));
    assert_eq!(Value::from(3_u32), Value::Int(3));
    assert_eq!(Value::from(i64::MIN), Value::Int(i64::MIN));
    assert_eq!(Value::from(7_u64), Value::Int(7));
    assert_eq!(Value::from(u64::MAX), Value::Str(u64::MAX.to_string()));
    assert_eq!(Value::from(1.5_f64), Value::Float(1.5));
    assert_eq!(Value::from(1.5_f32), Value::Float(1.5));
    assert_eq!(Value::from(f64::NAN), Value::Str("NaN".into()));
    assert_eq!(Value::from(f64::INFINITY), Value::Str("+Inf".into()));
    assert_eq!(Value::from(f64::NEG_INFINITY), Value::Str("-Inf".into()));
    assert_eq!(
        Value::from(vec!["a", "b"]),
        Value::Strs(vec!["a".into(), "b".into()])
    );
    assert_eq!(Value::from(vec![String::from("a")]).kind(), ValueKind::Strs);
}

#[test]
fn attributes_sorted_unique_last_wins() {
    let attrs = Attributes::from_pairs([
        (key("b"), Value::from(1)),
        (key("a"), Value::from("x")),
        (key("b"), Value::from(2)),
    ]);
    let keys: Vec<&str> = attrs.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["a", "b"]);
    assert_eq!(attrs.get("b"), Some(&Value::Int(2)));
    assert_eq!(attrs.len(), 2);
    assert!(!attrs.is_empty());
    assert!(Attributes::new().is_empty());
}

#[test]
fn attributes_order_independent_equality() {
    let a = Attributes::from_pairs([(key("x"), Value::from(1)), (key("y"), Value::from(2))]);
    let b = Attributes::from_pairs([(key("y"), Value::from(2)), (key("x"), Value::from(1))]);
    assert_eq!(a, b);
    let mut map = BTreeMap::new();
    map.insert(a, 1);
    assert_eq!(map.get(&b), Some(&1));
}

#[test]
fn attributes_nan_float_is_stored_as_string() {
    let (attrs, _) = Attributes::normalize(
        [(key("f"), Value::Float(f64::NAN))],
        &AttributeLimits::default(),
    );
    assert_eq!(attrs.get("f"), Some(&Value::Str("NaN".into())));
}

#[test]
fn count_limit_drops_last_keys_and_reports() {
    let limits = AttributeLimits {
        max_attributes: 2,
        ..AttributeLimits::default()
    };
    let pairs = ["d", "a", "c", "b"].map(|k| (key(k), Value::from(1)));
    let (attrs, report) = Attributes::normalize(pairs, &limits);
    let keys: Vec<&str> = attrs.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["a", "b"]);
    assert_eq!(report.attributes, 2);
    assert_eq!(report.total(), 2);
}

#[test]
fn key_length_limit_drops_and_reports() {
    let limits = AttributeLimits {
        max_key_len: 3,
        ..AttributeLimits::default()
    };
    let (attrs, report) = Attributes::normalize(
        [(key("abc"), Value::from(1)), (key("abcd"), Value::from(2))],
        &limits,
    );
    assert_eq!(attrs.len(), 1);
    assert_eq!(report.keys, 1);
}

#[test]
fn value_truncation_at_char_boundary_with_marker() {
    let limits = AttributeLimits {
        max_value_len: 8,
        ..AttributeLimits::default()
    };
    // Each "é" is two bytes; 5 bytes of room before the marker cuts mid-character.
    let (attrs, report) = Attributes::normalize([(key("k"), Value::from("éééééééé"))], &limits);
    let Some(Value::Str(text)) = attrs.get("k") else {
        panic!("expected a string");
    };
    assert_eq!(text, "éé...");
    assert!(text.len() <= 8);
    assert_eq!(report.values, 1);
    // A value that fits is untouched.
    let (attrs, report) = Attributes::normalize([(key("k"), Value::from("12345678"))], &limits);
    assert_eq!(attrs.get("k"), Some(&Value::Str("12345678".into())));
    assert_eq!(report.total(), 0);
}

#[test]
fn control_characters_become_escapes() {
    let (attrs, _) = Attributes::normalize(
        [(key("k"), Value::from("a\nb\tc\r\u{1b}d"))],
        &AttributeLimits::default(),
    );
    assert_eq!(
        attrs.get("k"),
        Some(&Value::Str("a\\nb\\tc\\r\\u{1b}d".into()))
    );
}

#[test]
fn array_limit_and_item_sanitising() {
    let limits = AttributeLimits {
        max_array_len: 2,
        max_value_len: 4,
        ..AttributeLimits::default()
    };
    let (attrs, report) = Attributes::normalize(
        [(key("k"), Value::from(vec!["a", "b", "c", "toolong"]))],
        &limits,
    );
    assert_eq!(
        attrs.get("k"),
        Some(&Value::Strs(vec!["a".into(), "b".into()]))
    );
    assert_eq!(report.array_items, 2);
}

#[test]
fn tiny_value_limit_has_no_marker() {
    let limits = AttributeLimits {
        max_value_len: 2,
        ..AttributeLimits::default()
    };
    let (attrs, _) = Attributes::normalize([(key("k"), Value::from("abcdef"))], &limits);
    assert_eq!(attrs.get("k"), Some(&Value::Str("ab".into())));
}

#[test]
fn debug_prints_keys_and_kinds_only() {
    let attrs = Attributes::from_pairs([
        (key("token"), Value::from(SENTINEL)),
        (key("n"), Value::from(4242)),
        (key("f"), Value::from(42.42)),
        (key("list"), Value::from(vec![SENTINEL])),
    ]);
    assert_debug_no_sentinel(&attrs, SENTINEL);
    assert_debug_no_sentinel(&attrs, "4242");
    assert_debug_no_sentinel(&Value::from(SENTINEL), SENTINEL);
    assert_debug_no_sentinel(&Value::from(vec![SENTINEL]), SENTINEL);
    let text = format!("{attrs:?}");
    assert!(text.contains("token") && text.contains("Str"));
}

fn random_text(rng: &mut XorShift) -> String {
    const POOL: [char; 10] = ['a', 'Z', '0', 'é', '€', '😀', '\n', '\u{0}', '\u{85}', ' '];
    let len = rng.below(40);
    (0..len)
        .map(|_| {
            POOL.get(rng.below(POOL.len() as u64) as usize)
                .copied()
                .unwrap_or('x')
        })
        .collect()
}

fn random_value(rng: &mut XorShift) -> Value {
    match rng.below(6) {
        0 => Value::Str(random_text(rng)),
        1 => Value::Int(rng.next_u64() as i64),
        2 => Value::Float(match rng.below(4) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            _ => rng.below(1000) as f64 / 7.0,
        }),
        3 => Value::Bool(rng.below(2) == 0),
        _ => Value::Strs((0..rng.below(8)).map(|_| random_text(rng)).collect()),
    }
}

#[test]
fn normalisation_is_idempotent_and_within_limits() {
    let mut rng = XorShift::new(0x00A7_7121);
    for _ in 0..2000 {
        let limits = AttributeLimits {
            max_attributes: rng.below(8) as usize,
            max_key_len: 1 + rng.below(12) as usize,
            max_value_len: rng.below(20) as usize,
            max_array_len: rng.below(5) as usize,
        };
        let pairs: Vec<(Key, Value)> = (0..rng.below(12))
            .filter_map(|_| {
                let k: String = (0..1 + rng.below(14))
                    .map(|_| char::from(b'a' + rng.below(4) as u8))
                    .collect();
                Some((Key::new(k).ok()?, random_value(&mut rng)))
            })
            .collect();

        let (once, _) = Attributes::normalize(pairs, &limits);
        let (twice, report) = once.limited(&limits);
        assert_eq!(once, twice, "not idempotent for {limits:?}");
        assert_eq!(report.total(), 0, "second pass changed something");

        assert!(once.len() <= limits.max_attributes);
        let mut previous: Option<&Key> = None;
        for (k, v) in &once {
            assert!(k.as_str().len() <= limits.max_key_len);
            if let Some(p) = previous {
                assert!(p < k, "keys must be strictly ascending");
            }
            previous = Some(k);
            let check = |s: &String| {
                assert!(s.len() <= limits.max_value_len);
                assert!(!s.chars().any(char::is_control));
            };
            match v {
                Value::Str(s) => check(s),
                Value::Strs(items) => {
                    assert!(items.len() <= limits.max_array_len);
                    items.iter().for_each(check);
                }
                Value::Float(f) => assert!(f.is_finite()),
                Value::Int(_) | Value::Bool(_) => {}
            }
        }
    }
}
