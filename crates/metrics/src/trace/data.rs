//! Span data model: the finished-span record handed to span exporters, and its limits.
//!
//! Every type is plain data. Time is a caller-supplied count of nanoseconds since the Unix epoch,
//! so building a span reads no clock. `Debug` prints names, identifiers and counts, never
//! attribute values or the status description.

use std::fmt;
use std::sync::Arc;

use crate::attributes::{AttributeLimits, Attributes};
use crate::context::SpanContext;
use crate::error::TelemetryError;
use crate::ids::SpanId;
use crate::resource::Resource;

/// Longest status description kept, in bytes.
pub const MAX_STATUS_DESCRIPTION_LEN: usize = 256;

/// The role a span plays in a trace (OpenTelemetry `SpanKind`).
///
/// # Examples
///
/// ```
/// use pawells_metrics::SpanKind;
///
/// assert_eq!(SpanKind::default(), SpanKind::Internal);
/// assert_eq!(SpanKind::Server.name(), "server");
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SpanKind {
    /// Work inside one process.
    #[default]
    Internal,
    /// Handling of a remote request.
    Server,
    /// A request to a remote service.
    Client,
    /// Hand-off of a message to a broker or queue.
    Producer,
    /// Handling of a message from a broker or queue.
    Consumer,
}

impl SpanKind {
    /// The lowercase name of the kind.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Server => "server",
            Self::Client => "client",
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }
}

/// The outcome of a span.
///
/// `Debug` prints the variant only, never the description.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Status;
///
/// let status = Status::error(Some("timed out"));
/// assert_eq!(status.description(), Some("timed out"));
/// assert!(status.is_error());
/// assert_eq!(Status::default(), Status::Unset);
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// No outcome was set.
    #[default]
    Unset,
    /// The operation completed.
    Ok,
    /// The operation failed, with an optional short description.
    Error(Option<String>),
}

impl Status {
    /// An error status. A description longer than [`MAX_STATUS_DESCRIPTION_LEN`] bytes is cut at
    /// a character boundary.
    pub fn error(description: Option<impl Into<String>>) -> Self {
        Self::Error(description.map(|text| bounded(text.into())))
    }

    /// The description of an error status.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        match self {
            Self::Error(Some(text)) => Some(text),
            _ => None,
        }
    }

    /// True for [`Status::Error`].
    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }
}

impl fmt::Debug for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => f.write_str("Unset"),
            Self::Ok => f.write_str("Ok"),
            Self::Error(_) => f.write_str("Error"),
        }
    }
}

fn bounded(mut text: String) -> String {
    if text.len() > MAX_STATUS_DESCRIPTION_LEN {
        let mut cut = MAX_STATUS_DESCRIPTION_LEN;
        while !text.is_char_boundary(cut) {
            cut = cut.saturating_sub(1);
        }
        text.truncate(cut);
    }
    text
}

/// A timestamped event inside a span.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, SpanEvent};
///
/// let event = SpanEvent::new("retry", 42, Attributes::new());
/// assert_eq!(event.name(), "retry");
/// assert_eq!(event.time_unix_nanos(), 42);
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanEvent {
    name: String,
    time_unix_nanos: u64,
    attributes: Attributes,
    dropped_attributes_count: u32,
}

impl SpanEvent {
    /// An event with no dropped attributes.
    pub fn new(name: impl Into<String>, time_unix_nanos: u64, attributes: Attributes) -> Self {
        Self {
            name: name.into(),
            time_unix_nanos,
            attributes,
            dropped_attributes_count: 0,
        }
    }

    /// Cuts the attributes to `limits.max_event_attributes()` and counts the excess.
    #[must_use]
    pub fn limited(mut self, limits: &SpanLimits) -> Self {
        let (attributes, dropped) = cut_attributes(&self.attributes, limits.max_event_attributes);
        self.attributes = attributes;
        self.dropped_attributes_count = self.dropped_attributes_count.saturating_add(dropped);
        self
    }

    /// Sets the dropped-attribute count.
    #[must_use]
    pub fn with_dropped_attributes_count(mut self, count: u32) -> Self {
        self.dropped_attributes_count = count;
        self
    }

    /// The event name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// When the event happened, in nanoseconds since the Unix epoch.
    #[must_use]
    pub fn time_unix_nanos(&self) -> u64 {
        self.time_unix_nanos
    }

    /// The event attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// Attributes dropped because of a limit.
    #[must_use]
    pub fn dropped_attributes_count(&self) -> u32 {
        self.dropped_attributes_count
    }
}

impl fmt::Debug for SpanEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanEvent")
            .field("name", &self.name)
            .field("time_unix_nanos", &self.time_unix_nanos)
            .field("attributes", &self.attributes.len())
            .field("dropped_attributes_count", &self.dropped_attributes_count)
            .finish()
    }
}

/// A link from a span to a span of another (or the same) trace.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, SpanContext, SpanId, SpanLink, TraceId};
///
/// let cx = SpanContext::new(
///     TraceId::from_bytes([1; 16]).unwrap(),
///     SpanId::from_bytes([2; 8]).unwrap(),
///     true,
/// );
/// let link = SpanLink::new(cx.clone(), Attributes::new());
/// assert_eq!(link.context(), &cx);
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanLink {
    context: SpanContext,
    attributes: Attributes,
    dropped_attributes_count: u32,
}

impl SpanLink {
    /// A link with no dropped attributes.
    pub fn new(context: SpanContext, attributes: Attributes) -> Self {
        Self {
            context,
            attributes,
            dropped_attributes_count: 0,
        }
    }

    /// Cuts the attributes to `limits.max_event_attributes()` and counts the excess.
    #[must_use]
    pub fn limited(mut self, limits: &SpanLimits) -> Self {
        let (attributes, dropped) = cut_attributes(&self.attributes, limits.max_event_attributes);
        self.attributes = attributes;
        self.dropped_attributes_count = self.dropped_attributes_count.saturating_add(dropped);
        self
    }

    /// Sets the dropped-attribute count.
    #[must_use]
    pub fn with_dropped_attributes_count(mut self, count: u32) -> Self {
        self.dropped_attributes_count = count;
        self
    }

    /// The linked span.
    #[must_use]
    pub fn context(&self) -> &SpanContext {
        &self.context
    }

    /// The link attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    /// Attributes dropped because of a limit.
    #[must_use]
    pub fn dropped_attributes_count(&self) -> u32 {
        self.dropped_attributes_count
    }
}

impl fmt::Debug for SpanLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanLink")
            .field("trace_id", &self.context.trace_id)
            .field("span_id", &self.context.span_id)
            .field("attributes", &self.attributes.len())
            .field("dropped_attributes_count", &self.dropped_attributes_count)
            .finish()
    }
}

fn cut_attributes(attributes: &Attributes, max: usize) -> (Attributes, u32) {
    if attributes.len() <= max {
        return (attributes.clone(), 0);
    }
    let limits = AttributeLimits {
        max_attributes: max,
        ..AttributeLimits::default()
    };
    let (kept, report) = attributes.limited(&limits);
    (kept, u32::try_from(report.attributes).unwrap_or(u32::MAX))
}

/// Per-span size limits.
///
/// Defaults are 128 attributes, 128 events, 128 links and 32 attributes per event or link. Every
/// limit is at least 1.
///
/// # Examples
///
/// ```
/// use pawells_metrics::SpanLimits;
///
/// let limits = SpanLimits::default().with_max_events(8)?;
/// assert_eq!(limits.max_events(), 8);
/// assert_eq!(limits.max_attributes(), 128);
/// assert!(SpanLimits::default().with_max_links(0).is_err());
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanLimits {
    max_attributes: usize,
    max_events: usize,
    max_links: usize,
    max_event_attributes: usize,
}

impl Default for SpanLimits {
    fn default() -> Self {
        Self {
            max_attributes: 128,
            max_events: 128,
            max_links: 128,
            max_event_attributes: 32,
        }
    }
}

impl SpanLimits {
    /// Sets the most attributes per span.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] for zero.
    pub fn with_max_attributes(mut self, max: usize) -> Result<Self, TelemetryError> {
        self.max_attributes = nonzero(max)?;
        Ok(self)
    }

    /// Sets the most events per span.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] for zero.
    pub fn with_max_events(mut self, max: usize) -> Result<Self, TelemetryError> {
        self.max_events = nonzero(max)?;
        Ok(self)
    }

    /// Sets the most links per span.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] for zero.
    pub fn with_max_links(mut self, max: usize) -> Result<Self, TelemetryError> {
        self.max_links = nonzero(max)?;
        Ok(self)
    }

    /// Sets the most attributes per event and per link.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] for zero.
    pub fn with_max_event_attributes(mut self, max: usize) -> Result<Self, TelemetryError> {
        self.max_event_attributes = nonzero(max)?;
        Ok(self)
    }

    /// Most attributes per span.
    #[must_use]
    pub const fn max_attributes(&self) -> usize {
        self.max_attributes
    }

    /// Most events per span.
    #[must_use]
    pub const fn max_events(&self) -> usize {
        self.max_events
    }

    /// Most links per span.
    #[must_use]
    pub const fn max_links(&self) -> usize {
        self.max_links
    }

    /// Most attributes per event and per link.
    #[must_use]
    pub const fn max_event_attributes(&self) -> usize {
        self.max_event_attributes
    }
}

fn nonzero(max: usize) -> Result<usize, TelemetryError> {
    if max == 0 {
        Err(TelemetryError::Config)
    } else {
        Ok(max)
    }
}

/// A finished span, as handed to a span exporter.
///
/// Built with [`SpanData::new`] and the `with_*` methods; [`SpanData::limited`] applies a
/// [`SpanLimits`]. `Debug` prints names, identifiers and counts only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Resource, SpanContext, SpanData, SpanId, SpanKind, Status, TraceId};
///
/// let cx = SpanContext::new(
///     TraceId::from_bytes([1; 16]).unwrap(),
///     SpanId::from_bytes([2; 8]).unwrap(),
///     true,
/// );
/// let span = SpanData::new("my.crate", cx, "work", SpanKind::Internal, 10, 20, Resource::builder("svc").build()?)
///     .with_status(Status::Ok);
/// assert_eq!(span.name(), "work");
/// assert_eq!(span.end_unix_nanos(), 20);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanData {
    inner: Arc<SpanFields>,
}

/// The fields of a [`SpanData`], shared by every clone.
#[derive(Clone, PartialEq, Eq)]
struct SpanFields {
    scope_name: Arc<str>,
    context: SpanContext,
    parent_span_id: Option<SpanId>,
    name: String,
    kind: SpanKind,
    start_unix_nanos: u64,
    end_unix_nanos: u64,
    attributes: Attributes,
    events: Vec<SpanEvent>,
    links: Vec<SpanLink>,
    status: Status,
    resource: Arc<Resource>,
    dropped_attributes_count: u32,
    dropped_events_count: u32,
    dropped_links_count: u32,
}

impl SpanData {
    /// A span with no parent, attributes, events or links and an unset status.
    ///
    /// The scope name and the resource are held behind an [`Arc`]: pass an `Arc` that other spans
    /// share (as the tracer does) and the span shares it instead of copying it. A `&str`,
    /// `String` or `Resource` is moved into a new `Arc`.
    pub fn new(
        scope_name: impl Into<Arc<str>>,
        context: SpanContext,
        name: impl Into<String>,
        kind: SpanKind,
        start_unix_nanos: u64,
        end_unix_nanos: u64,
        resource: impl Into<Arc<Resource>>,
    ) -> Self {
        let fields = SpanFields {
            scope_name: scope_name.into(),
            context,
            parent_span_id: None,
            name: name.into(),
            kind,
            start_unix_nanos,
            end_unix_nanos,
            attributes: Attributes::new(),
            events: Vec::new(),
            links: Vec::new(),
            status: Status::Unset,
            resource: resource.into(),
            dropped_attributes_count: 0,
            dropped_events_count: 0,
            dropped_links_count: 0,
        };
        Self {
            inner: Arc::new(fields),
        }
    }

    /// The fields for a `with_*` change; copies them only when another clone shares them.
    fn fields_mut(&mut self) -> &mut SpanFields {
        Arc::make_mut(&mut self.inner)
    }

    /// Whether `a` and `b` are clones of one span, sharing their fields (no field was copied
    /// between them). Equal spans built separately are `==` but not `ptr_eq`.
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.inner, &b.inner)
    }

    /// The instrumentation scope name as the shared `Arc`; spans of one tracer share one.
    #[must_use]
    pub fn shared_scope_name(&self) -> &Arc<str> {
        &self.inner.scope_name
    }

    /// The emitting resource as the shared `Arc`; spans of one tracer share one.
    #[must_use]
    pub fn shared_resource(&self) -> &Arc<Resource> {
        &self.inner.resource
    }

    /// Sets the parent span id.
    #[must_use]
    pub fn with_parent_span_id(mut self, parent: Option<SpanId>) -> Self {
        let fields = self.fields_mut();
        fields.parent_span_id = parent;
        self
    }

    /// Sets the attributes.
    #[must_use]
    pub fn with_attributes(mut self, attributes: Attributes) -> Self {
        let fields = self.fields_mut();
        fields.attributes = attributes;
        self
    }

    /// Sets the events, keeping their order.
    #[must_use]
    pub fn with_events(mut self, events: Vec<SpanEvent>) -> Self {
        let fields = self.fields_mut();
        fields.events = events;
        self
    }

    /// Sets the links, keeping their order.
    #[must_use]
    pub fn with_links(mut self, links: Vec<SpanLink>) -> Self {
        let fields = self.fields_mut();
        fields.links = links;
        self
    }

    /// Sets the status.
    #[must_use]
    pub fn with_status(mut self, status: Status) -> Self {
        let fields = self.fields_mut();
        fields.status = status;
        self
    }

    /// Sets the three dropped counts (attributes, events, links).
    #[must_use]
    pub fn with_dropped_counts(mut self, attributes: u32, events: u32, links: u32) -> Self {
        let fields = self.fields_mut();
        fields.dropped_attributes_count = attributes;
        fields.dropped_events_count = events;
        fields.dropped_links_count = links;
        self
    }

    /// Applies `limits`: keeps the first events and links up to the limit, cuts each event and
    /// link to its attribute limit and the span attributes to theirs, and adds every cut item to
    /// the matching `dropped_*_count`.
    #[must_use]
    pub fn limited(mut self, limits: &SpanLimits) -> Self {
        let fields = self.fields_mut();
        let (attributes, dropped) = cut_attributes(&fields.attributes, limits.max_attributes);
        fields.attributes = attributes;
        fields.dropped_attributes_count = fields.dropped_attributes_count.saturating_add(dropped);

        let dropped = fields.events.len().saturating_sub(limits.max_events);
        fields.events.truncate(limits.max_events);
        fields.events = std::mem::take(&mut fields.events)
            .into_iter()
            .map(|event| event.limited(limits))
            .collect();
        fields.dropped_events_count = fields
            .dropped_events_count
            .saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));

        let dropped = fields.links.len().saturating_sub(limits.max_links);
        fields.links.truncate(limits.max_links);
        fields.links = std::mem::take(&mut fields.links)
            .into_iter()
            .map(|link| link.limited(limits))
            .collect();
        fields.dropped_links_count = fields
            .dropped_links_count
            .saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));
        self
    }

    /// The instrumentation scope that produced the span.
    #[must_use]
    pub fn scope_name(&self) -> &str {
        &self.inner.scope_name
    }

    /// The span's own context.
    #[must_use]
    pub fn context(&self) -> &SpanContext {
        &self.inner.context
    }

    /// The parent span id, if any.
    #[must_use]
    pub fn parent_span_id(&self) -> Option<SpanId> {
        self.inner.parent_span_id
    }

    /// The span name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The span kind.
    #[must_use]
    pub fn kind(&self) -> SpanKind {
        self.inner.kind
    }

    /// Start time in nanoseconds since the Unix epoch.
    #[must_use]
    pub fn start_unix_nanos(&self) -> u64 {
        self.inner.start_unix_nanos
    }

    /// End time in nanoseconds since the Unix epoch.
    #[must_use]
    pub fn end_unix_nanos(&self) -> u64 {
        self.inner.end_unix_nanos
    }

    /// The span attributes.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.inner.attributes
    }

    /// The events, in the order they were set.
    #[must_use]
    pub fn events(&self) -> &[SpanEvent] {
        &self.inner.events
    }

    /// The links, in the order they were set.
    #[must_use]
    pub fn links(&self) -> &[SpanLink] {
        &self.inner.links
    }

    /// The status.
    #[must_use]
    pub fn status(&self) -> &Status {
        &self.inner.status
    }

    /// The emitting resource.
    #[must_use]
    pub fn resource(&self) -> &Resource {
        &self.inner.resource
    }

    /// Attributes dropped because of a limit.
    #[must_use]
    pub fn dropped_attributes_count(&self) -> u32 {
        self.inner.dropped_attributes_count
    }

    /// Events dropped because of a limit.
    #[must_use]
    pub fn dropped_events_count(&self) -> u32 {
        self.inner.dropped_events_count
    }

    /// Links dropped because of a limit.
    #[must_use]
    pub fn dropped_links_count(&self) -> u32 {
        self.inner.dropped_links_count
    }
}

impl fmt::Debug for SpanData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanData")
            .field("scope_name", &self.inner.scope_name)
            .field("name", &self.inner.name)
            .field("kind", &self.inner.kind)
            .field("trace_id", &self.inner.context.trace_id)
            .field("span_id", &self.inner.context.span_id)
            .field("parent_span_id", &self.inner.parent_span_id)
            .field("start_unix_nanos", &self.inner.start_unix_nanos)
            .field("end_unix_nanos", &self.inner.end_unix_nanos)
            .field("status", &self.inner.status)
            .field("attributes", &self.inner.attributes.len())
            .field("events", &self.inner.events.len())
            .field("links", &self.inner.links.len())
            .field(
                "dropped_attributes_count",
                &self.inner.dropped_attributes_count,
            )
            .field("dropped_events_count", &self.inner.dropped_events_count)
            .field("dropped_links_count", &self.inner.dropped_links_count)
            .finish()
    }
}
