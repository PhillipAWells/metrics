//! Tests for the span context and the ambient stack.

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::task::Poll;

use pawells_core::testing::{block_on, poll_interleaved};
use pawells_metrics::{
    Context, InContext, SpanContext, SpanId, TelemetryError, TraceId, TraceState, in_context,
};

fn assert_send_sync<T: Send + Sync>() {}
fn assert_send<T: Send>() {}

fn cx(n: u8) -> Context {
    let trace = TraceId::from_bytes([n; 16]).unwrap();
    let span = SpanId::from_bytes([n; 8]).unwrap();
    Context::with_span(SpanContext::new(trace, span, true))
}

fn current_trace() -> Option<TraceId> {
    Context::current().span_context().map(|s| s.trace_id)
}

struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            Poll::Pending
        }
    }
}

#[test]
fn types_are_send_sync() {
    assert_send_sync::<TraceState>();
    assert_send_sync::<SpanContext>();
    assert_send_sync::<Context>();
    assert_send::<InContext<std::future::Ready<u8>>>();
}

#[test]
fn tracestate_accepts_table() {
    let long_key = format!("a{}", "b".repeat(255));
    let tenant = format!("{}@{}", "t".repeat(241), "s".repeat(14));
    let long_value = "v".repeat(256);
    let accepted: Vec<(String, String)> = vec![
        ("a".into(), "x".into()),
        ("vendor-1_*/".into(), "opaque".into()),
        ("tenant@sys".into(), "1".into()),
        ("1tenant@sys".into(), "a b".into()),
        (long_key, "x".into()),
        (tenant, "x".into()),
        ("k".into(), long_value),
        ("k".into(), " leading".into()),
    ];
    for (key, value) in accepted {
        assert!(
            TraceState::from_members([(key.as_str(), value.as_str())]).is_ok(),
            "{key}"
        );
    }
}

#[test]
fn tracestate_rejects_table() {
    let long_key = format!("a{}", "b".repeat(256));
    let long_tenant = format!("{}@s", "t".repeat(242));
    let long_system = format!("t@{}", "s".repeat(15));
    let long_value = "v".repeat(257);
    let rejected: Vec<(String, String)> = vec![
        ("".into(), "x".into()),
        ("A".into(), "x".into()),
        ("1a".into(), "x".into()),
        ("_a".into(), "x".into()),
        ("a b".into(), "x".into()),
        ("a=b".into(), "x".into()),
        ("a,b".into(), "x".into()),
        ("@sys".into(), "x".into()),
        ("tenant@".into(), "x".into()),
        ("t@1sys".into(), "x".into()),
        ("t@s@s".into(), "x".into()),
        ("Tenant@sys".into(), "x".into()),
        (long_key, "x".into()),
        (long_tenant, "x".into()),
        (long_system, "x".into()),
        ("k".into(), "".into()),
        ("k".into(), "a,b".into()),
        ("k".into(), "a=b".into()),
        ("k".into(), "trailing ".into()),
        ("k".into(), "tab\t".into()),
        ("k".into(), "caf\u{e9}".into()),
        ("k".into(), long_value),
    ];
    for (key, value) in rejected {
        assert_eq!(
            TraceState::from_members([(key.as_str(), value.as_str())]).unwrap_err(),
            TelemetryError::InvalidLabel,
            "{key}={value}"
        );
    }
}

#[test]
fn tracestate_limits_and_duplicates() {
    let names: Vec<String> = (0..33).map(|i| format!("k{i}")).collect();
    let thirty_two = names.iter().take(32).map(|k| (k.as_str(), "v"));
    assert_eq!(TraceState::from_members(thirty_two).unwrap().len(), 32);
    let thirty_three = names.iter().map(|k| (k.as_str(), "v"));
    assert_eq!(
        TraceState::from_members(thirty_three).unwrap_err(),
        TelemetryError::LimitExceeded
    );
    assert_eq!(
        TraceState::from_members([("a", "1"), ("a", "2")]).unwrap_err(),
        TelemetryError::InvalidLabel
    );
    // 3 members of 2 + 1 + 167 bytes plus 2 commas = 512 exactly.
    let v167 = "v".repeat(167);
    let exact = TraceState::from_members([("aa", v167.as_str()), ("bb", &v167), ("cc", &v167)]);
    assert_eq!(exact.unwrap().encoded_len(), 512);
    let v168 = "v".repeat(168);
    assert_eq!(
        TraceState::from_members([("aa", v167.as_str()), ("bb", &v167), ("cc", &v168)])
            .unwrap_err(),
        TelemetryError::LimitExceeded
    );
}

#[test]
fn tracestate_display_get_and_debug() {
    let state = TraceState::from_members([("a", "1"), ("b@c", "2")]).unwrap();
    assert_eq!(state.to_string(), "a=1,b@c=2");
    assert_eq!(state.encoded_len(), "a=1,b@c=2".len());
    assert_eq!(state.get("b@c"), Some("2"));
    assert_eq!(state.get("zz"), None);
    assert_eq!(format!("{state:?}"), "TraceState { members: 2 }");
    assert_eq!(TraceState::new().to_string(), "");
    assert!(TraceState::new().is_empty());
}

#[test]
fn current_is_empty_by_default() {
    assert!(Context::current().span_context().is_none());
}

#[test]
fn guards_nest_and_restore() {
    let outer = cx(1).attach();
    assert_eq!(current_trace(), Some(TraceId::from_bytes([1; 16]).unwrap()));
    {
        let _inner = cx(2).attach();
        assert_eq!(current_trace(), Some(TraceId::from_bytes([2; 16]).unwrap()));
    }
    assert_eq!(current_trace(), Some(TraceId::from_bytes([1; 16]).unwrap()));
    drop(outer);
    assert_eq!(current_trace(), None);
}

#[test]
fn out_of_order_drop_does_not_panic() {
    let a = cx(1).attach();
    let b = cx(2).attach();
    let c = cx(3).attach();
    drop(b);
    assert_eq!(current_trace(), Some(TraceId::from_bytes([3; 16]).unwrap()));
    drop(a);
    assert_eq!(current_trace(), Some(TraceId::from_bytes([3; 16]).unwrap()));
    drop(c);
    assert_eq!(current_trace(), None);
}

#[test]
fn in_context_sets_and_restores() {
    let seen = block_on(in_context(cx(4), async { current_trace() }));
    assert_eq!(seen, Some(TraceId::from_bytes([4; 16]).unwrap()));
    assert_eq!(current_trace(), None);
}

#[test]
fn in_context_restores_after_panic() {
    let outer = cx(1).attach();
    let result = catch_unwind(AssertUnwindSafe(|| {
        block_on(in_context(cx(9), async {
            panic!("boom");
        }))
    }));
    assert!(result.is_err());
    assert_eq!(current_trace(), Some(TraceId::from_bytes([1; 16]).unwrap()));
    drop(outer);
    assert_eq!(current_trace(), None);
}

#[test]
fn interleaved_futures_never_see_each_other() {
    let task = || async {
        let mut seen = vec![current_trace()];
        YieldOnce(false).await;
        seen.push(current_trace());
        YieldOnce(false).await;
        seen.push(current_trace());
        seen
    };
    let (a, b) = poll_interleaved(in_context(cx(1), task()), in_context(cx(2), task()));
    let id = |n: u8| Some(TraceId::from_bytes([n; 16]).unwrap());
    assert_eq!(a, vec![id(1); 3]);
    assert_eq!(b, vec![id(2); 3]);
    assert_eq!(current_trace(), None);
}

#[test]
fn span_context_builders() {
    let trace = TraceId::from_bytes([1; 16]).unwrap();
    let span = SpanId::from_bytes([2; 8]).unwrap();
    let state = TraceState::from_members([("a", "1")]).unwrap();
    let sc = SpanContext::new(trace, span, false)
        .with_remote(true)
        .with_tracestate(state.clone());
    assert!(!sc.sampled && sc.remote);
    assert_eq!(sc.tracestate, state);
}
