//! Span context and the ambient context stack.
//!
//! A [`SpanContext`] names one span of one trace. A [`Context`] is an immutable value that holds an
//! optional `SpanContext`. The ambient context is a per-thread stack: [`Context::attach`] pushes a
//! context and returns a [`ContextGuard`] that removes it again, and [`in_context`] wraps a future
//! so that its context is current during every poll. The stack is a `thread_local!`, which also
//! works on `wasm32-unknown-unknown` (one thread, one stack).

use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use crate::error::TelemetryError;
use crate::ids::{SpanId, TraceId};

/// The most members a [`TraceState`] holds.
pub const MAX_TRACE_STATE_MEMBERS: usize = 32;

/// The most bytes a [`TraceState`] takes in its header form (`key=value,key=value`).
pub const MAX_TRACE_STATE_BYTES: usize = 512;

const MAX_SIMPLE_KEY: usize = 256;
const MAX_TENANT_KEY: usize = 241;
const MAX_SYSTEM_KEY: usize = 14;
const MAX_VALUE: usize = 256;

fn is_key_char(c: char) -> bool {
    matches!(c, 'a'..='z' | '0'..='9' | '_' | '-' | '*' | '/')
}

fn is_simple_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some('a'..='z')) && key.len() <= MAX_SIMPLE_KEY && chars.all(is_key_char)
}

fn is_multi_key(key: &str) -> bool {
    let Some((tenant, system)) = key.split_once('@') else {
        return false;
    };
    let mut tenant_chars = tenant.chars();
    let mut system_chars = system.chars();
    matches!(tenant_chars.next(), Some('a'..='z' | '0'..='9'))
        && tenant.len() <= MAX_TENANT_KEY
        && tenant_chars.all(is_key_char)
        && matches!(system_chars.next(), Some('a'..='z'))
        && system.len() <= MAX_SYSTEM_KEY
        && system_chars.all(is_key_char)
}

/// The W3C `tracestate` list: vendor-specific key and value pairs that travel with a trace.
///
/// Keys and values follow the W3C Trace Context grammar, checked at construction. A list holds at
/// most [`MAX_TRACE_STATE_MEMBERS`] members and [`MAX_TRACE_STATE_BYTES`] bytes in header form.
/// Cloning is a reference-count increment. `Debug` prints the member count only because values
/// are vendor data.
///
/// # Examples
///
/// ```
/// use pawells_metrics::TraceState;
///
/// let state = TraceState::from_members([("vendor", "opaque"), ("tenant@sys", "1")])?;
/// assert_eq!(state.get("vendor"), Some("opaque"));
/// assert_eq!(state.to_string(), "vendor=opaque,tenant@sys=1");
/// assert!(TraceState::from_members([("Bad", "x")]).is_err());
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct TraceState {
    members: Option<Arc<[(String, String)]>>,
}

impl TraceState {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `key` matches the W3C key grammar (simple or `tenant@system` form).
    pub fn is_valid_key(key: &str) -> bool {
        is_simple_key(key) || is_multi_key(key)
    }

    /// Whether `value` matches the W3C value grammar: 1 to 256 printable ASCII characters
    /// without `,` or `=`, and not ending in a space.
    pub fn is_valid_value(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= MAX_VALUE
            && value
                .bytes()
                .all(|b| (0x20..=0x7e).contains(&b) && b != b',' && b != b'=')
            && !value.ends_with(' ')
    }

    /// Builds a list from `members`, keeping their order.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::InvalidLabel`] for a key or value that breaks the grammar or a repeated
    /// key, and [`TelemetryError::LimitExceeded`] for more than [`MAX_TRACE_STATE_MEMBERS`]
    /// members or more than [`MAX_TRACE_STATE_BYTES`] bytes in header form. The input is never
    /// echoed.
    pub fn from_members<K, V, I>(members: I) -> Result<Self, TelemetryError>
    where
        K: AsRef<str>,
        V: AsRef<str>,
        I: IntoIterator<Item = (K, V)>,
    {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut bytes = 0usize;
        for (key, value) in members {
            let (key, value) = (key.as_ref(), value.as_ref());
            if out.len() >= MAX_TRACE_STATE_MEMBERS {
                return Err(TelemetryError::LimitExceeded);
            }
            if !Self::is_valid_key(key) || !Self::is_valid_value(value) {
                return Err(TelemetryError::InvalidLabel);
            }
            if out.iter().any(|(k, _)| k == key) {
                return Err(TelemetryError::InvalidLabel);
            }
            let separator = usize::from(!out.is_empty());
            bytes = bytes
                .saturating_add(separator)
                .saturating_add(key.len())
                .saturating_add(1)
                .saturating_add(value.len());
            if bytes > MAX_TRACE_STATE_BYTES {
                return Err(TelemetryError::LimitExceeded);
            }
            out.push((key.to_owned(), value.to_owned()));
        }
        Ok(Self {
            members: if out.is_empty() {
                None
            } else {
                Some(out.into())
            },
        })
    }

    /// The number of members.
    pub fn len(&self) -> usize {
        self.members.as_deref().map_or(0, <[_]>::len)
    }

    /// Whether the list has no members.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value for `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    /// The members in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.members
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The length in bytes of the header form.
    pub fn encoded_len(&self) -> usize {
        let members = self.len();
        self.iter()
            .map(|(k, v)| k.len().saturating_add(1).saturating_add(v.len()))
            .fold(members.saturating_sub(1), usize::saturating_add)
    }
}

impl fmt::Display for TraceState {
    /// The header form: `key=value` pairs joined by commas.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, (key, value)) in self.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            write!(f, "{key}={value}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for TraceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceState")
            .field("members", &self.len())
            .finish()
    }
}

/// Identifies one span of one trace.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{SpanContext, SpanId, TraceId};
///
/// let trace = TraceId::from_bytes([1; 16]).unwrap();
/// let span = SpanId::from_bytes([2; 8]).unwrap();
/// let cx = SpanContext::new(trace, span, true).with_remote(true);
/// assert!(cx.sampled && cx.remote);
/// assert!(cx.tracestate.is_empty());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanContext {
    /// The trace the span belongs to.
    pub trace_id: TraceId,
    /// The span itself.
    pub span_id: SpanId,
    /// Whether the trace is sampled.
    pub sampled: bool,
    /// Whether the context came from another process.
    pub remote: bool,
    /// The W3C `tracestate` list.
    pub tracestate: TraceState,
}

impl SpanContext {
    /// A local context with an empty `tracestate`.
    pub fn new(trace_id: TraceId, span_id: SpanId, sampled: bool) -> Self {
        Self {
            trace_id,
            span_id,
            sampled,
            remote: false,
            tracestate: TraceState::new(),
        }
    }

    /// Sets whether the context came from another process.
    #[must_use]
    pub fn with_remote(mut self, remote: bool) -> Self {
        self.remote = remote;
        self
    }

    /// Sets the `tracestate` list.
    #[must_use]
    pub fn with_tracestate(mut self, tracestate: TraceState) -> Self {
        self.tracestate = tracestate;
        self
    }
}

/// An immutable carrier of an optional [`SpanContext`].
///
/// [`Context::current`] reads the ambient context of the calling thread; it never allocates.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Context, SpanContext, SpanId, TraceId};
///
/// let trace = TraceId::from_bytes([1; 16]).unwrap();
/// let span = SpanId::from_bytes([2; 8]).unwrap();
/// let cx = Context::with_span(SpanContext::new(trace, span, true));
/// assert!(Context::current().span_context().is_none());
/// {
///     let _guard = cx.clone().attach();
///     assert_eq!(Context::current(), cx);
/// }
/// assert!(Context::current().span_context().is_none());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    span: Option<SpanContext>,
}

impl Context {
    /// A context without a span.
    pub fn empty() -> Self {
        Self::default()
    }

    /// A context holding `span`.
    pub fn with_span(span: SpanContext) -> Self {
        Self { span: Some(span) }
    }

    /// The span, if any.
    pub fn span_context(&self) -> Option<&SpanContext> {
        self.span.as_ref()
    }

    /// The ambient context of this thread, or an empty one when none is attached.
    pub fn current() -> Self {
        STACK
            .try_with(|stack| {
                stack
                    .try_borrow()
                    .ok()
                    .and_then(|stack| stack.last().map(|(_, cx)| cx.clone()))
            })
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Makes this context the ambient one until the returned guard drops.
    pub fn attach(self) -> ContextGuard {
        let token = NEXT_TOKEN
            .try_with(|next| {
                let token = next.get();
                next.set(token.wrapping_add(1).max(1));
                token
            })
            .unwrap_or(0);
        if token == 0 {
            // No token can be issued (thread teardown): push nothing and return an inert guard.
            return ContextGuard {
                token: 0,
                _not_send: PhantomData,
            };
        }
        let pushed = STACK
            .try_with(|stack| match stack.try_borrow_mut() {
                Ok(mut stack) => {
                    stack.push((token, self));
                    true
                }
                Err(_) => false,
            })
            .unwrap_or(false);
        ContextGuard {
            token: if pushed { token } else { 0 },
            _not_send: PhantomData,
        }
    }
}

thread_local! {
    static STACK: RefCell<Vec<(u64, Context)>> = const { RefCell::new(Vec::new()) };
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
}

/// Restores the previous ambient context when dropped.
///
/// The guard is `!Send`: it belongs to the thread whose stack it changed. Guards may drop in any
/// order; each removes exactly its own entry, so the stack never underflows or panics.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pawells_metrics::ContextGuard>();
/// ```
#[must_use = "the context is detached as soon as the guard is dropped"]
pub struct ContextGuard {
    token: u64,
    _not_send: PhantomData<*const ()>,
}

impl fmt::Debug for ContextGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextGuard").finish_non_exhaustive()
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        if self.token == 0 {
            return;
        }
        let token = self.token;
        // A failed access (thread teardown, re-entrant drop) leaves the stack to be freed with
        // the thread.
        let _ = STACK.try_with(|stack| {
            if let Ok(mut stack) = stack.try_borrow_mut()
                && let Some(position) = stack.iter().rposition(|(t, _)| *t == token)
            {
                stack.remove(position);
            }
        });
    }
}

/// Runs `future` with `cx` as the ambient context during every poll.
///
/// The context is attached before each poll and detached after it, also when the poll unwinds.
/// The future is boxed once, when this function is called.
///
/// # Examples
///
/// ```
/// use pawells_core::testing::block_on;
/// use pawells_metrics::{Context, SpanContext, SpanId, TraceId, in_context};
///
/// let trace = TraceId::from_bytes([1; 16]).unwrap();
/// let span = SpanId::from_bytes([2; 8]).unwrap();
/// let cx = Context::with_span(SpanContext::new(trace, span, true));
/// let seen = block_on(in_context(cx.clone(), async { Context::current() }));
/// assert_eq!(seen, cx);
/// assert!(Context::current().span_context().is_none());
/// ```
pub fn in_context<F: Future>(cx: Context, future: F) -> InContext<F> {
    InContext {
        cx,
        future: Box::pin(future),
    }
}

/// A future that polls its inner future with a fixed ambient context. Made by [`in_context`].
///
/// It is `Send` when the inner future is `Send`.
pub struct InContext<F> {
    cx: Context,
    future: Pin<Box<F>>,
}

impl<F> fmt::Debug for InContext<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InContext").finish_non_exhaustive()
    }
}

impl<F: Future> Future for InContext<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, task: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _guard = this.cx.clone().attach();
        this.future.as_mut().poll(task)
    }
}
