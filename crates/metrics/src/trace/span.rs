//! Spans and their lifecycle.
//!
//! A [`Span`] records attributes, events and a status while it is open and hands one finished
//! [`SpanData`] to its sink exactly once, on [`Span::end`] or when it is dropped. Time comes from
//! the injected clock; the span reads no other clock. A non-recording span (sampled out, or tracing
//! off) stores nothing and allocates nothing, and still carries its [`SpanContext`] so context
//! propagates.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pawells_core::clock::Clock;

use crate::attributes::{AttributeLimits, Attributes, Key, Value};
use crate::context::{Context, ContextGuard, SpanContext};
use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::ids::SpanId;
use crate::resource::Resource;
use crate::trace::data::{SpanData, SpanEvent, SpanKind, SpanLimits, SpanLink, Status};

/// Name of the event `record_error` adds.
const EXCEPTION_EVENT: &str = "exception";
/// Most `source` links `record_error` follows.
#[cfg(feature = "redaction")]
const MAX_ERROR_CHAIN: usize = 8;

/// Receives each finished span, once.
///
/// The sink must be cheap and must not block; a panic in it is contained.
pub(crate) trait SpanSink: Send + Sync {
    /// Called with the finished span.
    fn on_end(&self, span: SpanData);
}

/// What a recording span starts with.
pub(crate) struct SpanStart {
    /// The instrumentation scope, shared with the tracer.
    pub(crate) scope_name: Arc<str>,
    /// The parent span id, if any.
    pub(crate) parent_span_id: Option<SpanId>,
    /// The span name.
    pub(crate) name: String,
    /// The span kind.
    pub(crate) kind: SpanKind,
    /// Attributes known at start; the limits apply.
    pub(crate) attributes: Attributes,
    /// Links known at start; the limits apply.
    pub(crate) links: Vec<SpanLink>,
    /// The emitting resource, shared with the tracer.
    pub(crate) resource: Arc<Resource>,
    /// Size limits.
    pub(crate) limits: SpanLimits,
}

/// One unit of work in a trace.
///
/// Made by the tracer. Every method takes `&self`, so a span can be shared by reference. After the
/// span ended, every setter is a no-op and [`Span::is_recording`] is false. `Debug` prints ids
/// and the recording flag, never attribute values.
pub struct Span {
    context: SpanContext,
    recording: Option<Box<Recording>>,
}

struct Recording {
    state: Mutex<Option<State>>,
    clock: Arc<dyn Clock + Send + Sync>,
    sink: Arc<dyn SpanSink>,
    drops: Arc<DropCounters>,
    limits: SpanLimits,
}

struct State {
    scope_name: Arc<str>,
    parent_span_id: Option<SpanId>,
    name: String,
    kind: SpanKind,
    start_unix_nanos: u64,
    attributes: BTreeMap<Key, Value>,
    events: Vec<SpanEvent>,
    links: Vec<SpanLink>,
    status: Status,
    resource: Arc<Resource>,
    dropped_attributes: u32,
    dropped_events: u32,
    dropped_links: u32,
}

fn now_nanos(clock: &dyn Clock) -> u64 {
    u64::try_from(clock.now_unix_nanos()).unwrap_or(0)
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl State {
    /// Stores an attribute; false when a limit dropped it.
    fn put(&mut self, key: Key, value: Value, limits: &SpanLimits) -> bool {
        if self.attributes.len() >= limits.max_attributes() && !self.attributes.contains_key(&key) {
            self.dropped_attributes = self.dropped_attributes.saturating_add(1);
            return false;
        }
        self.attributes.insert(key, value);
        true
    }

    fn into_data(
        self,
        context: SpanContext,
        end_unix_nanos: u64,
        limits: &SpanLimits,
        drops: &DropCounters,
    ) -> SpanData {
        let attribute_limits = AttributeLimits {
            max_attributes: limits.max_attributes(),
            ..AttributeLimits::default()
        };
        let (attributes, report) = Attributes::normalize(self.attributes, &attribute_limits);
        drops.record(
            Signal::Traces,
            Reason::Limits,
            u64::try_from(report.total()).unwrap_or(u64::MAX),
        );
        SpanData::new(
            self.scope_name,
            context,
            self.name,
            self.kind,
            self.start_unix_nanos,
            end_unix_nanos.max(self.start_unix_nanos),
            self.resource,
        )
        .with_parent_span_id(self.parent_span_id)
        .with_attributes(attributes)
        .with_events(self.events)
        .with_links(self.links)
        .with_status(self.status)
        .with_dropped_counts(
            self.dropped_attributes,
            self.dropped_events,
            self.dropped_links,
        )
    }
}

impl Span {
    /// A recording span that starts now, by the injected clock.
    pub(crate) fn recording(
        context: SpanContext,
        start: SpanStart,
        clock: Arc<dyn Clock + Send + Sync>,
        sink: Arc<dyn SpanSink>,
        drops: Arc<DropCounters>,
    ) -> Self {
        let SpanStart {
            scope_name,
            parent_span_id,
            name,
            kind,
            attributes,
            links,
            resource,
            limits,
        } = start;
        let mut state = State {
            scope_name,
            parent_span_id,
            name,
            kind,
            start_unix_nanos: now_nanos(&*clock),
            attributes: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
            status: Status::Unset,
            resource,
            dropped_attributes: 0,
            dropped_events: 0,
            dropped_links: 0,
        };
        let mut limited = 0_u64;
        for (key, value) in &attributes {
            if !state.put(key.clone(), value.clone(), &limits) {
                limited = limited.saturating_add(1);
            }
        }
        let excess = links.len().saturating_sub(limits.max_links());
        state.dropped_links = count(excess);
        limited = limited.saturating_add(u64::try_from(excess).unwrap_or(u64::MAX));
        for link in links.into_iter().take(limits.max_links()) {
            let link = link.limited(&limits);
            limited = limited.saturating_add(u64::from(link.dropped_attributes_count()));
            state.links.push(link);
        }
        drops.record(Signal::Traces, Reason::Limits, limited);
        Self {
            context,
            recording: Some(Box::new(Recording {
                state: Mutex::new(Some(state)),
                clock,
                sink,
                drops,
                limits,
            })),
        }
    }

    /// A span that stores nothing and allocates nothing but keeps `context`.
    pub(crate) fn non_recording(context: SpanContext) -> Self {
        Self {
            context,
            recording: None,
        }
    }

    /// The span's context: ids, sampled flag and trace state.
    #[must_use]
    pub fn context(&self) -> &SpanContext {
        &self.context
    }

    /// True while the span stores data: it is sampled and has not ended.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.recording
            .as_deref()
            .is_some_and(|recording| recording.lock().is_some())
    }

    /// Sets an attribute; the last value for a key wins.
    ///
    /// An invalid key is counted as `Reason::InvalidValue`, and an attribute beyond
    /// [`SpanLimits::max_attributes`] is dropped and counted in `dropped_attributes_count` and as
    /// `Reason::Limits`.
    pub fn set_attribute(&self, key: &str, value: impl Into<Value>) {
        let Some(recording) = self.recording.as_deref() else {
            return;
        };
        let Ok(key) = Key::new(key) else {
            recording
                .drops
                .record(Signal::Traces, Reason::InvalidValue, 1);
            return;
        };
        let value = value.into();
        let kept = match recording.lock().as_mut() {
            Some(state) => state.put(key, value, &recording.limits),
            None => return,
        };
        if !kept {
            recording.drops.record(Signal::Traces, Reason::Limits, 1);
        }
    }

    /// Adds an event stamped with the injected clock.
    ///
    /// The event keeps at most [`SpanLimits::max_event_attributes`] attributes; an event beyond
    /// [`SpanLimits::max_events`] is dropped. Both are counted.
    pub fn add_event(&self, name: impl Into<String>, attributes: Attributes) {
        let Some(recording) = self.recording.as_deref() else {
            return;
        };
        let event = SpanEvent::new(name, now_nanos(&*recording.clock), attributes);
        recording.push_event(event);
    }

    /// Records an error as an `error.type` attribute and an `exception` event.
    ///
    /// The type name (`std::any::type_name`) is always stored. With feature `redaction` the event
    /// also holds the message and the `source` chain (up to 8 levels) after secret redaction;
    /// without the feature only the type name is kept, so a secret in a message cannot leak. There
    /// is no backtrace and the error is not retained.
    pub fn record_error<E: Error + ?Sized>(&self, error: &E) {
        let Some(recording) = self.recording.as_deref() else {
            return;
        };
        let type_name = std::any::type_name::<E>();
        if let Ok(key) = Key::new("error.type") {
            let kept = match recording.lock().as_mut() {
                Some(state) => state.put(key, Value::from(type_name), &recording.limits),
                None => return,
            };
            if !kept {
                recording.drops.record(Signal::Traces, Reason::Limits, 1);
            }
        }
        let mut pairs = Vec::new();
        if let Ok(key) = Key::new("exception.type") {
            pairs.push((key, Value::from(type_name)));
        }
        pairs.extend(error_details(error));
        let event = SpanEvent::new(
            EXCEPTION_EVENT,
            now_nanos(&*recording.clock),
            Attributes::from_pairs(pairs),
        );
        recording.push_event(event);
    }

    /// Sets the status.
    ///
    /// `Ok` is final and `Unset` changes nothing. An error description is cut to 256 bytes and,
    /// with feature `redaction`, redacted; without the feature it is dropped (fail closed).
    pub fn set_status(&self, status: Status) {
        let Some(recording) = self.recording.as_deref() else {
            return;
        };
        let status = match status {
            Status::Unset => return,
            Status::Error(description) => Status::error(safe_description(description)),
            other => other,
        };
        if let Some(state) = recording.lock().as_mut()
            && state.status != Status::Ok
        {
            state.status = status;
        }
    }

    /// Makes this span the ambient one until the guard drops.
    pub fn enter(&self) -> ContextGuard {
        Context::with_span(self.context.clone()).attach()
    }

    /// Ends the span now. Ending again, or dropping, hands over nothing more.
    pub fn end(self) {
        self.finish();
    }

    /// Drops the span without exporting it.
    ///
    /// The recorded state is released and the sink is never called, so no [`SpanData`] is
    /// produced and nothing is counted as dropped. Dropping a span, by contrast, ends and exports
    /// it. Discarding a span that already ended, or one that is not recording, does nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(feature = "testing")]
    /// # {
    /// use std::sync::Arc;
    /// use std::time::Duration;
    ///
    /// use pawells_core::clock::ManualClock;
    /// use pawells_metrics::{
    ///     IdGenerator, InMemorySpanExporter, Resource, SpanId, Telemetry, TraceId,
    /// };
    ///
    /// struct Ids;
    ///
    /// impl IdGenerator for Ids {
    ///     fn new_trace_id(&self) -> TraceId {
    ///         TraceId::from_bytes([1; 16]).unwrap()
    ///     }
    ///
    ///     fn new_span_id(&self) -> SpanId {
    ///         SpanId::from_bytes([2; 8]).unwrap()
    ///     }
    /// }
    ///
    /// let exporter = Arc::new(InMemorySpanExporter::new());
    /// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
    ///     .clock(Arc::new(ManualClock::new(1_000)))
    ///     .span_exporter(exporter.clone())
    ///     .id_generator(Arc::new(Ids))
    ///     .build()?;
    /// let tracer = telemetry.tracer("my.crate");
    ///
    /// tracer.span("kept").start().end();
    /// tracer.span("abandoned").start().discard();
    ///
    /// telemetry.force_flush(Duration::from_secs(1));
    /// assert_eq!(exporter.spans().len(), 1);
    /// # }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn discard(self) {
        if let Some(recording) = self.recording.as_deref() {
            // Taking the state out makes the `Drop` that follows a no-op.
            drop(recording.lock().take());
        }
    }

    fn finish(&self) {
        let Some(recording) = self.recording.as_deref() else {
            return;
        };
        let Some(state) = recording.lock().take() else {
            return;
        };
        let end = now_nanos(&*recording.clock);
        let data = state.into_data(
            self.context.clone(),
            end,
            &recording.limits,
            &recording.drops,
        );
        let delivered = catch_unwind(AssertUnwindSafe(|| recording.sink.on_end(data)));
        if delivered.is_err() {
            recording
                .drops
                .record(Signal::Traces, Reason::ExportFailed, 1);
        }
    }
}

impl Recording {
    fn lock(&self) -> MutexGuard<'_, Option<State>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push_event(&self, event: SpanEvent) {
        let event = event.limited(&self.limits);
        let mut limited = u64::from(event.dropped_attributes_count());
        if let Some(state) = self.lock().as_mut() {
            if state.events.len() >= self.limits.max_events() {
                state.dropped_events = state.dropped_events.saturating_add(1);
                limited = limited.saturating_add(1);
            } else {
                state.events.push(event);
            }
        }
        self.drops.record(Signal::Traces, Reason::Limits, limited);
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.finish();
    }
}

impl fmt::Debug for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Span")
            .field("trace_id", &self.context.trace_id)
            .field("span_id", &self.context.span_id)
            .field("sampled", &self.context.sampled)
            .field("recording", &self.is_recording())
            .finish()
    }
}

#[cfg(feature = "redaction")]
fn safe_description(description: Option<String>) -> Option<String> {
    description.map(|text| crate::redaction::redact_text(&text))
}

#[cfg(not(feature = "redaction"))]
fn safe_description(_description: Option<String>) -> Option<String> {
    None
}

#[cfg(feature = "redaction")]
fn error_details<E: Error + ?Sized>(error: &E) -> Vec<(Key, Value)> {
    use crate::redaction::redact_text;

    let mut out = Vec::new();
    if let Ok(key) = Key::new("exception.message") {
        out.push((key, Value::from(redact_text(&error.to_string()))));
    }
    let mut chain = Vec::new();
    let mut next = error.source();
    while let Some(source) = next
        && chain.len() < MAX_ERROR_CHAIN
    {
        chain.push(redact_text(&source.to_string()));
        next = source.source();
    }
    if !chain.is_empty()
        && let Ok(key) = Key::new("exception.chain")
    {
        out.push((key, Value::from(chain)));
    }
    out
}

#[cfg(not(feature = "redaction"))]
fn error_details<E: Error + ?Sized>(_error: &E) -> Vec<(Key, Value)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pawells_core::clock::ManualClock;

    use super::*;
    use crate::ids::TraceId;

    const SENTINEL: &str = "sk-abcdefghijklmnopqrstuvwx";

    #[derive(Default)]
    struct Collect(Mutex<Vec<SpanData>>);

    impl Collect {
        fn spans(&self) -> Vec<SpanData> {
            self.0.lock().map(|v| v.clone()).unwrap_or_default()
        }
    }

    impl SpanSink for Collect {
        fn on_end(&self, span: SpanData) {
            if let Ok(mut spans) = self.0.lock() {
                spans.push(span);
            }
        }
    }

    struct Fixture {
        span: Span,
        sink: Arc<Collect>,
        clock: Arc<ManualClock>,
        drops: Arc<DropCounters>,
    }

    fn context() -> SpanContext {
        SpanContext::new(
            TraceId::from_bytes([1; 16]).unwrap(),
            SpanId::from_bytes([2; 8]).unwrap(),
            true,
        )
    }

    fn start(limits: SpanLimits) -> SpanStart {
        SpanStart {
            scope_name: Arc::from("test.scope"),
            parent_span_id: None,
            name: "work".to_owned(),
            kind: SpanKind::Internal,
            attributes: Attributes::new(),
            links: Vec::new(),
            resource: Arc::new(Resource::builder("svc").build().unwrap()),
            limits,
        }
    }

    fn fixture_with(start: SpanStart) -> Fixture {
        let sink = Arc::new(Collect::default());
        let clock = Arc::new(ManualClock::new(100));
        let drops = Arc::new(DropCounters::new());
        let span = Span::recording(context(), start, clock.clone(), sink.clone(), drops.clone());
        Fixture {
            span,
            sink,
            clock,
            drops,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(start(SpanLimits::default()))
    }

    fn attrs(count: usize) -> Attributes {
        Attributes::from_pairs(
            (0..count).map(|i| (Key::new(format!("k{i:02}")).unwrap(), Value::from(1))),
        )
    }

    fn link() -> SpanLink {
        SpanLink::new(context(), Attributes::new())
    }

    #[derive(Debug)]
    struct Inner;

    impl fmt::Display for Inner {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "inner {SENTINEL}")
        }
    }

    impl Error for Inner {}

    #[derive(Debug)]
    struct Outer(Inner);

    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "outer {SENTINEL}")
        }
    }

    impl Error for Outer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn discard_exports_nothing_and_releases_the_recording() {
        let Fixture {
            span, sink, drops, ..
        } = fixture();
        span.set_attribute("a", 1);
        assert_eq!(Arc::strong_count(&sink), 2);
        span.discard();
        assert!(sink.spans().is_empty());
        assert_eq!(Arc::strong_count(&sink), 1);
        assert_eq!(
            drops.snapshot().count(Signal::Traces, Reason::ExportFailed),
            0
        );
    }

    #[test]
    fn dropped_span_exports_but_discarded_span_does_not() {
        let dropped = fixture();
        drop(dropped.span);
        assert_eq!(dropped.sink.spans().len(), 1);

        let discarded = fixture();
        discarded.span.discard();
        assert!(discarded.sink.spans().is_empty());
    }

    #[test]
    fn discard_after_a_completed_end_is_a_no_op() {
        let fixture = fixture();
        fixture.span.finish();
        assert_eq!(fixture.sink.spans().len(), 1);
        fixture.span.discard();
        assert_eq!(fixture.sink.spans().len(), 1);
    }

    #[test]
    fn discard_of_a_non_recording_span_is_a_no_op() {
        let span = Span::non_recording(context());
        span.discard();
    }

    #[test]
    fn non_recording_span_stores_nothing_and_keeps_context() {
        let span = Span::non_recording(context());
        span.set_attribute("a", 1);
        span.add_event("e", Attributes::new());
        span.record_error(&Inner);
        span.set_status(Status::Ok);
        assert!(span.recording.is_none());
        assert!(!span.is_recording());
        assert_eq!(span.context(), &context());
        let _guard = span.enter();
        assert_eq!(Context::current().span_context(), Some(&context()));
        span.end();
    }

    #[test]
    fn attributes_beyond_the_limit_are_dropped_and_counted() {
        let limits = SpanLimits::default().with_max_attributes(2).unwrap();
        let f = fixture_with(start(limits));
        for i in 0..5 {
            f.span.set_attribute(&format!("k{i}"), i);
        }
        f.span.set_attribute("k0", 99);
        f.span.set_attribute("", 1);
        f.span.end();
        let spans = f.sink.spans();
        let data = spans.first().unwrap();
        assert_eq!(data.attributes().len(), 2);
        assert_eq!(data.attributes().get("k0"), Some(&Value::Int(99)));
        assert_eq!(data.dropped_attributes_count(), 3);
        let diagnostics = f.drops.snapshot();
        assert_eq!(diagnostics.count(Signal::Traces, Reason::Limits), 3);
        assert_eq!(diagnostics.count(Signal::Traces, Reason::InvalidValue), 1);
    }

    #[test]
    fn events_and_links_beyond_the_limit_are_dropped_and_counted() {
        let limits = SpanLimits::default()
            .with_max_events(2)
            .unwrap()
            .with_max_links(1)
            .unwrap();
        let mut init = start(limits);
        init.links = vec![link(), link(), link()];
        let f = fixture_with(init);
        for name in ["a", "b", "c", "d"] {
            f.span.add_event(name, Attributes::new());
        }
        f.span.end();
        let spans = f.sink.spans();
        let data = spans.first().unwrap();
        let names: Vec<&str> = data.events().iter().map(SpanEvent::name).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(data.dropped_events_count(), 2);
        assert_eq!(data.links().len(), 1);
        assert_eq!(data.dropped_links_count(), 2);
        assert_eq!(f.drops.snapshot().count(Signal::Traces, Reason::Limits), 4);
    }

    #[test]
    fn event_attributes_are_limited_per_event() {
        let limits = SpanLimits::default().with_max_event_attributes(1).unwrap();
        let f = fixture_with(start(limits));
        f.span.add_event("e", attrs(3));
        f.span.end();
        let spans = f.sink.spans();
        let event = spans.first().unwrap().events().first().unwrap().clone();
        assert_eq!(event.attributes().len(), 1);
        assert_eq!(event.dropped_attributes_count(), 2);
        assert_eq!(f.drops.snapshot().count(Signal::Traces, Reason::Limits), 2);
    }

    #[test]
    fn end_is_idempotent_and_drop_ends_once() {
        let f = fixture();
        f.span.finish();
        f.span.finish();
        assert!(!f.span.is_recording());
        f.span.set_attribute("late", 1);
        f.span.end();
        assert_eq!(f.sink.spans().len(), 1);
        assert!(f.sink.spans().first().unwrap().attributes().is_empty());

        let dropped = fixture();
        let sink = dropped.sink.clone();
        drop(dropped.span);
        assert_eq!(sink.spans().len(), 1);
    }

    #[test]
    fn end_time_comes_from_the_injected_clock() {
        let f = fixture();
        f.clock.advance(Duration::from_nanos(150));
        f.span.add_event("mid", Attributes::new());
        f.clock.advance(Duration::from_nanos(50));
        f.span.end();
        let spans = f.sink.spans();
        let data = spans.first().unwrap();
        assert_eq!(data.start_unix_nanos(), 100);
        assert_eq!(data.end_unix_nanos(), 300);
        assert_eq!(data.events().first().unwrap().time_unix_nanos(), 250);
        assert_eq!(data.context(), &context());
    }

    #[cfg(feature = "redaction")]
    #[test]
    fn record_error_redacts_message_and_chain() {
        let f = fixture();
        f.span.record_error(&Outer(Inner));
        f.span.end();
        let spans = f.sink.spans();
        let data = spans.first().unwrap();
        let event = data.events().first().unwrap();
        assert_eq!(event.name(), "exception");
        let Some(Value::Str(message)) = event.attributes().get("exception.message") else {
            panic!("message missing");
        };
        assert!(message.starts_with("outer ") && !message.contains(SENTINEL));
        let Some(Value::Strs(chain)) = event.attributes().get("exception.chain") else {
            panic!("chain missing");
        };
        assert_eq!(chain.len(), 1);
        assert!(chain.iter().all(|c| !c.contains(SENTINEL)));
        assert!(matches!(
            data.attributes().get("error.type"),
            Some(Value::Str(name)) if name.ends_with("Outer")
        ));
        assert!(!format!("{event:?}{data:?}").contains(SENTINEL));
    }

    #[cfg(not(feature = "redaction"))]
    #[test]
    fn record_error_without_redaction_keeps_the_type_only() {
        let f = fixture();
        f.span.record_error(&Outer(Inner));
        f.span.end();
        let spans = f.sink.spans();
        let data = spans.first().unwrap();
        let event = data.events().first().unwrap();
        assert_eq!(event.attributes().len(), 1);
        assert!(event.attributes().get("exception.type").is_some());
        assert!(event.attributes().get("exception.message").is_none());
        assert!(event.attributes().get("exception.chain").is_none());
        assert!(data.attributes().get("error.type").is_some());
    }

    #[test]
    fn status_description_is_redacted() {
        let f = fixture();
        f.span
            .set_status(Status::error(Some(format!("failed {SENTINEL}"))));
        f.span.end();
        let spans = f.sink.spans();
        let status = spans.first().unwrap().status().clone();
        assert!(status.is_error());
        let kept = status.description().is_some();
        assert_eq!(kept, cfg!(feature = "redaction"));
        assert!(!status.description().unwrap_or_default().contains(SENTINEL));
    }

    #[test]
    fn status_ok_is_final_and_unset_is_ignored() {
        let f = fixture();
        f.span.set_status(Status::Ok);
        f.span.set_status(Status::error(Some("x")));
        f.span.set_status(Status::Unset);
        f.span.end();
        assert_eq!(f.sink.spans().first().unwrap().status(), &Status::Ok);
    }

    #[test]
    fn enter_sets_the_ambient_context_and_restores_it() {
        let f = fixture();
        assert!(Context::current().span_context().is_none());
        {
            let _guard = f.span.enter();
            assert_eq!(Context::current().span_context(), Some(&context()));
        }
        assert!(Context::current().span_context().is_none());
    }

    #[test]
    fn span_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Span>();
    }

    #[test]
    fn debug_is_value_free() {
        let f = fixture();
        f.span.set_attribute("secret", SENTINEL);
        f.span.add_event("e", attrs(1));
        let text = format!("{:?}", f.span);
        assert!(!text.contains(SENTINEL));
        assert!(text.contains("recording: true"));
    }

    #[test]
    fn a_panicking_sink_is_contained_and_counted() {
        struct Panicker;
        impl SpanSink for Panicker {
            fn on_end(&self, _: SpanData) {
                panic!("sink failure");
            }
        }
        let drops = Arc::new(DropCounters::new());
        let span = Span::recording(
            context(),
            start(SpanLimits::default()),
            Arc::new(ManualClock::new(0)),
            Arc::new(Panicker),
            drops.clone(),
        );
        span.end();
        assert_eq!(
            drops.snapshot().count(Signal::Traces, Reason::ExportFailed),
            1
        );
    }
}
