//! The process-global handle. This is its own test binary because the state is process-wide; the
//! tests tolerate any execution order: each one installs if nobody has yet, then observes.

use std::sync::Arc;

use pawells_core::clock::ManualClock;
use pawells_metrics::{Attributes, Resource, Telemetry, TelemetryError};

fn make(service: &str) -> Telemetry {
    Telemetry::builder(Resource::builder(service).build().unwrap())
        .clock(Arc::new(ManualClock::new(0)))
        .metrics_pull(true)
        .build()
        .unwrap()
}

/// Installs a handle unless one is there; the only error allowed is `AlreadyInstalled`.
fn ensure_installed() {
    if let Err(e) = make("first").install_global() {
        assert_eq!(e, TelemetryError::AlreadyInstalled);
    }
}

#[test]
fn second_install_is_already_installed() {
    ensure_installed();
    assert_eq!(
        make("second").install_global(),
        Err(TelemetryError::AlreadyInstalled)
    );
    assert_eq!(
        make("third").install_global(),
        Err(TelemetryError::AlreadyInstalled)
    );
}

#[test]
fn global_returns_the_installed_handle() {
    ensure_installed();
    let global = Telemetry::global().expect("installed");
    assert!(std::ptr::eq(global, Telemetry::global().unwrap()));
    assert_eq!(global.collect().resource().service_name(), "first");
}

#[test]
fn global_handle_records_and_collects() {
    ensure_installed();
    let global = Telemetry::global().unwrap();
    let c = global.meter("g").counter::<u64>("global.jobs").build();
    // Another test may have registered the name already with the same descriptor; both are fine.
    if let Ok(c) = c {
        c.add(1, &Attributes::new());
    }
    assert!(
        global
            .collect()
            .families()
            .iter()
            .any(|f| f.descriptor().name() == "global.jobs")
    );
}
