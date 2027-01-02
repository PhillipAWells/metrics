//! W3C trace context propagation.
//!
//! [`TraceContextPropagator`] writes a [`Context`] into a [`Carrier`] as the `traceparent` and
//! `tracestate` headers and reads it back. Parsing is strict: a malformed `traceparent` yields no
//! context and a malformed `tracestate` is dropped while the `traceparent` is kept. Neither error
//! is reported with the offending text.
//!
//! The `sampled` flag is carried as received. Whether a sampler honours a remote decision
//! (`trust_remote_sampling = false` ignores it) is a sampler policy and is not
//! applied here.

use std::collections::BTreeMap;

use crate::context::{Context, MAX_TRACE_STATE_MEMBERS, SpanContext, TraceState};
use crate::ids::{SpanId, TraceId};

const TRACEPARENT: &str = "traceparent";
const TRACESTATE: &str = "tracestate";
const TRACEPARENT_LEN: usize = 55;
const FLAG_SAMPLED: u8 = 0x01;

/// A map of header names to values that trace context is written to and read from.
///
/// Names are passed in lower case (`traceparent`, `tracestate`); a carrier whose lookup is case
/// sensitive must store them in that form. A carrier holds one value per name.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use pawells_metrics::Carrier;
///
/// let mut headers: BTreeMap<String, String> = BTreeMap::new();
/// headers.set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned());
/// assert!(headers.get("traceparent").is_some());
/// assert!(headers.get("tracestate").is_none());
/// ```
pub trait Carrier {
    /// The value stored under `key`.
    fn get(&self, key: &str) -> Option<&str>;

    /// Stores `value` under `key`, replacing an earlier value.
    fn set(&mut self, key: &str, value: String);
}

impl Carrier for BTreeMap<String, String> {
    fn get(&self, key: &str) -> Option<&str> {
        BTreeMap::get(self, key).map(String::as_str)
    }

    fn set(&mut self, key: &str, value: String) {
        self.insert(key.to_owned(), value);
    }
}

/// Reads and writes the W3C `traceparent` and `tracestate` headers.
///
/// Only version `00` is understood, and the parser accepts nothing but the exact 55-character
/// form with lowercase hex. Of the trace flags only `sampled` (bit 0) is kept; other bits are
/// dropped and written back as zero.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use pawells_metrics::{Carrier, TraceContextPropagator};
///
/// let mut headers: BTreeMap<String, String> = BTreeMap::new();
/// headers.set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned());
/// headers.set("tracestate", "vendor=opaque".to_owned());
///
/// let propagator = TraceContextPropagator::new();
/// let cx = propagator.extract(&headers).expect("valid header");
/// let span = cx.span_context().expect("has a span");
/// assert!(span.remote && span.sampled);
/// assert_eq!(span.tracestate.get("vendor"), Some("opaque"));
///
/// let mut out: BTreeMap<String, String> = BTreeMap::new();
/// propagator.inject(&cx, &mut out);
/// assert_eq!(out, headers);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TraceContextPropagator {
    _private: (),
}

impl TraceContextPropagator {
    /// A propagator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes the span of `cx` into `carrier`: `traceparent` always and `tracestate` when the
    /// list is not empty. A context without a span writes nothing.
    pub fn inject<C: Carrier + ?Sized>(&self, cx: &Context, carrier: &mut C) {
        let Some(span) = cx.span_context() else {
            return;
        };
        let flags = if span.sampled { FLAG_SAMPLED } else { 0 };
        carrier.set(
            TRACEPARENT,
            format!("00-{}-{}-{flags:02x}", span.trace_id, span.span_id),
        );
        if !span.tracestate.is_empty() {
            carrier.set(TRACESTATE, span.tracestate.to_string());
        }
    }

    /// Reads a remote context from `carrier`.
    ///
    /// Returns `None` when `traceparent` is absent or invalid. An invalid `tracestate` is
    /// dropped and the context is returned without it. The result has `remote == true`.
    pub fn extract<C: Carrier + ?Sized>(&self, carrier: &C) -> Option<Context> {
        let (trace_id, span_id, sampled) = parse_traceparent(carrier.get(TRACEPARENT)?)?;
        let tracestate = carrier
            .get(TRACESTATE)
            .and_then(parse_tracestate)
            .unwrap_or_default();
        Some(Context::with_span(
            SpanContext::new(trace_id, span_id, sampled)
                .with_remote(true)
                .with_tracestate(tracestate),
        ))
    }
}

fn parse_flags(text: &str) -> Option<u8> {
    let mut value = 0u8;
    if text.len() != 2 {
        return None;
    }
    for c in text.chars() {
        if !matches!(c, '0'..='9' | 'a'..='f') {
            return None;
        }
        value = value.checked_mul(16)?.checked_add(c.to_digit(16)? as u8)?;
    }
    Some(value)
}

fn parse_traceparent(text: &str) -> Option<(TraceId, SpanId, bool)> {
    if text.len() != TRACEPARENT_LEN {
        return None;
    }
    let mut parts = text.split('-');
    let version = parts.next()?;
    let trace = parts.next()?;
    let span = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() || version != "00" {
        return None;
    }
    let trace_id: TraceId = trace.parse().ok()?;
    let span_id: SpanId = span.parse().ok()?;
    let flags = parse_flags(flags)?;
    Some((trace_id, span_id, flags & FLAG_SAMPLED != 0))
}

fn is_ows(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Parses a `tracestate` header; `None` when any member breaks the grammar or a limit.
fn parse_tracestate(text: &str) -> Option<TraceState> {
    let mut members: Vec<(&str, &str)> = Vec::new();
    for member in text.split(',') {
        let member = member.trim_matches(is_ows);
        if member.is_empty() {
            continue;
        }
        if members.len() >= MAX_TRACE_STATE_MEMBERS {
            return None;
        }
        members.push(member.split_once('=')?);
    }
    TraceState::from_members(members).ok()
}
