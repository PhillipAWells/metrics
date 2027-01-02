//! Tests for attribute and text redaction.
#![cfg(feature = "redaction")]

use pawells_core::testing::{
    XorShift, assert_debug_no_sentinel, assert_error_no_sentinel, assert_no_sentinel,
};
use pawells_metrics::redaction::{
    AttributePolicy, RedactionStats, is_label_name_allowed, redact_text,
};
use pawells_metrics::{AttributeLimits, Attributes, Key, TelemetryError, Value};

/// Matches the built-in OpenAI key pattern.
const SENTINEL: &str = "sk-abcdefghijklmnopqrstuvwx";

fn key(s: &str) -> Key {
    Key::new(s).unwrap()
}

fn attrs<const N: usize>(pairs: [(&str, Value); N]) -> Attributes {
    Attributes::from_pairs(pairs.into_iter().map(|(k, v)| (key(k), v)))
}

fn all_text(attrs: &Attributes) -> String {
    let mut out = String::new();
    for (k, v) in attrs {
        out.push_str(k.as_str());
        match v {
            Value::Str(s) => out.push_str(s),
            Value::Strs(items) => items.iter().for_each(|s| out.push_str(s)),
            _ => {}
        }
    }
    out
}

fn assert_send_sync<T: Send + Sync + 'static>() {}

#[test]
fn types_are_send_and_sync() {
    assert_send_sync::<AttributePolicy>();
    assert_send_sync::<RedactionStats>();
}

#[test]
fn denied_key_keeps_name_and_hides_value() {
    let input = attrs([
        ("password", Value::from("hunter2")),
        ("count", Value::from(3)),
        ("api_key", Value::from(7)),
    ]);
    let (out, stats) = AttributePolicy::default().apply(&input);
    assert_eq!(out.get("password"), Some(&Value::from("[REDACTED]")));
    assert_eq!(out.get("api_key"), Some(&Value::from("[REDACTED]")));
    assert_eq!(out.get("count"), Some(&Value::Int(3)));
    assert_eq!(stats.keys_denied, 2);
}

#[test]
fn custom_deny_predicate_replaces_the_catalog() {
    let policy = AttributePolicy::new().with_deny_keys(|k| k == "internal");
    let input = attrs([
        ("internal", Value::from("x")),
        ("password", Value::from("visible")),
    ]);
    let (out, _) = policy.apply(&input);
    assert_eq!(out.get("internal"), Some(&Value::from("[REDACTED]")));
    assert_eq!(out.get("password"), Some(&Value::from("visible")));
}

#[test]
fn strict_allow_list_drops_other_keys() {
    let policy = AttributePolicy::new().with_allow_keys(["method", "password"]);
    let input = attrs([
        ("method", Value::from("GET")),
        ("path", Value::from("/x")),
        ("password", Value::from("p")),
    ]);
    let (out, stats) = policy.apply(&input);
    assert_eq!(out.len(), 2);
    assert_eq!(out.get("method"), Some(&Value::from("GET")));
    assert_eq!(out.get("password"), Some(&Value::from("[REDACTED]")));
    assert_eq!(stats.keys_dropped, 1);
}

#[test]
fn secrets_in_values_are_scanned() {
    let input = attrs([
        ("note", Value::from(format!("leak {SENTINEL} end"))),
        (
            "notes",
            Value::from(vec!["fine".to_owned(), SENTINEL.to_owned()]),
        ),
    ]);
    let (out, stats) = AttributePolicy::default().apply(&input);
    assert_no_sentinel(&all_text(&out), SENTINEL);
    assert_eq!(
        out.get("note"),
        Some(&Value::from("leak [REDACTED_OPENAI_KEY] end"))
    );
    assert_eq!(stats.values_redacted, 2);
}

#[test]
fn key_carrying_a_secret_is_dropped() {
    let input = attrs([(SENTINEL, Value::from(1)), ("ok", Value::from(1))]);
    let (out, stats) = AttributePolicy::default().apply(&input);
    assert_eq!(out.len(), 1);
    assert_eq!(stats.keys_dropped, 1);
    assert_no_sentinel(&all_text(&out), SENTINEL);
}

#[test]
fn url_attributes_lose_user_info_query_and_fragment() {
    let rows = [
        (
            "url.full",
            "https://user:hunter2@h.example/a?t=1#f",
            "https://h.example/a",
        ),
        ("http.url", "http://h.example/p?x=1", "http://h.example/p"),
        ("url.path", "/a/b?token=1", "/a/b"),
        ("http.target", "/a#frag", "/a"),
        ("url.query", "a=1&b=2", "[REDACTED]"),
        ("url.full", "https://u:p?ss@h/x", "https://h/x"),
        ("url.full", "https://u:p#x@h/", "https://h/"),
        ("url.full", "//u:p@h", "//h"),
        ("url.full", "user:pw@host/x", "host/x"),
        ("url.full", "https://u:pa/ss@host/x", "[REDACTED]"),
    ];
    for (name, input, want) in rows {
        let (out, _) = AttributePolicy::default().apply(&attrs([(name, Value::from(input))]));
        assert_eq!(out.get(name), Some(&Value::from(want)), "{input}");
        let (again, _) = AttributePolicy::default().apply(&out);
        assert_eq!(
            again.get(name),
            Some(&Value::from(want)),
            "idempotent {input}"
        );
    }
    // Under any other key a `scheme://` URL with a query loses it as well.
    let (out, _) = AttributePolicy::default()
        .apply(&attrs([("other", Value::from("https://h.example/a?t=1"))]));
    assert_eq!(out.get("other"), Some(&Value::from("https://h.example/a")));
}

#[test]
fn limits_apply_after_redaction() {
    let policy = AttributePolicy::new().with_limits(AttributeLimits {
        max_attributes: 1,
        ..AttributeLimits::default()
    });
    let input = attrs([("a", Value::from(1)), ("b", Value::from(2))]);
    let (out, stats) = policy.apply(&input);
    assert_eq!(out.len(), 1);
    assert_eq!(stats.limits.attributes, 1);
    assert_eq!(stats.total(), 1);
}

#[test]
fn text_redaction_and_fail_closed_marker() {
    assert_eq!(redact_text("plain"), "plain");
    assert_no_sentinel(&redact_text(&format!("err: {SENTINEL}")), SENTINEL);
    let big = "a".repeat(pawells_core::secrets::MAX_SCAN_INPUT_LENGTH + 1);
    assert_eq!(redact_text(&big), "[REDACTED: oversized input]");
}

#[test]
fn label_names_are_screened() {
    for ok in ["method", "status", "route", "monkey", "le"] {
        assert!(is_label_name_allowed(ok), "{ok}");
    }
    for bad in [
        "password",
        "api_key",
        "authToken",
        "client_secret",
        "sessionId",
    ] {
        assert!(!is_label_name_allowed(bad), "{bad}");
    }
}

#[test]
fn sentinel_never_reaches_output_or_debug() {
    let input = attrs([
        ("note", Value::from(SENTINEL)),
        ("url.full", Value::from(format!("https://u:{SENTINEL}@h/x"))),
        ("password", Value::from(SENTINEL)),
        (SENTINEL, Value::from("v")),
    ]);
    let policy = AttributePolicy::new().with_allow_keys([SENTINEL, "note", "url.full", "password"]);
    let (out, stats) = policy.apply(&input);
    assert_no_sentinel(&all_text(&out), SENTINEL);
    assert_debug_no_sentinel(&out, SENTINEL);
    assert_debug_no_sentinel(&stats, SENTINEL);
    assert_debug_no_sentinel(&policy, SENTINEL);
    // The error a caller maps a rejected label to is value-free.
    assert_error_no_sentinel(&TelemetryError::InvalidLabel, SENTINEL);
}

#[test]
fn redacting_twice_equals_redacting_once() {
    const KEYS: [&str; 10] = [
        "user",
        "password",
        "url.full",
        "http.target",
        "url.query",
        "api_key",
        "note",
        "k",
        "n.a",
        "token",
    ];
    const FRAGMENTS: [&str; 12] = [
        SENTINEL,
        "password=hunter2",
        "https://u:p@h.example/x?y=1#z",
        "[REDACTED]",
        "[REDACTED_OPENAI_KEY]",
        "sk-",
        " ",
        "a",
        "\n",
        "é",
        "/p/q",
        "Bearer abcdefghijklmnopqrstuvwxyz012345",
    ];
    let mut rng = XorShift::new(0x5EED_0006);
    let policies = [
        AttributePolicy::default(),
        AttributePolicy::new().with_allow_keys(["user", "url.full", "note", "k"]),
        AttributePolicy::new().with_limits(AttributeLimits {
            max_attributes: 4,
            max_key_len: 8,
            max_value_len: 24,
            max_array_len: 2,
        }),
    ];
    for _ in 0..400 {
        let mut pairs = Vec::new();
        for _ in 0..rng.below(8) {
            let name = KEYS[rng.below(KEYS.len() as u64) as usize];
            let mut text = String::new();
            for _ in 0..=rng.below(4) {
                text.push_str(FRAGMENTS[rng.below(FRAGMENTS.len() as u64) as usize]);
            }
            let value = if rng.next_bool() {
                Value::Str(text)
            } else {
                Value::Strs(vec![text.clone(), text])
            };
            pairs.push((key(name), value));
        }
        let input = Attributes::from_pairs(pairs);
        for policy in &policies {
            let (once, _) = policy.apply(&input);
            let (twice, stats) = policy.apply(&once);
            assert_eq!(once, twice);
            assert_eq!(stats.keys_dropped, 0);
            assert_eq!(stats.limits.total(), 0);
        }
    }
}

#[test]
fn url_credentials_are_stripped_under_any_key() {
    let input = attrs([
        (
            "db.target",
            Value::from("postgres://admin:hunter2@db.internal:5432/app"),
        ),
        (
            "callback",
            Value::from("https://hooks.example.com/notify?sig=abc123#frag"),
        ),
        (
            "endpoints",
            Value::Strs(vec![
                "https://u:p@a.example/x".to_owned(),
                "https://b.example/y".to_owned(),
            ]),
        ),
        ("plain.url", Value::from("https://c.example/z")),
        ("route", Value::from("/a/b@v2")),
    ]);
    let (out, stats) = AttributePolicy::new().apply(&input);
    assert_eq!(
        out.get("db.target"),
        Some(&Value::from("postgres://db.internal:5432/app"))
    );
    assert_eq!(
        out.get("callback"),
        Some(&Value::from("https://hooks.example.com/notify"))
    );
    assert_eq!(
        out.get("endpoints"),
        Some(&Value::Strs(vec![
            "https://a.example/x".to_owned(),
            "https://b.example/y".to_owned(),
        ]))
    );
    // A URL without credentials, query or fragment and a non-URL `@` are kept.
    assert_eq!(
        out.get("plain.url"),
        Some(&Value::from("https://c.example/z"))
    );
    assert_eq!(out.get("route"), Some(&Value::from("/a/b@v2")));
    assert_eq!(stats.values_redacted, 3);
    assert!(!all_text(&out).contains("hunter2"));
    // Idempotent.
    assert_eq!(AttributePolicy::new().apply(&out).0, out);
}
