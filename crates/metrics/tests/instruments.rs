//! End-to-end instrument tests through `Telemetry`.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::{
    Attributes, Key, MetricSnapshot, Point, Reason, Resource, Signal, Telemetry, TelemetryError,
    Value,
};

const THREADS: u64 = 8;
const ADDS: u64 = 20_000;

fn fixture() -> (Telemetry, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(1_000));
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(clock.clone())
        .metrics_pull(true)
        .build()
        .unwrap();
    (telemetry, clock)
}

fn attrs(key: &str, value: &str) -> Attributes {
    Attributes::from_pairs([(Key::new(key).unwrap(), Value::from(value))])
}

fn points<'a>(snapshot: &'a MetricSnapshot, name: &str) -> &'a [Point] {
    snapshot
        .families()
        .iter()
        .find(|f| f.descriptor().name() == name)
        .map(|f| f.points())
        .unwrap()
}

fn sum_of(snapshot: &MetricSnapshot, name: &str) -> f64 {
    points(snapshot, name)
        .iter()
        .map(|p| match p {
            Point::Sum(s) => s.value().as_f64(),
            Point::Gauge(g) => g.value().as_f64(),
            other => panic!("unexpected {other:?}"),
        })
        .sum()
}

fn dropped(telemetry: &Telemetry, reason: Reason) -> u64 {
    telemetry.diagnostics().count(Signal::Metrics, reason)
}

#[test]
fn eight_threads_add_exact_totals_through_bound_and_unbound_handles() {
    let (telemetry, _) = fixture();
    let meter = telemetry.meter("test");
    let unbound = meter
        .counter::<u64>("unbound")
        .label_names(&["k"])
        .build()
        .unwrap();
    let bound_source = meter
        .counter::<u64>("bound")
        .label_names(&["k"])
        .build()
        .unwrap();
    let up_down = meter.up_down_counter::<i64>("depth").build().unwrap();
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let unbound = unbound.clone();
            let bound = bound_source.bind(&attrs("k", "x"));
            let up_down = up_down.clone();
            thread::spawn(move || {
                let a = attrs("k", "x");
                for _ in 0..ADDS {
                    unbound.add(1, &a);
                    bound.add(1);
                    up_down.add(2, &Attributes::new());
                    up_down.add(-1, &Attributes::new());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let snapshot = telemetry.collect();
    let expected = (THREADS * ADDS) as f64;
    assert_eq!(sum_of(&snapshot, "unbound"), expected);
    assert_eq!(sum_of(&snapshot, "bound"), expected);
    assert_eq!(sum_of(&snapshot, "depth"), expected);
    assert_eq!(telemetry.diagnostics().total(), 0);
}

#[test]
fn cardinality_overflow_folds_with_the_exact_count_in_diagnostics() {
    let (telemetry, _) = fixture();
    let counter = telemetry
        .meter("test")
        .counter::<u64>("busy")
        .label_names(&["id"])
        .series_limit(3)
        .build()
        .unwrap();
    for i in 0..10 {
        counter.add(1, &attrs("id", &format!("v{i}")));
    }
    assert_eq!(dropped(&telemetry, Reason::Cardinality), 7);
    let snapshot = telemetry.collect();
    let pts = points(&snapshot, "busy");
    assert_eq!(pts.len(), 4);
    let folded = pts
        .iter()
        .find(|p| p.attributes().get("otel.metric.overflow").is_some())
        .unwrap();
    match folded {
        Point::Sum(s) => assert_eq!(s.value().as_f64(), 7.0),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(sum_of(&snapshot, "busy"), 10.0);
    // The self-metric mirrors the count.
    assert_eq!(sum_of(&snapshot, "pawells.telemetry.records.dropped"), 7.0);
}

#[test]
fn drops_are_counted_per_reason() {
    let (telemetry, _) = fixture();
    let meter = telemetry.meter("test");
    let counter = meter
        .counter::<f64>("jobs")
        .label_names(&["a"])
        .build()
        .unwrap();
    let a = Attributes::new();
    counter.add(-1.0, &a);
    counter.add(f64::INFINITY, &a);
    counter.add(f64::NAN, &a);
    assert_eq!(dropped(&telemetry, Reason::InvalidValue), 3);

    counter.add(1.0, &attrs("zzz", "x"));
    counter.add(1.0, &attrs("yyy", "x"));
    assert_eq!(dropped(&telemetry, Reason::UnknownLabel), 2);

    // Built with looser limits than the defaults the instrument applies.
    let loose = pawells_metrics::AttributeLimits {
        max_value_len: usize::MAX,
        ..pawells_metrics::AttributeLimits::default()
    };
    let (long, _) = Attributes::normalize(
        [(Key::new("a").unwrap(), Value::from("v".repeat(5_000)))],
        &loose,
    );
    counter.add(1.0, &long);
    assert_eq!(dropped(&telemetry, Reason::Limits), 1);

    let histogram = meter.histogram("lat").build().unwrap();
    histogram.record(f64::NAN, &a);
    assert_eq!(dropped(&telemetry, Reason::InvalidValue), 4);
    assert_eq!(dropped(&telemetry, Reason::Cardinality), 0);
}

#[test]
fn a_conflicting_descriptor_errors_and_an_identical_one_is_shared() {
    let (telemetry, _) = fixture();
    let meter = telemetry.meter("test");
    let first = meter
        .counter::<u64>("jobs")
        .description("d")
        .unit("{job}")
        .build()
        .unwrap();
    let again = meter
        .counter::<u64>("jobs")
        .description("d")
        .unit("{job}")
        .build()
        .unwrap();
    first.add(1, &Attributes::new());
    again.add(1, &Attributes::new());
    assert_eq!(sum_of(&telemetry.collect(), "jobs"), 2.0);
    for err in [
        meter.counter::<u64>("jobs").build().err(),
        meter
            .counter::<f64>("jobs")
            .description("d")
            .unit("{job}")
            .build()
            .err(),
        meter.gauge("jobs").build().err(),
        meter.histogram("jobs").build().err(),
    ] {
        assert_eq!(err, Some(TelemetryError::ConflictingDescriptor));
    }
    assert_eq!(
        meter.counter::<u64>("bad name").build().err(),
        Some(TelemetryError::InvalidName)
    );
}

#[test]
fn histogram_boundaries_are_inclusive() {
    let (telemetry, _) = fixture();
    let histogram = telemetry
        .meter("test")
        .histogram("size")
        .buckets(&[1.0, 2.0])
        .build()
        .unwrap();
    for v in [0.5, 1.0, 1.5, 2.0, 2.5, 100.0] {
        histogram.record(v, &Attributes::new());
    }
    let snapshot = telemetry.collect();
    match points(&snapshot, "size").first().unwrap() {
        Point::Histogram(h) => {
            assert_eq!(h.bounds(), [1.0, 2.0]);
            assert_eq!(h.bucket_counts(), [2, 2, 2]);
            assert_eq!(h.count(), 6);
            assert_eq!(h.sum(), 107.5);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn timer_records_the_injected_clock_duration() {
    let (telemetry, clock) = fixture();
    let histogram = telemetry.meter("test").histogram("took").build().unwrap();
    let timer = histogram.start_timer(&Attributes::new());
    clock.advance(Duration::from_millis(250));
    timer.stop();
    let snapshot = telemetry.collect();
    match points(&snapshot, "took").first().unwrap() {
        Point::Histogram(h) => {
            assert_eq!(h.count(), 1);
            assert!((h.sum() - 0.25).abs() < 1e-9);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn timer_cancel_records_nothing() {
    let (telemetry, clock) = fixture();
    let histogram = telemetry
        .meter("test")
        .histogram("cancelled")
        .build()
        .unwrap();
    let timer = histogram.start_timer(&Attributes::new());
    clock.advance(Duration::from_millis(250));
    timer.cancel();
    // A cancelled timer records nothing, so no point exists for the family.
    let snapshot = telemetry.collect();
    let count: u64 = snapshot
        .families()
        .iter()
        .filter(|f| f.descriptor().name() == "cancelled")
        .flat_map(|f| f.points())
        .map(|p| match p {
            Point::Histogram(h) => h.count(),
            other => panic!("unexpected {other:?}"),
        })
        .sum();
    assert_eq!(count, 0);
}

#[test]
fn timer_drop_records_the_elapsed_duration() {
    let (telemetry, clock) = fixture();
    let histogram = telemetry
        .meter("test")
        .histogram("dropped")
        .label_names(&["route"])
        .build()
        .unwrap();
    {
        let _timer = histogram.start_timer(&attrs("route", "a"));
        clock.advance(Duration::from_millis(125));
    }
    let bound = histogram.bind(&attrs("route", "b"));
    let timer = bound.start_timer();
    clock.advance(Duration::from_millis(500));
    drop(timer);
    let snapshot = telemetry.collect();
    let mut sums: Vec<(u64, f64)> = points(&snapshot, "dropped")
        .iter()
        .map(|p| match p {
            Point::Histogram(h) => (h.count(), h.sum()),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    sums.sort_by(|a, b| a.1.total_cmp(&b.1));
    assert_eq!(sums.len(), 2);
    assert_eq!(sums[0].0, 1);
    assert!((sums[0].1 - 0.125).abs() < 1e-9);
    assert_eq!(sums[1].0, 1);
    assert!((sums[1].1 - 0.5).abs() < 1e-9);
}

#[test]
fn gauges_keep_the_last_value() {
    let (telemetry, _) = fixture();
    let gauge = telemetry.meter("test").gauge("temp").build().unwrap();
    gauge.set(1.0, &Attributes::new());
    gauge.set(21.5, &Attributes::new());
    assert_eq!(sum_of(&telemetry.collect(), "temp"), 21.5);
}

#[test]
fn observables_report_at_collection_and_skips_are_counted() {
    let (telemetry, clock) = fixture();
    let meter = telemetry.meter("test");
    let _ok = meter
        .observable_gauge("level", |observer| {
            observer.observe(7.0, &Attributes::new());
        })
        .build()
        .unwrap();
    let _total = meter
        .observable_counter("served", |observer| {
            observer.observe(42.0, &Attributes::new());
        })
        .build()
        .unwrap();
    let _panics = meter
        .observable_gauge("broken", |_| panic!("callback failure"))
        .build()
        .unwrap();
    let slow_clock = clock.clone();
    let _slow = meter
        .observable_gauge("slow", move |observer| {
            slow_clock.advance(Duration::from_secs(5));
            observer.observe(1.0, &Attributes::new());
        })
        .callback_budget(Duration::from_secs(1))
        .build()
        .unwrap();
    let snapshot = telemetry.collect();
    assert_eq!(sum_of(&snapshot, "level"), 7.0);
    assert_eq!(sum_of(&snapshot, "served"), 42.0);
    assert!(points(&snapshot, "broken").is_empty());
    assert!(points(&snapshot, "slow").is_empty());
    assert_eq!(dropped(&telemetry, Reason::CallbackPanic), 1);
    assert_eq!(dropped(&telemetry, Reason::CallbackTimeout), 1);
    let _ = telemetry.collect();
    assert_eq!(dropped(&telemetry, Reason::CallbackPanic), 2);
    assert_eq!(dropped(&telemetry, Reason::CallbackTimeout), 2);
}

#[cfg(feature = "testing")]
#[test]
fn every_instrument_reaches_the_in_memory_exporter() {
    use pawells_metrics::{InMemoryMetricExporter, MetricExporter};

    let exporter = Arc::new(InMemoryMetricExporter::new());
    let clock = Arc::new(ManualClock::new(5_000));
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(clock.clone())
        .exporter(exporter.clone())
        .build()
        .unwrap();
    let meter = telemetry.meter("e2e");
    let counter = meter.counter::<u64>("jobs.done").build().unwrap();
    let histogram = meter.histogram("job.duration").unit("s").build().unwrap();
    let gauge = meter.gauge("queue.depth").build().unwrap();
    let _obs = meter
        .observable_gauge("pool.size", |o| o.observe(3.0, &Attributes::new()))
        .build()
        .unwrap();
    counter.add(5, &Attributes::new());
    histogram.record(0.3, &Attributes::new());
    gauge.set(9.0, &Attributes::new());
    exporter.export(&telemetry.collect()).unwrap();
    clock.advance(Duration::from_secs(1));
    counter.add(1, &Attributes::new());
    exporter.export(&telemetry.collect()).unwrap();

    let snapshots = exporter.snapshots();
    assert_eq!(snapshots.len(), 2);
    let (first, second) = (snapshots.first().unwrap(), snapshots.get(1).unwrap());
    assert_eq!(sum_of(first, "jobs.done"), 5.0);
    assert_eq!(sum_of(second, "jobs.done"), 6.0);
    assert_eq!(sum_of(second, "queue.depth"), 9.0);
    assert_eq!(sum_of(second, "pool.size"), 3.0);
    assert_eq!(second.resource().service_name(), "svc");
    match points(second, "job.duration").first().unwrap() {
        Point::Histogram(h) => assert_eq!(h.count(), 1),
        other => panic!("unexpected {other:?}"),
    }
    // The second collection is later than the first.
    let t = |s: &MetricSnapshot| points(s, "jobs.done").first().unwrap().time_unix_nano();
    assert_eq!(t(second) - t(first), 1_000_000_000);
}

#[cfg(feature = "prometheus")]
#[test]
fn every_instrument_encodes_to_prometheus_text() {
    use pawells_metrics::prometheus::{TextOptions, encode_text};

    let (telemetry, _) = fixture();
    let meter = telemetry.meter("e2e");
    let counter = meter
        .counter::<u64>("jobs.done")
        .description("Jobs done.")
        .label_names(&["queue"])
        .build()
        .unwrap();
    let histogram = meter
        .histogram("job.duration")
        .unit("s")
        .buckets(&[0.5, 1.0])
        .build()
        .unwrap();
    let gauge = meter.gauge("queue.depth").build().unwrap();
    let _obs = meter
        .observable_gauge("pool.size", |o| o.observe(3.0, &Attributes::new()))
        .build()
        .unwrap();
    counter.add(5, &attrs("queue", "a\"b"));
    histogram.record(0.3, &Attributes::new());
    histogram.record(0.7, &Attributes::new());
    gauge.set(9.0, &Attributes::new());
    let text = encode_text(&telemetry.collect(), &TextOptions::new());
    for line in [
        "# HELP jobs_done_total Jobs done.",
        "# TYPE jobs_done_total counter",
        "jobs_done_total{queue=\"a\\\"b\"} 5",
        "job_duration_seconds_bucket{le=\"0.5\"} 1",
        "job_duration_seconds_bucket{le=\"1\"} 2",
        "job_duration_seconds_bucket{le=\"+Inf\"} 2",
        "job_duration_seconds_count 2",
        "queue_depth 9",
        "pool_size 3",
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in\n{text}"
        );
    }
    assert_eq!(text, encode_text(&telemetry.collect(), &TextOptions::new()));
}
