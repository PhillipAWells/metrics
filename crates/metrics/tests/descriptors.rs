//! Tests for descriptors and their validation.

use pawells_metrics::{
    DEFAULT_BUCKETS, DEFAULT_MAX_DESCRIPTORS, DEFAULT_MAX_SERIES, Descriptor, InstrumentKind,
    TelemetryError, ValueType,
};

fn counter(name: &str) -> Result<Descriptor, TelemetryError> {
    Descriptor::builder(name, InstrumentKind::Counter).build()
}

fn with_labels(labels: &[&str]) -> Result<Descriptor, TelemetryError> {
    Descriptor::builder("m", InstrumentKind::Counter)
        .labels(labels.iter().copied())
        .build()
}

fn histogram(bounds: Vec<f64>) -> Result<Descriptor, TelemetryError> {
    Descriptor::builder("h", InstrumentKind::Histogram)
        .buckets(bounds)
        .build()
}

#[test]
fn constants() {
    assert_eq!(DEFAULT_MAX_DESCRIPTORS, 1000);
    assert_eq!(DEFAULT_MAX_SERIES, 2000);
}

#[test]
fn name_table() {
    let long_ok = format!("a{}", "b".repeat(254));
    let long_bad = format!("a{}", "b".repeat(255));
    let cases: Vec<(String, bool)> = vec![
        ("a".into(), true),
        ("http.requests".into(), true),
        ("A_b:c-d.e9".into(), true),
        (long_ok, true),
        (long_bad, false),
        (String::new(), false),
        ("1abc".into(), false),
        ("_abc".into(), false),
        (".abc".into(), false),
        ("a b".into(), false),
        ("a/b".into(), false),
        ("a\nb".into(), false),
        ("caf\u{e9}".into(), false),
    ];
    for (name, ok) in cases {
        let got = counter(&name);
        if ok {
            assert!(got.is_ok(), "{name:?}");
        } else {
            assert_eq!(got.unwrap_err(), TelemetryError::InvalidName, "{name:?}");
        }
    }
}

#[test]
fn label_table() {
    let cases: [(&[&str], Option<TelemetryError>); 14] = [
        (&[], None),
        (&["method"], None),
        (&["_x", "A1"], None),
        (&["le"], Some(TelemetryError::InvalidLabel)),
        (&["__name__"], Some(TelemetryError::InvalidLabel)),
        (&["__"], Some(TelemetryError::InvalidLabel)),
        (
            &["otel.metric.overflow"],
            Some(TelemetryError::InvalidLabel),
        ),
        (&[""], Some(TelemetryError::InvalidLabel)),
        (&["1a"], Some(TelemetryError::InvalidLabel)),
        (&["a-b"], Some(TelemetryError::InvalidLabel)),
        (&["a.b"], Some(TelemetryError::InvalidLabel)),
        (&["a b"], Some(TelemetryError::InvalidLabel)),
        (&["a", "a"], Some(TelemetryError::InvalidLabel)),
        (&["a", "b", "a"], Some(TelemetryError::InvalidLabel)),
    ];
    for (labels, want) in cases {
        match (with_labels(labels), want) {
            (Ok(_), None) => {}
            (Err(e), Some(w)) => assert_eq!(e, w, "{labels:?}"),
            (got, _) => panic!("{labels:?}: {got:?}"),
        }
    }
}

#[test]
fn label_length_and_count() {
    let long = "a".repeat(256);
    assert_eq!(
        with_labels(&[&long]).unwrap_err(),
        TelemetryError::InvalidLabel
    );
    let names: Vec<String> = (0..33).map(|i| format!("l{i}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(
        with_labels(&refs).unwrap_err(),
        TelemetryError::LimitExceeded
    );
    assert!(with_labels(&refs[..32]).is_ok());
}

#[test]
fn labels_are_sorted() {
    let d = with_labels(&["z", "a", "m"]).unwrap();
    assert_eq!(d.labels(), ["a", "m", "z"]);
}

#[test]
fn bucket_table() {
    let cases: Vec<(Vec<f64>, bool)> = vec![
        (vec![1.0], true),
        (vec![-1.0, 0.0, 1.0], true),
        (vec![], false),
        (vec![1.0, 1.0], false),
        (vec![2.0, 1.0], false),
        (vec![1.0, f64::NAN], false),
        (vec![1.0, f64::INFINITY], false),
        (vec![f64::NEG_INFINITY, 1.0], false),
        ((0..512).map(f64::from).collect(), true),
        ((0..513).map(f64::from).collect(), false),
    ];
    for (bounds, ok) in cases {
        let got = histogram(bounds.clone());
        if ok {
            assert!(got.is_ok(), "{bounds:?}");
        } else {
            assert_eq!(got.unwrap_err(), TelemetryError::InvalidBuckets);
        }
    }
}

#[test]
fn default_buckets_for_histogram_only() {
    let h = Descriptor::builder("h", InstrumentKind::Histogram)
        .build()
        .unwrap();
    assert_eq!(h.buckets(), Some(&DEFAULT_BUCKETS[..]));
    let c = counter("c").unwrap();
    assert_eq!(c.buckets(), None);
}

#[test]
fn buckets_on_other_kinds_rejected() {
    let err = Descriptor::builder("c", InstrumentKind::Counter)
        .buckets(vec![1.0])
        .build()
        .unwrap_err();
    assert_eq!(err, TelemetryError::InvalidBuckets);
}

#[test]
fn unit_and_description() {
    assert!(
        Descriptor::builder("m", InstrumentKind::Gauge)
            .unit("By/s")
            .build()
            .is_ok()
    );
    for bad in ["a b", "\u{e9}", "x\n"] {
        let err = Descriptor::builder("m", InstrumentKind::Gauge)
            .unit(bad)
            .build()
            .unwrap_err();
        assert_eq!(err, TelemetryError::InvalidName, "{bad:?}");
    }
    let err = Descriptor::builder("m", InstrumentKind::Gauge)
        .unit("u".repeat(64))
        .build()
        .unwrap_err();
    assert_eq!(err, TelemetryError::InvalidName);
    let err = Descriptor::builder("m", InstrumentKind::Gauge)
        .description("d".repeat(1025))
        .build()
        .unwrap_err();
    assert_eq!(err, TelemetryError::LimitExceeded);
}

#[test]
fn compatible_requires_every_field_equal() {
    let base = || Descriptor::builder("m", InstrumentKind::Counter).labels(["a"]);
    let d = base().description("d").unit("1").build().unwrap();
    assert!(d.compatible(&base().description("d").unit("1").build().unwrap()));
    let others = [
        base().description("e").unit("1").build().unwrap(),
        base().description("d").unit("2").build().unwrap(),
        base()
            .description("d")
            .unit("1")
            .value_type(ValueType::Int)
            .build()
            .unwrap(),
        Descriptor::builder("m", InstrumentKind::UpDownCounter)
            .labels(["a"])
            .description("d")
            .unit("1")
            .build()
            .unwrap(),
        Descriptor::builder("m", InstrumentKind::Counter)
            .labels(["b"])
            .description("d")
            .unit("1")
            .build()
            .unwrap(),
        Descriptor::builder("n", InstrumentKind::Counter)
            .labels(["a"])
            .description("d")
            .unit("1")
            .build()
            .unwrap(),
    ];
    for other in &others {
        assert!(!d.compatible(other));
    }
}

#[test]
fn kind_helpers_and_send_sync() {
    assert!(InstrumentKind::ObservableCounter.is_monotonic());
    assert!(!InstrumentKind::UpDownCounter.is_monotonic());
    assert!(InstrumentKind::Histogram.is_histogram());
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Descriptor>();
    assert_send_sync::<InstrumentKind>();
}

#[test]
fn sensitive_label_screening_follows_feature() {
    let result = with_labels(&["password"]);
    if cfg!(feature = "redaction") {
        assert_eq!(result.unwrap_err(), TelemetryError::InvalidLabel);
        assert_eq!(
            with_labels(&["api_key"]).unwrap_err(),
            TelemetryError::InvalidLabel
        );
    } else {
        assert!(result.is_ok());
    }
    assert!(with_labels(&["method"]).is_ok());
}
