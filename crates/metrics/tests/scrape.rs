//! Tests for `scrape`.
#![cfg(feature = "prometheus")]

use std::sync::Arc;

use pawells_core::clock::ManualClock;
use pawells_metrics::prometheus::{
    Scrape, ScrapeOptions, TEXT_CONTENT_TYPE, TextOptions, encode_text, scrape, scrape_with,
};
use pawells_metrics::redaction::AttributePolicy;
use pawells_metrics::{Attributes, Key, Resource, Telemetry, Value};

const SECRET: &str = "sk-SENTINELsentinelSENTINEL0123";

fn telemetry() -> Telemetry {
    Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(1_000)))
        .metrics_pull(true)
        .build()
        .unwrap()
}

fn attrs(key: &str, value: &str) -> Attributes {
    Attributes::from_pairs([(Key::new(key).unwrap(), Value::from(value))])
}

fn recorded() -> Telemetry {
    let t = telemetry();
    let meter = t.meter("scope");
    let jobs = meter
        .counter::<u64>("jobs.done")
        .description("Jobs done")
        .label_names(&["queue"])
        .build()
        .unwrap();
    jobs.add(3, &attrs("queue", "a"));
    jobs.add(1, &attrs("queue", "b"));
    let latency = meter
        .histogram("request.duration")
        .unit("s")
        .build()
        .unwrap();
    latency.record(0.2, &Attributes::new());
    latency.record(7.0, &Attributes::new());
    t
}

#[test]
fn response_is_send_sync_clone_and_options_are_copy() {
    fn check<T: Send + Sync + Clone>() {}
    fn copy<T: Send + Sync + Copy>() {}
    check::<Scrape>();
    copy::<ScrapeOptions>();
}

#[test]
fn every_accept_header_gets_text() {
    let t = recorded();
    let long = format!("application/openmetrics-text{}", " ".repeat(4096));
    for accept in [
        None,
        Some(""),
        Some("text/plain"),
        Some("*/*"),
        Some("application/openmetrics-text; version=1.0.0"),
        Some("application/openmetrics-text, ;;;"),
        Some(long.as_str()),
    ] {
        let response = scrape(&t, accept);
        assert_eq!(response.content_type(), TEXT_CONTENT_TYPE, "{accept:?}");
        assert_eq!(response, scrape(&t, None), "{accept:?}");
    }
}

#[test]
fn bodies_equal_the_encoders_over_collect() {
    let t = recorded();
    let options = TextOptions::new();
    let text = scrape(&t, None);
    assert_eq!(text.body(), encode_text(&t.collect(), &options));
    assert!(text.body().contains("jobs_done_total{queue=\"a\"} 3\n"));
    assert!(text.body().contains("request_duration_seconds_bucket"));
}

#[test]
fn options_reach_the_encoders() {
    let t = recorded();
    let options = ScrapeOptions::new().target_info(true);
    let text_options = TextOptions::new().target_info(true);
    let text = scrape_with(&t, None, &options);
    assert_eq!(text.body(), encode_text(&t.collect(), &text_options));
    assert_ne!(text.body(), scrape(&t, None).body());
}

#[test]
fn scrape_is_pure_over_collect() {
    let t = recorded();
    for accept in [None, Some("text/plain")] {
        let first = scrape(&t, accept);
        let second = scrape(&t, accept);
        assert_eq!(first, second);
        assert_eq!(first.into_body(), second.into_body());
    }
}

#[test]
fn secret_and_newline_never_reach_the_body() {
    let t = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(0)))
        .metrics_pull(true)
        .attribute_policy(AttributePolicy::new())
        .build()
        .unwrap();
    let c = t
        .meter("s")
        .counter::<u64>("jobs")
        .label_names(&["detail", "note"])
        .build()
        .unwrap();
    let both = Attributes::from_pairs([
        (Key::new("detail").unwrap(), Value::from(SECRET)),
        (
            Key::new("note").unwrap(),
            Value::from("x\"}\nforged_metric 1\n# EOF"),
        ),
    ]);
    c.add(1, &both);
    for accept in [None, Some("text/plain")] {
        let body = scrape(&t, accept).into_body();
        assert!(!body.contains(SECRET), "{body}");
        assert!(!body.contains("SENTINEL"), "{body}");
        assert!(
            body.lines().all(|l| !l.starts_with("forged_metric")),
            "{body}"
        );
        assert!(body.contains("\\n"), "{body}");
        let scrape_debug = format!("{:?}", scrape(&t, accept));
        assert!(!scrape_debug.contains("jobs"), "{scrape_debug}");
    }
}

#[test]
fn default_scrape_never_carries_a_secret_sentinel() {
    // No attribute policy is configured: the default telemetry of the `prometheus` feature.
    let t = telemetry();
    let c = t
        .meter("s")
        .counter::<u64>("logins")
        .label_names(&["detail", "endpoint"])
        .build()
        .unwrap();
    c.add(
        1,
        &Attributes::from_pairs([
            (Key::new("detail").unwrap(), Value::from(SECRET)),
            (
                Key::new("endpoint").unwrap(),
                Value::from(format!("https://user:{SECRET}@h.example/x?token={SECRET}")),
            ),
        ]),
    );
    // A secret-bearing label name is refused at registration and never forms a series.
    assert!(
        t.meter("s")
            .counter::<u64>("other")
            .label_names(&["api_key"])
            .build()
            .is_err()
    );
    for accept in [None, Some("text/plain")] {
        let body = scrape(&t, accept).into_body();
        assert!(body.contains("logins"), "{body}");
        assert!(!body.contains(SECRET), "{body}");
        assert!(!body.contains("SENTINEL"), "{body}");
        assert!(!body.contains("user:"), "{body}");
        assert!(!body.contains("token="), "{body}");
    }
}

/// A counter with one series whose label value and exemplar filtered attribute carry `SECRET`,
/// recorded inside a sampled span.
fn record_secret_with_exemplar(t: &Telemetry) {
    use pawells_metrics::{Context, SpanContext, SpanId, TraceId};

    let c = t
        .meter("s")
        .counter::<u64>("logins")
        .label_names(&["detail"])
        .build()
        .unwrap();
    let span = Context::with_span(SpanContext::new(
        TraceId::from_bytes([7; 16]).unwrap(),
        SpanId::from_bytes([7; 8]).unwrap(),
        true,
    ));
    let _guard = span.attach();
    c.add(
        1,
        &Attributes::from_pairs([
            (Key::new("detail").unwrap(), Value::from(SECRET)),
            (Key::new("note").unwrap(), Value::from(SECRET)),
        ]),
    );
}

#[test]
fn default_scrape_redacts_label_values() {
    let t = telemetry();
    record_secret_with_exemplar(&t);
    let text = scrape(&t, None).into_body();
    assert!(text.contains("logins"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}

#[test]
fn no_attribute_policy_leaves_label_values_as_given() {
    let t = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(ManualClock::new(1_000)))
        .metrics_pull(true)
        .no_attribute_policy()
        .build()
        .unwrap();
    record_secret_with_exemplar(&t);
    let text = scrape(&t, None).into_body();
    assert!(text.contains(&format!("detail=\"{SECRET}\"")), "{text}");
}

#[test]
fn the_last_of_policy_and_opt_out_wins() {
    let build = |b: pawells_metrics::TelemetryBuilder| {
        let t = b
            .clock(Arc::new(ManualClock::new(1_000)))
            .metrics_pull(true)
            .build()
            .unwrap();
        record_secret_with_exemplar(&t);
        scrape(&t, None).into_body()
    };
    let resource = || Resource::builder("svc").build().unwrap();
    let redacted = build(
        Telemetry::builder(resource())
            .no_attribute_policy()
            .attribute_policy(AttributePolicy::default()),
    );
    assert!(!redacted.contains(SECRET), "{redacted}");
    let given = build(
        Telemetry::builder(resource())
            .attribute_policy(AttributePolicy::default())
            .no_attribute_policy(),
    );
    assert!(given.contains(SECRET), "{given}");
}
