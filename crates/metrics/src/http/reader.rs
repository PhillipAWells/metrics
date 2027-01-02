//! The periodic metric reader (feature `http`).
//!
//! One thread named `pawells-metrics-metrics` wakes every interval, collects one cumulative snapshot
//! and exports it to every metric exporter of the handle. A retryable failure is retried on the
//! [`RetryPolicy`] backoff (a fresh snapshot, only the exporters that failed), at most the
//! policy's retries per interval, then the next interval starts over. The thread holds a `Weak`
//! reference, so it never keeps a handle alive; it ends when the handle closes or is dropped, and
//! the handle's shutdown signals it and joins it within the shutdown bound.

use std::sync::{Arc, Weak};
use std::time::Duration;

use pawells_core::clock::Clock;

use super::worker::{Parker, SenderThread, StopReport};
use crate::TelemetryError;
use crate::diagnostics::{Reason, Signal};
use crate::export::{ExportError, RetryPolicy, RetryState, Verdict};
use crate::lifecycle::periodic_push;
use crate::telemetry::Inner;

/// The longest one periodic export may take, whatever the interval.
const MAX_EXPORT_BOUND: Duration = Duration::from_secs(30);

/// The running periodic reader of one handle.
pub(crate) struct MetricReader {
    thread: SenderThread,
}

struct ReaderState {
    started: bool,
    /// The exporters still owed a retry; empty outside a retry cycle.
    pending: Vec<usize>,
    retry: RetryState,
    policy: RetryPolicy,
}

impl MetricReader {
    /// Starts the thread. The first push happens one `interval` after the start.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the operating system refuses the thread.
    pub(crate) fn start(
        inner: Weak<Inner>,
        interval: Duration,
        policy: RetryPolicy,
        clock: Arc<dyn Clock + Send + Sync>,
        parker: Arc<dyn Parker>,
    ) -> Result<Self, TelemetryError> {
        let mut state = ReaderState {
            started: false,
            pending: Vec::new(),
            retry: RetryState::new(policy),
            policy,
        };
        let step_clock = Arc::clone(&clock);
        let thread = SenderThread::spawn(
            "metrics",
            parker,
            move |now| {
                let wait = if state.started {
                    let inner = inner.upgrade()?;
                    step(&inner, &mut state, interval, now)
                } else {
                    state.started = true;
                    interval
                };
                let wide = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX);
                Some(step_clock.monotonic_nanos().saturating_add(wide))
            },
            clock,
        )?;
        Ok(Self { thread })
    }

    /// Signals the thread to stop, without waiting.
    pub(crate) fn signal_stop(&self) {
        self.thread.signal_stop();
    }

    /// Signals the thread to stop and waits at most `bound` for it.
    pub(crate) fn stop(&self, bound: Duration) -> StopReport {
        self.thread.stop(bound)
    }
}

/// One push (or retry): returns how long to wait before the next one.
fn step(inner: &Inner, state: &mut ReaderState, interval: Duration, now: u64) -> Duration {
    if inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
        return interval;
    }
    let targets: Vec<usize> = if state.pending.is_empty() {
        (0..inner.exporters.len()).collect()
    } else {
        std::mem::take(&mut state.pending)
    };
    let failures = periodic_push(inner, &targets, interval.min(MAX_EXPORT_BOUND));
    let mut retry_after: Option<Option<Duration>> = None;
    let mut retryable = Vec::new();
    for (index, error) in &failures {
        if matches!(error, ExportError::Shutdown) {
            continue;
        }
        if error.is_retryable() {
            retryable.push(*index);
            if retry_after.is_none() {
                retry_after = Some(match error {
                    ExportError::Retryable { after } => *after,
                    _ => None,
                });
            }
        } else {
            inner
                .core
                .drops()
                .record(Signal::Metrics, Reason::ExportFailed, 1);
        }
    }
    let Some(after) = retry_after else {
        state.retry = RetryState::new(state.policy);
        return interval;
    };
    // Jitter from the low bits of the monotonic reading: no entropy source is needed.
    let jitter = f64::from(u32::try_from(now % 1000).unwrap_or(0)) / 1000.0;
    match state
        .retry
        .next_delay(&Verdict::Retryable { after }, || jitter)
    {
        Some(delay) if delay < interval => {
            state.pending = retryable;
            delay
        }
        _ => {
            inner.core.drops().record(
                Signal::Metrics,
                Reason::ExportFailed,
                u64::try_from(retryable.len()).unwrap_or(u64::MAX),
            );
            state.retry = RetryState::new(state.policy);
            interval
        }
    }
}
