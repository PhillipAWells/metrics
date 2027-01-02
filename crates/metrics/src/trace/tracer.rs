//! The tracer handle and the span builder.
//!
//! A [`Tracer`] makes spans for one instrumentation scope. Ids come from the injected
//! [`IdGenerator`], time from the injected clock and the keep-or-drop decision from the injected
//! [`Sampler`]; the tracer reads no ambient clock and no OS randomness.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use pawells_core::clock::Clock;

use crate::attributes::{Attributes, Key, Value};
use crate::context::{Context, SpanContext};
use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::ids::IdGenerator;
use crate::resource::Resource;
use crate::sampling::{Decision, Sampler};
use crate::trace::data::{SpanKind, SpanLimits, SpanLink};
use crate::trace::span::{Span, SpanSink, SpanStart};

/// What a tracer is made of.
pub(crate) struct TracerParts {
    /// The instrumentation scope name.
    pub(crate) scope_name: Arc<str>,
    /// The emitting resource, shared with every span the tracer starts.
    pub(crate) resource: Arc<Resource>,
    /// The sampler.
    pub(crate) sampler: Arc<dyn Sampler>,
    /// The id generator.
    pub(crate) ids: Arc<dyn IdGenerator>,
    /// The clock spans read.
    pub(crate) clock: Arc<dyn Clock + Send + Sync>,
    /// Where finished spans go.
    pub(crate) sink: Arc<dyn SpanSink>,
    /// Drop counters.
    pub(crate) drops: Arc<DropCounters>,
    /// Span size limits.
    pub(crate) limits: SpanLimits,
}

/// Makes spans for one instrumentation scope.
///
/// Cheap to clone (a shared handle) and `Send + Sync`. `Debug` prints the scope name only.
///
/// # Trace identity
///
/// A span's parent is the explicit [`SpanBuilder::parent`], else the ambient [`Context::current`],
/// else none; [`SpanBuilder::root`] ignores both. A child keeps its parent's trace id and trace
/// state. A root span takes its trace id from the id generator, as every span id does.
pub struct Tracer {
    inner: Arc<TracerParts>,
}

impl Tracer {
    /// A tracer over `parts`.
    pub(crate) fn new(parts: TracerParts) -> Self {
        Self {
            inner: Arc::new(parts),
        }
    }

    /// Starts building a span named `name`.
    #[must_use]
    pub fn span(&self, name: &'static str) -> SpanBuilder {
        SpanBuilder {
            tracer: self.clone(),
            name,
            kind: SpanKind::Internal,
            attributes: BTreeMap::new(),
            links: Vec::new(),
            parent: None,
            root: false,
        }
    }
}

impl Clone for Tracer {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl fmt::Debug for Tracer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tracer")
            .field("scope", &self.inner.scope_name)
            .finish()
    }
}

/// Builds one span; [`SpanBuilder::start`] makes it.
///
/// `Debug` prints the span name and kind, never attribute values.
pub struct SpanBuilder {
    tracer: Tracer,
    name: &'static str,
    kind: SpanKind,
    attributes: BTreeMap<Key, Value>,
    links: Vec<SpanLink>,
    parent: Option<Context>,
    root: bool,
}

impl SpanBuilder {
    /// Sets the span kind (default [`SpanKind::Internal`]).
    #[must_use]
    pub fn kind(mut self, kind: SpanKind) -> Self {
        self.kind = kind;
        self
    }

    /// Sets an attribute known before the span starts; the sampler sees it.
    ///
    /// The last value for a key wins. An invalid key is dropped and counted as
    /// `Reason::InvalidValue`.
    #[must_use]
    pub fn attribute(mut self, key: &str, value: impl Into<Value>) -> Self {
        match Key::new(key) {
            Ok(key) => {
                self.attributes.insert(key, value.into());
            }
            Err(_) => self
                .tracer
                .inner
                .drops
                .record(Signal::Traces, Reason::InvalidValue, 1),
        }
        self
    }

    /// Adds a link to another span, without attributes.
    #[must_use]
    pub fn link(mut self, context: SpanContext) -> Self {
        self.links.push(SpanLink::new(context, Attributes::new()));
        self
    }

    /// Uses the span of `parent` as the parent instead of the ambient one.
    ///
    /// A context without a span makes a root span.
    #[must_use]
    pub fn parent(mut self, parent: &Context) -> Self {
        self.parent = Some(parent.clone());
        self
    }

    /// Makes a root span: neither the explicit nor the ambient parent is used.
    #[must_use]
    pub fn root(mut self) -> Self {
        self.root = true;
        self
    }

    /// Resolves the parent, asks the sampler and starts the span.
    ///
    /// A sampler `Drop` gives a non-recording span with `sampled = false` that still carries ids.
    #[must_use]
    pub fn start(self) -> Span {
        let Self {
            tracer,
            name,
            kind,
            attributes,
            links,
            parent,
            root,
        } = self;
        let parts = &*tracer.inner;
        let parent_context = if root {
            None
        } else {
            parent
                .unwrap_or_else(Context::current)
                .span_context()
                .cloned()
        };
        let trace_id = match &parent_context {
            Some(parent) => parent.trace_id,
            None => parts.ids.new_trace_id(),
        };
        let span_id = parts.ids.new_span_id();
        let attributes = Attributes::from_pairs(attributes);
        let decision =
            parts
                .sampler
                .should_sample(parent_context.as_ref(), trace_id, name, kind, &attributes);
        let sampled = decision == Decision::Sample;
        let mut context = SpanContext::new(trace_id, span_id, sampled);
        if let Some(parent) = &parent_context {
            context = context.with_tracestate(parent.tracestate.clone());
        }
        if !sampled {
            return Span::non_recording(context);
        }
        Span::recording(
            context,
            SpanStart {
                scope_name: Arc::clone(&parts.scope_name),
                parent_span_id: parent_context.map(|parent| parent.span_id),
                name: name.to_owned(),
                kind,
                attributes,
                links,
                resource: Arc::clone(&parts.resource),
                limits: parts.limits,
            },
            Arc::clone(&parts.clock),
            Arc::clone(&parts.sink),
            Arc::clone(&parts.drops),
        )
    }
}

impl fmt::Debug for SpanBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanBuilder")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use crate::ids::TraceId;
    use std::sync::Mutex;

    use pawells_core::clock::ManualClock;
    use pawells_core::ids::SeededEntropy;

    use super::*;
    use crate::ids::EntropyIds;
    use crate::sampling::{AlwaysOff, AlwaysOn, ParentBased};
    use crate::trace::data::SpanData;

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

    fn tracer_with(sampler: impl Sampler + 'static, seed: u64) -> (Tracer, Arc<Collect>) {
        let sink = Arc::new(Collect::default());
        let tracer = Tracer::new(TracerParts {
            scope_name: Arc::from("test.scope"),
            resource: Arc::new(Resource::builder("svc").build().unwrap()),
            sampler: Arc::new(sampler),
            ids: Arc::new(EntropyIds::new(SeededEntropy::new(seed))),
            clock: Arc::new(ManualClock::new(10)),
            sink: sink.clone(),
            drops: Arc::new(DropCounters::new()),
            limits: SpanLimits::default(),
        });
        (tracer, sink)
    }

    fn tracer() -> (Tracer, Arc<Collect>) {
        tracer_with(ParentBased::new(AlwaysOn), 1)
    }

    fn remote(sampled: bool) -> SpanContext {
        SpanContext::new(
            TraceId::from_bytes([9; 16]).unwrap(),
            crate::ids::SpanId::from_bytes([8; 8]).unwrap(),
            sampled,
        )
        .with_remote(true)
    }

    #[test]
    fn child_inherits_trace_id_and_sampled_flag() {
        let (tracer, sink) = tracer();
        let parent = tracer.span("parent").start();
        let child = tracer
            .span("child")
            .parent(&Context::with_span(parent.context().clone()))
            .start();
        assert_eq!(child.context().trace_id, parent.context().trace_id);
        assert_ne!(child.context().span_id, parent.context().span_id);
        assert!(child.context().sampled);
        let parent_id = parent.context().span_id;
        child.end();
        let spans = sink.spans();
        assert_eq!(
            spans.first().and_then(SpanData::parent_span_id),
            Some(parent_id)
        );

        let (off, _) = tracer_with(ParentBased::new(AlwaysOn), 2);
        let unsampled = Context::with_span(SpanContext::new(
            TraceId::from_bytes([3; 16]).unwrap(),
            crate::ids::SpanId::from_bytes([4; 8]).unwrap(),
            false,
        ));
        let child = off.span("c").parent(&unsampled).start();
        assert!(!child.context().sampled);
        assert!(!child.is_recording());
    }

    #[test]
    fn root_ignores_the_ambient_parent() {
        let (tracer, _) = tracer();
        let ambient = remote(true);
        let _guard = Context::with_span(ambient.clone()).attach();
        let span = tracer.span("work").root().start();
        assert_ne!(span.context().trace_id, ambient.trace_id);
        let explicit = tracer
            .span("work")
            .parent(&Context::with_span(ambient.clone()))
            .root()
            .start();
        assert_ne!(explicit.context().trace_id, ambient.trace_id);
    }

    #[test]
    fn ambient_parent_is_used_when_no_explicit_parent() {
        let (tracer, sink) = tracer();
        let ambient = remote(true);
        let explicit = SpanContext::new(
            TraceId::from_bytes([5; 16]).unwrap(),
            crate::ids::SpanId::from_bytes([6; 8]).unwrap(),
            true,
        );
        let _guard = Context::with_span(ambient.clone()).attach();
        let child = tracer.span("work").start();
        assert_eq!(child.context().trace_id, ambient.trace_id);
        let other = tracer
            .span("work")
            .parent(&Context::with_span(explicit.clone()))
            .start();
        assert_eq!(other.context().trace_id, explicit.trace_id);
        child.end();
        assert_eq!(
            sink.spans().first().and_then(SpanData::parent_span_id),
            Some(ambient.span_id)
        );
    }

    #[test]
    fn sampled_out_span_still_propagates_context() {
        let (tracer, sink) = tracer_with(AlwaysOff, 3);
        let span = tracer.span("work").start();
        assert!(!span.is_recording());
        assert!(!span.context().sampled);
        assert_ne!(span.context().span_id.as_bytes(), &[0; 8]);
        let child = {
            let _guard = span.enter();
            tracer.span("child").start()
        };
        assert_eq!(child.context().trace_id, span.context().trace_id);
        span.end();
        child.end();
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn sampler_sees_the_attributes_set_before_start() {
        struct Probe(Mutex<Option<(usize, String)>>);
        impl Sampler for Arc<Probe> {
            fn should_sample(
                &self,
                _: Option<&SpanContext>,
                _: TraceId,
                name: &str,
                _: SpanKind,
                attributes: &Attributes,
            ) -> Decision {
                if let Ok(mut seen) = self.0.lock() {
                    *seen = Some((attributes.len(), name.to_owned()));
                }
                Decision::Drop
            }
        }
        let probe = Arc::new(Probe(Mutex::new(None)));
        let (tracer, _) = tracer_with(probe.clone(), 1);
        let span = tracer
            .span("named")
            .kind(SpanKind::Server)
            .attribute("a", 1)
            .attribute("b", "x")
            .attribute("", 2)
            .start();
        assert!(!span.is_recording());
        let seen = probe.0.lock().unwrap().clone();
        assert_eq!(seen, Some((2, "named".to_owned())));
    }

    #[test]
    fn ids_come_from_the_injected_generator() {
        let (tracer, sink) = tracer_with(AlwaysOn, 42);
        let reference = EntropyIds::new(SeededEntropy::new(42));
        let span = tracer.span("work").start();
        assert_eq!(span.context().trace_id, reference.new_trace_id());
        assert_eq!(span.context().span_id, reference.new_span_id());
        let child = tracer
            .span("c")
            .parent(&Context::with_span(span.context().clone()))
            .start();
        assert_eq!(child.context().span_id, reference.new_span_id());
        child.end();
        span.end();
        assert_eq!(sink.spans().len(), 2);
    }

    #[test]
    fn recorded_span_carries_scope_kind_and_attributes() {
        let (tracer, sink) = tracer();
        let span = tracer
            .span("work")
            .kind(SpanKind::Client)
            .attribute("k", 5)
            .link(remote(true))
            .start();
        span.end();
        let spans = sink.spans();
        let data = spans.first().unwrap();
        assert_eq!(data.kind(), SpanKind::Client);
        assert_eq!(data.name(), "work");
        assert_eq!(data.attributes().get("k"), Some(&Value::Int(5)));
        assert_eq!(data.links().len(), 1);
    }

    #[test]
    fn spans_of_one_tracer_share_the_resource_and_scope() {
        let (tracer, sink) = tracer();
        tracer.span("a").start().end();
        tracer.clone().span("b").start().end();
        let spans = sink.spans();
        let (a, b) = (spans.first().unwrap(), spans.get(1).unwrap());
        assert!(Arc::ptr_eq(a.shared_resource(), b.shared_resource()));
        assert!(Arc::ptr_eq(a.shared_scope_name(), b.shared_scope_name()));
        assert!(Arc::ptr_eq(a.shared_resource(), &tracer.inner.resource));
        assert_eq!(a.scope_name(), "test.scope");
    }

    #[test]
    fn tracer_is_send_sync_and_clone() {
        fn check<T: Send + Sync + Clone>() {}
        check::<Tracer>();
        fn send<T: Send>() {}
        send::<SpanBuilder>();
        let (tracer, _) = tracer();
        assert!(format!("{:?}", tracer.clone()).contains("test.scope"));
        let builder = tracer
            .span("n")
            .attribute("secret", "sk-abcdefghijklmnopqrstuvwx");
        assert!(!format!("{builder:?}").contains("sk-"));
    }
}
