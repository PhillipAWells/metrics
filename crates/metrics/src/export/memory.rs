//! In-memory exporter (feature `testing`).
//!
//! Keeps the most recent snapshots for assertions. It does not redact: snapshots are stored as
//! received.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{ExportError, MetricExporter};
use crate::MetricSnapshot;

#[derive(Default)]
struct State {
    snapshots: VecDeque<MetricSnapshot>,
    failures: VecDeque<ExportError>,
    exported: u64,
    dropped: u64,
    shut_down: bool,
}

/// A bounded in-memory [`MetricExporter`] for tests.
///
/// Holds at most `capacity` snapshots (default [`Self::DEFAULT_CAPACITY`]); when full, the oldest
/// is dropped and counted. After [`shutdown`](MetricExporter::shutdown), `export` and
/// `force_flush` return [`ExportError::Shutdown`]; `shutdown` itself is idempotent. A poisoned
/// lock is recovered. `Debug` prints counts only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{InMemoryMetricExporter, MetricExporter, MetricSnapshot, Resource};
///
/// let exporter = InMemoryMetricExporter::new();
/// let snapshot = MetricSnapshot::new(Resource::builder("svc").build()?, Vec::new());
/// exporter.export(&snapshot)?;
/// assert_eq!(exporter.snapshots().len(), 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct InMemoryMetricExporter {
    capacity: usize,
    state: Mutex<State>,
}

impl InMemoryMetricExporter {
    /// The snapshot capacity of [`InMemoryMetricExporter::new`].
    pub const DEFAULT_CAPACITY: usize = 1024;

    /// An exporter with the default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// An exporter that keeps at most `capacity` snapshots; zero is treated as one.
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

    /// Clones of the retained snapshots, oldest first.
    #[must_use]
    pub fn snapshots(&self) -> Vec<MetricSnapshot> {
        self.lock().snapshots.iter().cloned().collect()
    }

    /// Removes and returns the retained snapshots, oldest first.
    pub fn take_snapshots(&self) -> Vec<MetricSnapshot> {
        self.lock().snapshots.drain(..).collect()
    }

    /// Snapshots accepted so far (including ones since evicted).
    #[must_use]
    pub fn exported_count(&self) -> u64 {
        self.lock().exported
    }

    /// Snapshots evicted for capacity or rejected by a scripted failure.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.lock().dropped
    }

    /// Whether [`shutdown`](MetricExporter::shutdown) was called.
    #[must_use]
    pub fn is_shut_down(&self) -> bool {
        self.lock().shut_down
    }

    /// Queues one scripted failure: the next `export` call returns `error` and drops its
    /// snapshot. Failures are consumed in the order they were queued.
    pub fn fail_with(&self, error: ExportError) {
        self.lock().failures.push_back(error);
    }
}

impl Default for InMemoryMetricExporter {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricExporter for InMemoryMetricExporter {
    fn export(&self, snapshot: &MetricSnapshot) -> Result<(), ExportError> {
        let mut state = self.lock();
        if state.shut_down {
            return Err(ExportError::Shutdown);
        }
        if let Some(error) = state.failures.pop_front() {
            state.dropped = state.dropped.saturating_add(1);
            return Err(error);
        }
        while state.snapshots.len() >= self.capacity {
            state.snapshots.pop_front();
            state.dropped = state.dropped.saturating_add(1);
        }
        state.snapshots.push_back(snapshot.clone());
        state.exported = state.exported.saturating_add(1);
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
        "in_memory"
    }
}

impl fmt::Debug for InMemoryMetricExporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("InMemoryMetricExporter")
            .field("capacity", &self.capacity)
            .field("retained", &state.snapshots.len())
            .field("exported", &state.exported)
            .field("dropped", &state.dropped)
            .field("shut_down", &state.shut_down)
            .finish()
    }
}
