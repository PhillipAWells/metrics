//! Tests for Prometheus name translation and collision detection.
#![cfg(feature = "prometheus")]

use pawells_metrics::prometheus::{TranslatedName, names_collide, translate_label, translate_name};
use pawells_metrics::{Descriptor, InstrumentKind, TelemetryError};

use InstrumentKind::{
    Counter, Gauge, Histogram, ObservableCounter, ObservableGauge, UpDownCounter,
};

fn desc(name: &str, unit: &str, kind: InstrumentKind) -> Descriptor {
    Descriptor::builder(name, kind).unit(unit).build().unwrap()
}

fn translate(name: &str, unit: &str, kind: InstrumentKind) -> TranslatedName {
    translate_name(&desc(name, unit, kind)).unwrap()
}

/// name, unit, kind, expected family, expected sample.
const ROWS: &[(&str, &str, InstrumentKind, &str, &str)] = &[
    (
        "http.server.requests",
        "",
        Counter,
        "http_server_requests",
        "http_server_requests_total",
    ),
    (
        "http.server.requests",
        "1",
        Counter,
        "http_server_requests",
        "http_server_requests_total",
    ),
    (
        "http.server.requests",
        "{request}",
        Counter,
        "http_server_requests",
        "http_server_requests_total",
    ),
    (
        "http.server.requests_total",
        "",
        Counter,
        "http_server_requests",
        "http_server_requests_total",
    ),
    (
        "http.server.duration",
        "s",
        Histogram,
        "http_server_duration_seconds",
        "http_server_duration_seconds",
    ),
    (
        "http.server.duration_seconds",
        "s",
        Histogram,
        "http_server_duration_seconds",
        "http_server_duration_seconds",
    ),
    (
        "http.server.duration",
        "ms",
        Histogram,
        "http_server_duration_milliseconds",
        "http_server_duration_milliseconds",
    ),
    (
        "db.latency",
        "us",
        Histogram,
        "db_latency_microseconds",
        "db_latency_microseconds",
    ),
    (
        "db.latency",
        "ns",
        Histogram,
        "db_latency_nanoseconds",
        "db_latency_nanoseconds",
    ),
    (
        "uptime",
        "s",
        Counter,
        "uptime_seconds",
        "uptime_seconds_total",
    ),
    (
        "uptime_total",
        "s",
        Counter,
        "uptime_seconds",
        "uptime_seconds_total",
    ),
    (
        "uptime_seconds_total",
        "s",
        Counter,
        "uptime_seconds",
        "uptime_seconds_total",
    ),
    (
        "cpu.time",
        "s",
        ObservableCounter,
        "cpu_time_seconds",
        "cpu_time_seconds_total",
    ),
    (
        "process.age",
        "min",
        Gauge,
        "process_age_minutes",
        "process_age_minutes",
    ),
    ("job.age", "h", Gauge, "job_age_hours", "job_age_hours"),
    ("cert.ttl", "d", Gauge, "cert_ttl_days", "cert_ttl_days"),
    (
        "net.sent",
        "By",
        Counter,
        "net_sent_bytes",
        "net_sent_bytes_total",
    ),
    (
        "net.sent_bytes",
        "By",
        Counter,
        "net_sent_bytes",
        "net_sent_bytes_total",
    ),
    (
        "mem.used",
        "By",
        UpDownCounter,
        "mem_used_bytes",
        "mem_used_bytes",
    ),
    (
        "mem.limit",
        "MiBy",
        Gauge,
        "mem_limit_mebibytes",
        "mem_limit_mebibytes",
    ),
    (
        "disk.size",
        "GBy",
        ObservableGauge,
        "disk_size_gigabytes",
        "disk_size_gigabytes",
    ),
    (
        "cache.hit",
        "1",
        Gauge,
        "cache_hit_ratio",
        "cache_hit_ratio",
    ),
    (
        "cache.hit_ratio",
        "1",
        Gauge,
        "cache_hit_ratio",
        "cache_hit_ratio",
    ),
    (
        "cache.hit",
        "1",
        ObservableGauge,
        "cache_hit_ratio",
        "cache_hit_ratio",
    ),
    (
        "queue.depth",
        "1",
        UpDownCounter,
        "queue_depth",
        "queue_depth",
    ),
    ("queue.wait", "1", Histogram, "queue_wait", "queue_wait"),
    ("queue.items", "{item}", Gauge, "queue_items", "queue_items"),
    (
        "cpu.util",
        "%",
        Gauge,
        "cpu_util_percent",
        "cpu_util_percent",
    ),
    (
        "room.temp",
        "Cel",
        Gauge,
        "room_temp_celsius",
        "room_temp_celsius",
    ),
    (
        "clock.freq",
        "Hz",
        Gauge,
        "clock_freq_hertz",
        "clock_freq_hertz",
    ),
    (
        "net.rate",
        "By/s",
        Gauge,
        "net_rate_bytes_per_second",
        "net_rate_bytes_per_second",
    ),
    (
        "net.rate",
        "By/s",
        Counter,
        "net_rate_bytes_per_second",
        "net_rate_bytes_per_second_total",
    ),
    (
        "speed",
        "m/s",
        Gauge,
        "speed_meters_per_second",
        "speed_meters_per_second",
    ),
    (
        "rate",
        "{request}/s",
        Gauge,
        "rate_per_second",
        "rate_per_second",
    ),
    ("rate", "1/s", Gauge, "rate_per_second", "rate_per_second"),
    (
        "size",
        "By/{request}",
        Histogram,
        "size_bytes",
        "size_bytes",
    ),
    ("power", "W", Gauge, "power_watts", "power_watts"),
    ("volt", "V", Gauge, "volt_volts", "volt_volts"),
    ("weird", "furlong", Gauge, "weird_furlong", "weird_furlong"),
    ("weird", "a.b", Gauge, "weird_a_b", "weird_a_b"),
    ("a-b.c:d", "", Gauge, "a_b_c:d", "a_b_c:d"),
    ("a.b.c.d.e", "", Counter, "a_b_c_d_e", "a_b_c_d_e_total"),
    ("total", "", Counter, "total", "total_total"),
    ("x_total", "", Gauge, "x_total", "x_total"),
];

fn render_rows() -> String {
    let mut out = String::from("name|unit|kind|family|sample\n");
    for (name, unit, kind, family, sample) in ROWS {
        let n = translate(name, unit, *kind);
        assert_eq!(
            (n.family(), n.sample()),
            (*family, *sample),
            "{name} {unit} {kind:?}"
        );
        out.push_str(&format!(
            "{name}|{unit}|{kind:?}|{}|{}\n",
            n.family(),
            n.sample()
        ));
    }
    out
}

#[test]
fn name_table_matches_golden() {
    assert!(ROWS.len() >= 30);
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/prometheus_names.txt"
    );
    pawells_core_native::testing::golden::assert_str(path, &render_rows());
}

#[test]
fn units_come_from_the_math_table() {
    assert_eq!(
        translate("net.rate", "By/s", Gauge).family(),
        "net_rate_bytes_per_second"
    );
    assert_eq!(
        translate("cache.hit", "1", Gauge).family(),
        "cache_hit_ratio"
    );
    let counter = translate("jobs", "1", Counter);
    assert_eq!((counter.family(), counter.sample()), ("jobs", "jobs_total"));
    assert_eq!(translate("jobs", "{request}", Counter).family(), "jobs");
    assert_eq!(translate("w", "furlong", Gauge).family(), "w_furlong");
}

#[test]
fn too_long_translation_is_rejected() {
    let name = "a".repeat(250);
    let d = Descriptor::builder(name, Counter)
        .unit("By/s")
        .build()
        .unwrap();
    assert_eq!(translate_name(&d), Err(TelemetryError::InvalidName));
}

#[test]
fn translation_is_deterministic() {
    let d = desc("a.b", "s", Histogram);
    assert_eq!(translate_name(&d), translate_name(&d));
}

#[test]
fn exposed_names_cover_histogram_series() {
    let n = translate("rpc.latency", "s", Histogram);
    assert_eq!(
        n.exposed_names(),
        [
            "rpc_latency_seconds",
            "rpc_latency_seconds_bucket",
            "rpc_latency_seconds_count",
            "rpc_latency_seconds_sum",
        ]
    );
    let c = translate("jobs", "", Counter);
    assert_eq!(c.exposed_names(), ["jobs", "jobs_total"]);
    let g = translate("depth", "", Gauge);
    assert_eq!(g.exposed_names(), ["depth"]);
}

#[test]
fn label_table() {
    let ok = [
        ("method", "method"),
        ("http.request.method", "http_request_method"),
        ("a-b", "a_b"),
        ("a:b", "a_b"),
        ("9lives", "_9lives"),
        ("_x", "_x"),
        ("otel.metric.overflow", "otel_metric_overflow"),
        ("caf\u{e9}", "caf_"),
        ("a b", "a_b"),
        ("LE", "LE"),
    ];
    for (input, expected) in ok {
        assert_eq!(translate_label(input).as_deref(), Ok(expected), "{input}");
    }
    let bad = ["", "le", "__x", "_.x", &"a".repeat(256)];
    for input in bad {
        assert_eq!(translate_label(input), Err(TelemetryError::InvalidLabel));
    }
}

#[test]
fn collisions() {
    let cases = [
        (("a.b", "", Counter), ("a_b", "", Counter), true),
        (("a.b", "", Counter), ("a_b_total", "", Gauge), true),
        (("a.b", "", Counter), ("a.b", "", Gauge), true),
        (
            ("a.b", "s", Histogram),
            ("a.b_seconds_count", "", Gauge),
            true,
        ),
        (("a.b", "s", Histogram), ("a.b_seconds", "", Gauge), true),
        (("a.b", "s", Gauge), ("a.b", "ms", Gauge), false),
        (("a.b", "", Counter), ("a.c", "", Counter), false),
        (("a.b", "", Gauge), ("a.b_count", "", Gauge), false),
        (("a.b", "", Histogram), ("a.b_count", "", Gauge), true),
    ];
    for ((an, au, ak), (bn, bu, bk), expected) in cases {
        let a = desc(an, au, ak);
        let b = desc(bn, bu, bk);
        assert_eq!(names_collide(&a, &b), Ok(expected), "{an} vs {bn}");
        assert_eq!(names_collide(&b, &a), Ok(expected), "{bn} vs {an}");
    }
}

#[test]
fn debug_carries_only_names() {
    let n = translate("a.b", "", Counter);
    assert!(format!("{n:?}").contains("a_b"));
}

#[test]
fn send_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<TranslatedName>();
}
