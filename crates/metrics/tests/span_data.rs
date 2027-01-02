//! Span data model and limits (M2-1).

use pawells_metrics::{
    Attributes, Key, Resource, SpanContext, SpanData, SpanEvent, SpanId, SpanKind, SpanLimits,
    SpanLink, Status, TelemetryError, TraceId, Value,
};

const SENTINEL: &str = "SENTINEL-secret-value";

fn context(n: u8) -> SpanContext {
    SpanContext::new(
        TraceId::from_bytes([n; 16]).unwrap(),
        SpanId::from_bytes([n; 8]).unwrap(),
        true,
    )
}

fn attrs(count: usize) -> Attributes {
    Attributes::from_pairs(
        (0..count).map(|i| (Key::new(format!("k{i:04}")).unwrap(), Value::from(SENTINEL))),
    )
}

fn span() -> SpanData {
    SpanData::new(
        "scope",
        context(1),
        "work",
        SpanKind::Server,
        10,
        20,
        Resource::builder("svc").build().unwrap(),
    )
}

#[test]
fn limits_defaults_match_the_spec() {
    let limits = SpanLimits::default();
    assert_eq!(limits.max_attributes(), 128);
    assert_eq!(limits.max_events(), 128);
    assert_eq!(limits.max_links(), 128);
    assert_eq!(limits.max_event_attributes(), 32);
}

#[test]
fn limit_builder_rejects_zero() {
    let base = SpanLimits::default();
    assert_eq!(base.with_max_attributes(0), Err(TelemetryError::Config));
    assert_eq!(base.with_max_events(0), Err(TelemetryError::Config));
    assert_eq!(base.with_max_links(0), Err(TelemetryError::Config));
    assert_eq!(
        base.with_max_event_attributes(0),
        Err(TelemetryError::Config)
    );
    let one = base.with_max_events(1).unwrap().with_max_links(2).unwrap();
    assert_eq!((one.max_events(), one.max_links()), (1, 2));
}

#[test]
fn span_data_debug_is_value_free() {
    let event = SpanEvent::new("evt", 1, attrs(2));
    let link = SpanLink::new(context(2), attrs(2));
    let data = span()
        .with_attributes(attrs(3))
        .with_events(vec![event.clone()])
        .with_links(vec![link.clone()])
        .with_status(Status::error(Some(SENTINEL)));
    for text in [
        format!("{data:?}"),
        format!("{event:?}"),
        format!("{link:?}"),
        format!("{:?}", data.status()),
        format!("{:#?}", data),
    ] {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    let text = format!("{data:?}");
    assert!(text.contains("work") && text.contains("events: 1"));
}

#[test]
fn span_data_is_send_sync_and_clone() {
    fn check<T: Send + Sync + Clone + PartialEq>() {}
    check::<SpanData>();
    check::<SpanEvent>();
    check::<SpanLink>();
    check::<Status>();
    check::<SpanKind>();
    check::<SpanLimits>();
    let data = span();
    assert_eq!(data.clone(), data);
}

#[test]
fn status_description_is_bounded() {
    let long = "é".repeat(400);
    let status = Status::error(Some(long));
    let text = status.description().unwrap();
    assert!(text.len() <= pawells_metrics::MAX_STATUS_DESCRIPTION_LEN);
    assert!(text.chars().all(|c| c == 'é'));
    assert_eq!(Status::error(None::<String>).description(), None);
    assert!(Status::error(None::<String>).is_error());
    assert_eq!(Status::Ok.description(), None);
}

#[test]
fn constructors_preserve_order_of_events_and_links() {
    let events: Vec<_> = (0..5u64)
        .map(|i| SpanEvent::new(format!("e{i}"), 100 - i, Attributes::new()))
        .collect();
    let links: Vec<_> = (1..4u8)
        .map(|i| SpanLink::new(context(i), Attributes::new()))
        .collect();
    let data = span().with_events(events.clone()).with_links(links.clone());
    assert_eq!(data.events(), events.as_slice());
    assert_eq!(data.links(), links.as_slice());
    let limited = data.limited(&SpanLimits::default());
    assert_eq!(limited.events(), events.as_slice());
    assert_eq!(limited.links(), links.as_slice());
}

#[test]
fn limited_drops_and_counts_the_excess() {
    let limits = SpanLimits::default()
        .with_max_attributes(2)
        .unwrap()
        .with_max_events(1)
        .unwrap()
        .with_max_links(1)
        .unwrap()
        .with_max_event_attributes(1)
        .unwrap();
    let data = span()
        .with_attributes(attrs(5))
        .with_events(vec![
            SpanEvent::new("a", 1, attrs(3)),
            SpanEvent::new("b", 2, Attributes::new()),
        ])
        .with_links(vec![
            SpanLink::new(context(1), attrs(2)),
            SpanLink::new(context(2), Attributes::new()),
        ])
        .with_dropped_counts(1, 0, 0)
        .limited(&limits);
    assert_eq!(data.attributes().len(), 2);
    assert_eq!(data.dropped_attributes_count(), 4);
    assert_eq!(data.events().len(), 1);
    assert_eq!(data.events()[0].name(), "a");
    assert_eq!(data.events()[0].attributes().len(), 1);
    assert_eq!(data.events()[0].dropped_attributes_count(), 2);
    assert_eq!(data.dropped_events_count(), 1);
    assert_eq!(data.links().len(), 1);
    assert_eq!(data.links()[0].dropped_attributes_count(), 1);
    assert_eq!(data.dropped_links_count(), 1);
}

#[test]
fn accessors_return_what_was_set() {
    let parent = SpanId::from_bytes([9; 8]).unwrap();
    let data = span().with_parent_span_id(Some(parent));
    assert_eq!(data.scope_name(), "scope");
    assert_eq!(data.name(), "work");
    assert_eq!(data.kind(), SpanKind::Server);
    assert_eq!(data.parent_span_id(), Some(parent));
    assert_eq!((data.start_unix_nanos(), data.end_unix_nanos()), (10, 20));
    assert_eq!(data.status(), &Status::Unset);
    assert_eq!(data.resource().service_name(), "svc");
    assert_eq!(data.context(), &context(1));
}

#[test]
fn clones_share_their_fields_and_a_change_copies_them() {
    let a = span();
    let b = a.clone();
    assert!(SpanData::ptr_eq(&a, &b));
    let c = b.clone().with_status(Status::Ok);
    assert!(!SpanData::ptr_eq(&a, &c));
    assert_eq!(a.status(), &Status::Unset);
    assert_eq!(c.status(), &Status::Ok);
    // The copy still shares the scope name and resource.
    assert!(std::sync::Arc::ptr_eq(
        a.shared_resource(),
        c.shared_resource()
    ));
    assert!(std::sync::Arc::ptr_eq(
        a.shared_scope_name(),
        c.shared_scope_name()
    ));
    // Equal spans built separately are equal but share nothing.
    assert_eq!(a, span());
    assert!(!SpanData::ptr_eq(&a, &span()));
}

#[test]
fn new_shares_a_passed_arc() {
    let resource = std::sync::Arc::new(Resource::builder("svc").build().unwrap());
    let scope: std::sync::Arc<str> = std::sync::Arc::from("scope");
    let make = |n: u8| {
        SpanData::new(
            std::sync::Arc::clone(&scope),
            context(n),
            "work",
            SpanKind::Internal,
            1,
            2,
            std::sync::Arc::clone(&resource),
        )
    };
    let (one, two) = (make(1), make(2));
    assert!(std::sync::Arc::ptr_eq(one.shared_resource(), &resource));
    assert!(std::sync::Arc::ptr_eq(two.shared_resource(), &resource));
    assert!(std::sync::Arc::ptr_eq(one.shared_scope_name(), &scope));
    assert_eq!(one.resource().service_name(), "svc");
    assert_eq!(one.scope_name(), "scope");
}

#[cfg(feature = "testing")]
#[test]
fn every_lane_receives_the_same_shared_span() {
    use pawells_metrics::{InMemorySpanExporter, Telemetry};
    use std::sync::Arc;
    use std::time::Duration;

    let first = Arc::new(InMemorySpanExporter::new());
    let second = Arc::new(InMemorySpanExporter::new());
    let third = Arc::new(InMemorySpanExporter::new());
    let telemetry = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(Arc::new(pawells_core::clock::ManualClock::new(10)))
        .span_exporter(first.clone())
        .span_exporter(second.clone())
        .span_exporter(third.clone())
        .id_generator(Arc::new(pawells_metrics::EntropyIds::new(
            pawells_core::ids::SeededEntropy::new(7),
        )))
        .build()
        .unwrap();
    let tracer = telemetry.tracer("lanes");
    tracer.span("one").start().end();
    tracer.span("two").start().end();
    let _ = telemetry.force_flush(Duration::from_secs(1));
    let (a, b, c) = (first.spans(), second.spans(), third.spans());
    assert_eq!(a.len(), 2);
    for ((x, y), z) in a.iter().zip(&b).zip(&c) {
        assert!(SpanData::ptr_eq(x, y));
        assert!(SpanData::ptr_eq(x, z));
    }
    let (one, two) = (a.first().unwrap(), a.get(1).unwrap());
    assert!(std::sync::Arc::ptr_eq(
        one.shared_resource(),
        two.shared_resource()
    ));
}
