//! In-memory span exporter (feature `testing`).
//!
//! Keeps the most recent spans for assertions. It does not redact: spans are stored as received.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{ExportError, ExporterStats, SpanExporter};
use crate::SpanData;

#[derive(Default)]
struct State {
    spans: VecDeque<SpanData>,
    failures: VecDeque<ExportError>,
    exported: u64,
    dropped: u64,
    failed: u64,
    shut_down: bool,
}

/// A bounded in-memory [`SpanExporter`] for tests.
///
/// Holds at most `capacity` spans (default [`Self::DEFAULT_CAPACITY`]); when full, the oldest is
/// dropped and counted. A scripted failure from [`fail_with`](Self::fail_with) rejects one whole
/// batch and stores nothing. After [`shutdown`](SpanExporter::shutdown), `export` and
/// `force_flush` return [`ExportError::Shutdown`]; `shutdown` itself is idempotent. Spans are
/// stored as received, without redaction. A poisoned lock is recovered. `Debug` prints counts
/// only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{
///     InMemorySpanExporter, Resource, SpanContext, SpanData, SpanExporter, SpanId, SpanKind,
///     TraceId,
/// };
///
/// let exporter = InMemorySpanExporter::new();
/// let cx = SpanContext::new(
///     TraceId::from_bytes([1; 16]).unwrap(),
///     SpanId::from_bytes([2; 8]).unwrap(),
///     true,
/// );
/// let span = SpanData::new("scope", cx, "work", SpanKind::Internal, 1, 2, Resource::builder("svc").build()?);
/// exporter.export(&[span])?;
/// assert_eq!(exporter.spans().len(), 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct InMemorySpanExporter {
    capacity: usize,
    state: Mutex<State>,
}

impl InMemorySpanExporter {
    /// The span capacity of [`InMemorySpanExporter::new`].
    pub const DEFAULT_CAPACITY: usize = 1024;

    /// An exporter with the default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// An exporter that keeps at most `capacity` spans; zero is treated as one.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clones of the retained spans, oldest first.
    #[must_use]
    pub fn spans(&self) -> Vec<SpanData> {
        self.lock().spans.iter().cloned().collect()
    }

    /// Removes and returns the retained spans, oldest first.
    pub fn take_spans(&self) -> Vec<SpanData> {
        self.lock().spans.drain(..).collect()
    }

    /// Spans accepted so far (including ones since evicted).
    #[must_use]
    pub fn exported_count(&self) -> u64 {
        self.lock().exported
    }

    /// Spans evicted for capacity.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.lock().dropped
    }

    /// Whether [`shutdown`](SpanExporter::shutdown) was called.
    #[must_use]
    pub fn is_shut_down(&self) -> bool {
        self.lock().shut_down
    }

    /// Queues one scripted failure: the next `export` call returns `error` and stores nothing.
    /// Failures are consumed in the order they were queued.
    pub fn fail_with(&self, error: ExportError) {
        self.lock().failures.push_back(error);
    }
}

impl Default for InMemorySpanExporter {
    fn default() -> Self {
        Self::new()
    }
}

/// The length of a slice as `u64`, saturating.
fn count(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

impl SpanExporter for InMemorySpanExporter {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        let mut state = self.lock();
        if state.shut_down {
            return Err(ExportError::Shutdown);
        }
        if let Some(error) = state.failures.pop_front() {
            state.failed = state.failed.saturating_add(count(spans.len()));
            return Err(error);
        }
        for span in spans {
            while state.spans.len() >= self.capacity {
                state.spans.pop_front();
                state.dropped = state.dropped.saturating_add(1);
            }
            state.spans.push_back(span.clone());
            state.exported = state.exported.saturating_add(1);
        }
        Ok(())
    }

    fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
        if self.lock().shut_down {
            return Err(ExportError::Shutdown);
        }
        Ok(())
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
        self.lock().shut_down = true;
        Ok(())
    }

    fn name(&self) -> &str {
        "in_memory_span"
    }

    fn stats(&self) -> ExporterStats {
        let state = self.lock();
        ExporterStats::new(state.exported, state.dropped, state.failed)
    }
}

impl fmt::Debug for InMemorySpanExporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("InMemorySpanExporter")
            .field("capacity", &self.capacity)
            .field("retained", &state.spans.len())
            .field("exported", &state.exported)
            .field("dropped", &state.dropped)
            .field("failed", &state.failed)
            .field("shut_down", &state.shut_down)
            .finish()
    }
}
