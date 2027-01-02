//! Tests for `Resource`.

use pawells_core::testing::assert_debug_no_sentinel;
use pawells_metrics::{
    AttributeLimits, Attributes, Key, Resource, ResourceBuilder, TelemetryError, Value,
};

const SENTINEL: &str = "sk-live-SENTINEL-4242";

fn extra(pairs: &[(&str, &str)]) -> Attributes {
    Attributes::from_pairs(
        pairs
            .iter()
            .map(|(k, v)| (Key::new(*k).unwrap(), Value::from(*v))),
    )
}

fn keys(resource: &Resource) -> Vec<&str> {
    resource
        .attributes()
        .iter()
        .map(|(k, _)| k.as_str())
        .collect()
}

fn assert_send_sync<T: Send + Sync + 'static>() {}

#[test]
fn types_are_send_and_sync() {
    assert_send_sync::<Resource>();
    assert_send_sync::<ResourceBuilder>();
}

#[test]
fn semantic_keys_merge_with_extras_in_sorted_order() {
    let resource = Resource::builder("checkout")
        .service_version("1.4.2")
        .service_instance_id("i-1")
        .deployment_environment("prod")
        .extra(extra(&[("zone", "a"), ("host.name", "h1")]))
        .build()
        .unwrap();
    assert_eq!(
        keys(&resource),
        [
            "deployment.environment.name",
            "host.name",
            "service.instance.id",
            "service.name",
            "service.version",
            "zone",
        ]
    );
    assert_eq!(resource.service_name(), "checkout");
    assert_eq!(
        resource.attributes().get("service.version"),
        Some(&Value::from("1.4.2"))
    );
}

#[test]
fn only_service_name_is_required() {
    let resource = Resource::builder("svc").build().unwrap();
    assert_eq!(keys(&resource), ["service.name"]);
}

#[test]
fn empty_service_name_is_invalid_name() {
    assert_eq!(
        Resource::builder("").build().unwrap_err(),
        TelemetryError::InvalidName
    );
}

#[test]
fn extra_semantic_key_is_rejected_not_overridden() {
    for key in [
        "service.name",
        "service.version",
        "service.instance.id",
        "deployment.environment.name",
    ] {
        let err = Resource::builder("svc")
            .extra(extra(&[(key, "x")]))
            .build()
            .unwrap_err();
        assert_eq!(err, TelemetryError::InvalidLabel, "{key}");
    }
}

#[test]
fn repeated_extra_keeps_last_value() {
    let resource = Resource::builder("svc")
        .extra(extra(&[("k", "first")]))
        .extra(extra(&[("k", "second")]))
        .build()
        .unwrap();
    assert_eq!(resource.attributes().get("k"), Some(&Value::from("second")));
}

#[test]
fn limits_apply() {
    let limits = AttributeLimits {
        max_value_len: 8,
        ..AttributeLimits::default()
    };
    let resource = Resource::builder("svc")
        .service_version("0123456789abcdef")
        .limits(limits)
        .build()
        .unwrap();
    assert_eq!(
        resource.attributes().get("service.version"),
        Some(&Value::from("01234..."))
    );

    let few = AttributeLimits {
        max_attributes: 2,
        ..AttributeLimits::default()
    };
    let resource = Resource::builder("svc")
        .service_version("1")
        .service_instance_id("i")
        .limits(few)
        .build()
        .unwrap();
    assert_eq!(resource.attributes().len(), 2);

    // A limit that drops the service name makes the build fail.
    let tiny = AttributeLimits {
        max_key_len: 3,
        ..AttributeLimits::default()
    };
    assert_eq!(
        Resource::builder("svc").limits(tiny).build().unwrap_err(),
        TelemetryError::LimitExceeded
    );
}

#[test]
fn default_limits_truncate_long_name() {
    let resource = Resource::builder("n".repeat(5000)).build().unwrap();
    assert_eq!(resource.service_name().len(), 1024);
}

#[test]
fn resource_reads_no_environment() {
    // Without mutating the process environment, the observable contract is that equal input
    // gives equal output and only the semantic key is present.
    let a = Resource::builder("svc").build().unwrap();
    let b = Resource::builder("svc").build().unwrap();
    assert_eq!(a, b);
    assert_eq!(keys(&a), ["service.name"]);
}

#[test]
fn debug_prints_keys_only() {
    let resource = Resource::builder(SENTINEL)
        .service_version(SENTINEL)
        .service_instance_id(SENTINEL)
        .deployment_environment(SENTINEL)
        .extra(extra(&[("custom", SENTINEL)]))
        .build()
        .unwrap();
    assert_debug_no_sentinel(&resource, SENTINEL);
    assert_debug_no_sentinel(&resource, "4242");
    let text = format!("{resource:?}");
    assert!(text.contains("service.name"));
    assert!(text.contains("custom"));

    let builder = Resource::builder(SENTINEL)
        .service_version(SENTINEL)
        .service_instance_id(SENTINEL)
        .deployment_environment(SENTINEL)
        .extra(extra(&[("custom", SENTINEL)]));
    assert_debug_no_sentinel(&builder, SENTINEL);
    assert_debug_no_sentinel(&builder, "4242");
}

#[test]
fn errors_are_value_free() {
    let err = Resource::builder(SENTINEL)
        .extra(extra(&[("service.name", SENTINEL)]))
        .build()
        .unwrap_err();
    pawells_core::testing::assert_error_no_sentinel(&err, SENTINEL);
}
