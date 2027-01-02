//! Tests for the metric snapshot model.

use pawells_core::testing::{XorShift, assert_debug_no_sentinel};
use pawells_metrics::{
    Attributes, Descriptor, Exemplar, Family, GaugePoint, HistogramPoint, InstrumentKind, Key,
    MetricSnapshot, NumberValue, Point, Resource, SpanId, SumPoint, TelemetryError, TraceId, Value,
};

const SENTINEL: &str = "sk-live-SENTINEL-4242";

fn assert_send_sync<T: Send + Sync + 'static>() {}

fn attrs(pairs: &[(&str, &str)]) -> Attributes {
    Attributes::from_pairs(
        pairs
            .iter()
            .filter_map(|(k, v)| Some((Key::new(*k).ok()?, Value::from(*v)))),
    )
}

fn resource() -> Resource {
    Resource::builder("svc").build().unwrap()
}

fn family(name: &str, points: Vec<Point>) -> Family {
    let d = Descriptor::builder(name, InstrumentKind::Counter)
        .build()
        .unwrap();
    Family::new("scope", d, points)
}

fn sum(a: Attributes, v: i64) -> Point {
    SumPoint::new(a, 1, 2, true, NumberValue::Int(v)).into()
}

#[test]
fn send_sync() {
    assert_send_sync::<MetricSnapshot>();
    assert_send_sync::<Family>();
    assert_send_sync::<Point>();
    assert_send_sync::<Exemplar>();
}

#[test]
fn families_sort_by_name() {
    let snap = MetricSnapshot::new(
        resource(),
        vec![
            family("c", vec![]),
            family("a", vec![]),
            family("b", vec![]),
        ],
    );
    let names: Vec<_> = snap
        .families()
        .iter()
        .map(|f| f.descriptor().name())
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[test]
fn points_sort_by_attributes() {
    let f = family(
        "m",
        vec![
            sum(attrs(&[("k", "z")]), 1),
            sum(attrs(&[("k", "a")]), 2),
            sum(Attributes::new(), 3),
        ],
    );
    let firsts: Vec<_> = f.points().iter().map(|p| p.attributes().len()).collect();
    assert_eq!(firsts, [0, 1, 1]);
    assert_eq!(
        f.points().get(1).and_then(|p| p.attributes().get("k")),
        Some(&Value::from("a"))
    );
}

#[test]
fn histogram_validation() {
    let ok = |bounds: Vec<f64>, counts: Vec<u64>, count: u64| {
        HistogramPoint::new(Attributes::new(), 0, 1, bounds, counts, 1.0, count)
    };
    assert!(ok(vec![1.0, 2.0], vec![1, 2, 3], 6).is_ok());
    assert!(ok(vec![], vec![4], 4).is_ok());
    assert_eq!(
        ok(vec![1.0, 2.0], vec![1, 2], 3),
        Err(TelemetryError::LimitExceeded)
    );
    assert_eq!(
        ok(vec![1.0], vec![1, 2], 4),
        Err(TelemetryError::LimitExceeded)
    );
    assert_eq!(
        ok(vec![1.0], vec![u64::MAX, 1], 0),
        Err(TelemetryError::LimitExceeded)
    );
    assert_eq!(
        ok(vec![2.0, 1.0], vec![0, 0, 0], 0),
        Err(TelemetryError::InvalidBuckets)
    );
    assert_eq!(
        ok(vec![f64::NAN], vec![0, 0], 0),
        Err(TelemetryError::InvalidBuckets)
    );
    let many: Vec<f64> = (0..513).map(f64::from).collect();
    assert_eq!(
        ok(many, vec![0; 514], 0),
        Err(TelemetryError::LimitExceeded)
    );
}

#[test]
fn exemplars_sorted_and_exposed() {
    let t: TraceId = "0af7651916cd43dd8448eb211c80319c".parse().unwrap();
    let s: SpanId = "b7ad6b7169203331".parse().unwrap();
    let e = |time| Exemplar::new(1.0, time, t, s, attrs(&[("x", "y")]));
    let p = HistogramPoint::new(Attributes::new(), 0, 1, vec![1.0], vec![1, 0], 0.5, 1)
        .unwrap()
        .with_exemplars(vec![e(9), e(3)]);
    let times: Vec<_> = p.exemplars().iter().map(Exemplar::time_unix_nano).collect();
    assert_eq!(times, [3, 9]);
    let first = p.exemplars().first().unwrap();
    assert_eq!(first.span_id(), s);
    assert_eq!(first.filtered_attributes().len(), 1);
    let sp = SumPoint::new(Attributes::new(), 0, 1, true, NumberValue::Float(1.0))
        .with_exemplars(vec![e(1)]);
    assert_eq!(sp.exemplars().len(), 1);
}

#[test]
fn accessors() {
    let g: Point = GaugePoint::new(Attributes::new(), 5, 6, NumberValue::Int(1)).into();
    assert_eq!((g.start_time_unix_nano(), g.time_unix_nano()), (5, 6));
    let h: Point = HistogramPoint::new(Attributes::new(), 7, 8, vec![1.0], vec![1, 1], 3.0, 2)
        .unwrap()
        .into();
    assert_eq!((h.start_time_unix_nano(), h.time_unix_nano()), (7, 8));
    if let Point::Histogram(p) = &h {
        assert_eq!(p.bounds(), [1.0]);
        assert_eq!(p.bucket_counts(), [1, 1]);
        assert_eq!(p.sum(), 3.0);
    } else {
        panic!("not a histogram");
    }
    assert_eq!(NumberValue::Int(2).as_f64(), 2.0);
}

#[test]
fn insertion_order_does_not_matter() {
    let mut rng = XorShift::new(0x0007_B5A9);
    for _ in 0..200 {
        let n = rng.below(8) as usize + 1;
        let points: Vec<(String, i64)> = (0..n)
            .map(|i| (format!("v{}", rng.below(5)), i as i64))
            .collect();
        let names: Vec<String> = (0..n).map(|_| format!("m{}", rng.below(4))).collect();
        let build = |order: &[usize]| {
            let mut fams = Vec::new();
            for &i in order {
                let pts = vec![sum(
                    attrs(&[("k", points.get(i).map_or("", |p| p.0.as_str()))]),
                    0,
                )];
                fams.push(family(names.get(i).map_or("m", String::as_str), pts));
            }
            MetricSnapshot::new(resource(), fams)
        };
        let forward: Vec<usize> = (0..n).collect();
        let reversed: Vec<usize> = (0..n).rev().collect();
        let (a, b) = (build(&forward), build(&reversed));
        let key = |s: &MetricSnapshot| -> Vec<(String, usize)> {
            s.families()
                .iter()
                .map(|f| (f.descriptor().name().to_owned(), f.points().len()))
                .collect()
        };
        assert_eq!(key(&a), key(&b));
        let sorted = a.families().windows(2).all(|w| {
            matches!((w.first(), w.get(1)), (Some(x), Some(y))
                if x.descriptor().name() <= y.descriptor().name())
        });
        assert!(sorted);
    }
}

#[test]
fn point_order_is_input_independent() {
    let mut rng = XorShift::new(0x00C0_FFEE);
    for _ in 0..200 {
        let n = rng.below(10) as usize + 1;
        let values: Vec<String> = (0..n).map(|i| format!("{i:02}")).collect();
        let mut shuffled = values.clone();
        for i in (1..shuffled.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            shuffled.swap(i, j);
        }
        let make = |vals: &[String]| {
            family(
                "m",
                vals.iter()
                    .map(|v| sum(attrs(&[("k", v.as_str())]), 1))
                    .collect(),
            )
        };
        assert_eq!(make(&values), make(&shuffled));
    }
}

#[test]
fn debug_prints_names_and_counts_only() {
    let secret = attrs(&[(SENTINEL, SENTINEL)]);
    let fam = family("requests", vec![sum(secret.clone(), 4242)]);
    let snap = MetricSnapshot::new(resource(), vec![fam.clone()]);
    let out = format!("{snap:?}");
    assert!(out.contains("requests"));
    assert_debug_no_sentinel(&snap, SENTINEL);
    assert_debug_no_sentinel(&fam, SENTINEL);
    assert_debug_no_sentinel(&fam.points().first().unwrap(), SENTINEL);
    let g = GaugePoint::new(secret.clone(), 0, 0, NumberValue::Int(1));
    assert_debug_no_sentinel(&g, SENTINEL);
    let h = HistogramPoint::new(secret, 0, 0, vec![], vec![0], 0.0, 0).unwrap();
    assert_debug_no_sentinel(&h, SENTINEL);
}
