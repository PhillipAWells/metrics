//! Tests for the public diagnostics types. Counter behaviour is tested in the module because
//! `DropCounters` is crate-private until the registry consumes it.

use pawells_metrics::{DiagnosticEntry, DiagnosticHandler, Diagnostics, Reason, Signal};

fn assert_send_sync<T: Send + Sync>() {}

struct Noop;

impl DiagnosticHandler for Noop {
    fn on_drop(&self, _: Signal, _: Reason, _: u64) {}
}

#[test]
fn types_are_send_sync() {
    assert_send_sync::<Diagnostics>();
    assert_send_sync::<DiagnosticEntry>();
    assert_send_sync::<Signal>();
    assert_send_sync::<Reason>();
    let _: &dyn DiagnosticHandler = &Noop;
}

#[test]
fn all_lists_every_reason_once_in_order() {
    let reasons: Vec<_> = Reason::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(
        reasons,
        [
            "unknown_label",
            "invalid_value",
            "limits",
            "cardinality",
            "callback_panic",
            "callback_timeout",
            "export_failed",
            "queue_full",
            "rejected",
            "circuit_open",
        ]
    );
    assert_eq!(Reason::ALL.len(), 10);
    assert!(Reason::ALL.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn new_reasons_have_stable_snake_case_names() {
    assert_eq!(Reason::QueueFull.as_str(), "queue_full");
    assert_eq!(Reason::Rejected.as_str(), "rejected");
    assert_eq!(Reason::CircuitOpen.as_str(), "circuit_open");
}

#[test]
fn signals_are_named_and_ordered() {
    let signals: Vec<_> = Signal::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(signals, ["metrics", "traces"]);
    assert!(Signal::ALL.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn empty_diagnostics() {
    let d = Diagnostics::default();
    assert_eq!(d.total(), 0);
    assert_eq!(d.count(Signal::Metrics, Reason::Limits), 0);
    assert_eq!(format!("{d:?}"), "Diagnostics { entries: [] }");
}
