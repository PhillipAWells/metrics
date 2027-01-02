//! The sans-io lane sender: batching, retry, circuit breaker and drop accounting.
//!
//! A [`LaneSender`] drives one lane: a [`BatchQueue`] of finished spans and the exporter that
//! delivers them. It owns no thread, timer or clock and never sleeps: the caller passes the
//! current monotonic time in nanoseconds to every call, runs [`LaneSender::tick`] when the time
//! returned in [`Tick::next_wake_nanos`] arrives (or when something was pushed), and decides how
//! to wait. A browser timer can drive it the same way a thread does.
//!
//! The circuit breaker is driven by that same caller-supplied monotonic timeline through the
//! `*_at_nanos` forms of [`CircuitBreaker`] (a `ManualClock` in tests, the injected clock of the
//! lane owner in production). The sender reads no clock itself, so the open to half-open
//! transition happens exactly when the passed time reaches the reset timeout.
//!
//! One export attempt is made per step. A failed attempt that may succeed later keeps its batch
//! whole inside the sender until the backoff time; a permanent failure, an exhausted retry
//! budget, an open circuit and a panic in the exporter each drop the batch and count it in the
//! drop counters under `Signal::Traces`.

#![cfg_attr(
    not(any(test, feature = "http")),
    expect(
        dead_code,
        reason = "the sender thread that drives the lane sender is feature `http`"
    )
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use pawells_core::clock::Clock;
use pawells_core::ids::Entropy;
use pawells_core::resilience::{CircuitBreaker, CircuitBreakerConfig, ResilienceError};

use super::{
    Batch, BatchQueue, ExportError, Outcome, PushOutcome, QueueConfig, RetryPolicy, RetryState,
    SpanExporter, Verdict,
};
use crate::SpanData;
use crate::diagnostics::{DropCounters, Reason, Signal};

/// What one [`LaneSender::tick`] or [`LaneSender::tick_force`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tick {
    /// When the sender next has work: a retry time or the age at which a partial batch is due.
    /// `None` when the lane is idle. A caller that wakes earlier does no harm.
    pub(crate) next_wake_nanos: Option<u64>,
    /// Spans the exporter accepted during the call.
    pub(crate) sent: u64,
    /// Spans dropped during the call, whatever the reason.
    pub(crate) dropped: u64,
}

/// A batch held by the sender between attempts, so a retry sends the same spans.
struct Held {
    batch: Batch<SpanData>,
    retry: RetryState,
    /// The time before which the next attempt must not run.
    not_before: u64,
}

/// The result of one export attempt on the held batch.
enum Step {
    Idle,
    Sent(u64),
    Dropped(u64),
    Retry,
}

/// Drives one span lane without threads, sleeps or clock reads.
///
/// Not thread-safe by itself (`&mut self`); share it behind a `Mutex`.
pub(crate) struct LaneSender {
    exporter: Arc<dyn SpanExporter>,
    queue: BatchQueue<SpanData>,
    /// The breaker of the lane's endpoint. A lane has one exporter and so one endpoint.
    breaker: CircuitBreaker,
    policy: RetryPolicy,
    entropy: Arc<dyn Entropy + Send + Sync>,
    drops: Arc<DropCounters>,
    held: Option<Held>,
}

impl LaneSender {
    /// A sender for `exporter` with an empty queue and a closed breaker.
    ///
    /// # Errors
    ///
    /// The [`ResilienceError`] when `breaker` is invalid.
    pub(crate) fn new(
        exporter: Arc<dyn SpanExporter>,
        queue: QueueConfig,
        policy: RetryPolicy,
        breaker: CircuitBreakerConfig,
        entropy: Arc<dyn Entropy + Send + Sync>,
        drops: Arc<DropCounters>,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, ResilienceError> {
        Ok(Self {
            exporter,
            queue: BatchQueue::new(queue),
            breaker: CircuitBreaker::new(breaker, clock)?,
            policy,
            entropy,
            drops,
            held: None,
        })
    }

    /// Spans held: queued plus the batch awaiting a retry.
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests read the length"))]
    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    /// Queues `span` stamped `now_nanos`; a full queue drops it and counts `queue_full`.
    pub(crate) fn push(&mut self, span: SpanData, now_nanos: u64) -> PushOutcome {
        let outcome = self.queue.push(span, now_nanos);
        if outcome == PushOutcome::DroppedNewest {
            self.drops.record(Signal::Traces, Reason::QueueFull, 1);
        }
        outcome
    }

    /// Runs every step that is due: a retry whose time has come, then each batch that is ready by
    /// size or age. Stops after a failed attempt that will be retried.
    ///
    /// `now` reads the caller's monotonic clock. It is read again before each step and after each
    /// export (which may block), so readiness, the breaker, the retry time and the returned wake
    /// time never use a reading taken before an export.
    pub(crate) fn tick(&mut self, now: &mut dyn FnMut() -> u64) -> Tick {
        let mut sent = 0_u64;
        let mut dropped = 0_u64;
        loop {
            let t = now();
            if self.held.is_none() {
                let Some(batch) = self.queue.poll(t) else {
                    break;
                };
                self.held = Some(Held::new(batch, self.policy));
            }
            if self.held.as_ref().is_some_and(|h| h.not_before > t) {
                break;
            }
            match self.attempt(t, false, now) {
                Step::Idle | Step::Retry => break,
                Step::Sent(n) => sent = sent.saturating_add(n),
                Step::Dropped(n) => dropped = dropped.saturating_add(n),
            }
        }
        let t = now();
        Tick {
            next_wake_nanos: self.next_wake(t),
            sent,
            dropped,
        }
    }

    /// Flush mode: drains the lane whatever the batch age and without waiting for backoff (a
    /// failed attempt is retried at once while its retry budget lasts), until the lane is empty
    /// or `now()` passes `deadline_nanos` (a deadline equal to the time still allows attempts, as on a queue lane). The deadline is checked before each attempt, so an
    /// attempt in progress is not interrupted. `now` reads the caller's monotonic clock.
    pub(crate) fn tick_force(&mut self, now: &mut dyn FnMut() -> u64, deadline_nanos: u64) -> Tick {
        let mut sent = 0_u64;
        let mut dropped = 0_u64;
        loop {
            let t = now();
            if t > deadline_nanos {
                break;
            }
            if self.held.is_none() {
                let Some(batch) = self.queue.poll_force(t) else {
                    break;
                };
                self.held = Some(Held::new(batch, self.policy));
            }
            match self.attempt(t, true, now) {
                Step::Idle => break,
                Step::Retry => {}
                Step::Sent(n) => sent = sent.saturating_add(n),
                Step::Dropped(n) => dropped = dropped.saturating_add(n),
            }
        }
        let t = now();
        Tick {
            next_wake_nanos: self.next_wake(t),
            sent,
            dropped,
        }
    }

    /// One attempt on the held batch at `now_nanos`. In `force` mode a retry is due at once.
    ///
    /// The breaker admits the attempt at `now_nanos`; its outcome is recorded, and a retry time
    /// computed, at a fresh `now()` read after the export returns.
    fn attempt(&mut self, now_nanos: u64, force: bool, now: &mut dyn FnMut() -> u64) -> Step {
        let Some(mut held) = self.held.take() else {
            return Step::Idle;
        };
        let n = u64::try_from(held.batch.len()).unwrap_or(u64::MAX);

        if !self.breaker.allows_request_at_nanos(now_nanos) {
            self.queue.complete(held.batch, Outcome::Drop);
            self.drops.record(Signal::Traces, Reason::CircuitOpen, n);
            return Step::Dropped(n);
        }

        let exporter = &self.exporter;
        let result = catch_unwind(AssertUnwindSafe(|| exporter.export(held.batch.items())));
        let now_nanos = now();
        let error = match result {
            Ok(Ok(())) => {
                self.breaker.record_success_at_nanos(now_nanos);
                self.queue.complete(held.batch, Outcome::Done);
                return Step::Sent(n);
            }
            Ok(Err(error)) => error,
            Err(_) => {
                self.breaker.record_failure_at_nanos(now_nanos);
                self.queue.complete(held.batch, Outcome::Drop);
                self.drops.record(Signal::Traces, Reason::ExportFailed, n);
                return Step::Dropped(n);
            }
        };

        let verdict = match error {
            ExportError::Retryable { after } => Verdict::Retryable { after },
            ExportError::Timeout => Verdict::Retryable { after: None },
            ExportError::Permanent | ExportError::Shutdown => Verdict::Permanent,
        };
        if verdict.is_retryable() {
            self.breaker.record_failure_at_nanos(now_nanos);
        }
        let entropy = &self.entropy;
        match held.retry.next_delay(&verdict, || entropy.unit_f64()) {
            Some(delay) => {
                held.not_before = if force {
                    now_nanos
                } else {
                    now_nanos.saturating_add(duration_nanos(delay))
                };
                self.held = Some(held);
                Step::Retry
            }
            None => {
                let reason = if verdict.is_retryable() {
                    Reason::ExportFailed
                } else {
                    Reason::Rejected
                };
                self.queue.complete(held.batch, Outcome::Drop);
                self.drops.record(Signal::Traces, reason, n);
                Step::Dropped(n)
            }
        }
    }

    /// The next time the sender has work, or `None` when the lane is empty.
    fn next_wake(&self, now_nanos: u64) -> Option<u64> {
        if let Some(held) = &self.held {
            return Some(held.not_before);
        }
        if self.queue.is_empty() {
            return None;
        }
        let interval = duration_nanos(self.queue.config().interval());
        // The oldest queued span decides; `None` only while a batch is in flight.
        let stamp = self.queue.oldest_stamp().unwrap_or(now_nanos);
        Some(stamp.saturating_add(interval))
    }
}

impl Held {
    fn new(batch: Batch<SpanData>, policy: RetryPolicy) -> Self {
        Self {
            batch,
            retry: RetryState::new(policy),
            not_before: 0,
        }
    }
}

fn duration_nanos(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use pawells_core::clock::{Clock, ManualClock};
    use pawells_core::ids::SeededEntropy;
    use pawells_core::resilience::{Backoff, CircuitState};

    use super::*;
    use crate::{Resource, SpanContext, SpanId, SpanKind, TraceId};

    const SEC: u64 = 1_000_000_000;

    enum Scripted {
        Ok,
        Fail(ExportError),
        Panic,
    }

    /// An exporter that plays a script and logs every attempt.
    struct Script {
        clock: Arc<ManualClock>,
        step_nanos: AtomicU64,
        outcomes: Mutex<VecDeque<Scripted>>,
        attempts: Mutex<Vec<(u64, Vec<String>)>>,
        delivered: Mutex<Vec<String>>,
    }

    impl Script {
        fn plan(&self, outcomes: impl IntoIterator<Item = Scripted>) {
            self.outcomes.lock().unwrap().extend(outcomes);
        }

        fn attempts(&self) -> Vec<(u64, Vec<String>)> {
            self.attempts.lock().unwrap().clone()
        }

        fn delivered(&self) -> Vec<String> {
            self.delivered.lock().unwrap().clone()
        }
    }

    impl SpanExporter for Script {
        fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
            let names: Vec<String> = spans.iter().map(|s| s.name().to_owned()).collect();
            let next = self.outcomes.lock().unwrap().pop_front();
            self.attempts
                .lock()
                .unwrap()
                .push((self.clock.monotonic_nanos(), names.clone()));
            self.clock.advance(Duration::from_nanos(
                self.step_nanos.load(Ordering::Relaxed),
            ));
            match next.unwrap_or(Scripted::Ok) {
                Scripted::Ok => {
                    self.delivered.lock().unwrap().extend(names);
                    Ok(())
                }
                Scripted::Fail(error) => Err(error),
                Scripted::Panic => panic!("scripted exporter panic"),
            }
        }

        fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
            Ok(())
        }

        fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
            Ok(())
        }
    }

    struct Fixture {
        sender: LaneSender,
        script: Arc<Script>,
        clock: Arc<ManualClock>,
        drops: Arc<DropCounters>,
        pushed: u8,
    }

    impl Fixture {
        fn new(queue: QueueConfig, max_retries: u32, breaker: CircuitBreakerConfig) -> Self {
            let clock = Arc::new(ManualClock::new(0));
            let script = Arc::new(Script {
                clock: clock.clone(),
                step_nanos: AtomicU64::new(0),
                outcomes: Mutex::new(VecDeque::new()),
                attempts: Mutex::new(Vec::new()),
                delivered: Mutex::new(Vec::new()),
            });
            let drops = Arc::new(DropCounters::new());
            let backoff = Backoff::default()
                .with_initial_delay(Duration::from_secs(1))
                .with_jitter(0.0);
            let sender = LaneSender::new(
                script.clone(),
                queue,
                RetryPolicy::new(max_retries, backoff).unwrap(),
                breaker,
                Arc::new(SeededEntropy::new(7)),
                drops.clone(),
                clock.clone(),
            )
            .unwrap();
            Self {
                sender,
                script,
                clock,
                drops,
                pushed: 0,
            }
        }

        fn now(&self) -> u64 {
            self.clock.monotonic_nanos()
        }

        fn advance(&self, secs: u64) {
            self.clock.advance(Duration::from_secs(secs));
        }

        fn push(&mut self) {
            self.pushed += 1;
            let now = self.now();
            let outcome = self.sender.push(span(self.pushed), now);
            assert_eq!(outcome, PushOutcome::Accepted);
        }

        fn tick(&mut self) -> Tick {
            let clock = Arc::clone(&self.clock);
            self.sender.tick(&mut || clock.monotonic_nanos())
        }

        fn count(&self, reason: Reason) -> u64 {
            self.drops.snapshot().count(Signal::Traces, reason)
        }
    }

    fn span(n: u8) -> SpanData {
        let cx = SpanContext::new(
            TraceId::from_bytes([n; 16]).unwrap(),
            SpanId::from_bytes([n; 8]).unwrap(),
            true,
        );
        SpanData::new(
            "scope",
            cx,
            format!("span{n}"),
            SpanKind::Internal,
            1,
            2,
            Resource::builder("svc").build().unwrap(),
        )
    }

    fn one_per_batch() -> QueueConfig {
        QueueConfig::default().with_max_batch(1)
    }

    fn fail() -> Scripted {
        Scripted::Fail(ExportError::Retryable { after: None })
    }

    #[test]
    fn success_drains_the_queue() {
        let mut f = Fixture::new(
            QueueConfig::default().with_max_batch(2),
            3,
            CircuitBreakerConfig::default(),
        );
        f.push();
        f.push();
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (2, 0));
        assert_eq!(f.sender.len(), 1);
        assert_eq!(tick.next_wake_nanos, Some(5 * SEC));

        f.advance(5);
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (1, 0));
        assert_eq!(f.sender.len(), 0);
        assert_eq!(f.script.delivered(), ["span1", "span2", "span3"]);
    }

    #[test]
    fn next_wake_counts_from_the_oldest_remaining_span() {
        let mut f = Fixture::new(
            QueueConfig::default()
                .with_max_batch(2)
                .with_interval(Duration::from_secs(5)),
            3,
            CircuitBreakerConfig::default(),
        );
        f.push();
        f.push();
        f.clock.advance(Duration::from_millis(100));
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (2, 0));
        // The third span was pushed at 0.1 s: it is due at 5.1 s, not at 10 s.
        assert_eq!(tick.next_wake_nanos, Some(5 * SEC + SEC / 10));
    }

    #[test]
    fn tick_reads_the_time_again_after_a_blocking_export() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        // Every export blocks for 3 s on the manual clock.
        f.script.step_nanos.store(3 * SEC, Ordering::Relaxed);
        f.script.plan([fail()]);
        f.push();
        let tick = f.tick();
        // The retry delay (1 s) counts from the end of the 3 s export, not from the tick start.
        assert_eq!(tick.next_wake_nanos, Some(4 * SEC));
        assert_eq!(f.script.attempts().len(), 1);

        // At 4 s the retry runs; a span queued meanwhile is polled at the time after that export.
        f.advance(1);
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (2, 0));
        let starts: Vec<u64> = f.script.attempts().iter().map(|(t, _)| *t).collect();
        assert_eq!(starts, [0, 4 * SEC, 7 * SEC]);
        assert_eq!(tick.next_wake_nanos, None);
    }

    #[test]
    fn retryable_is_retried_at_the_backoff_time() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        f.script.plan([fail()]);
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 0));
        assert_eq!(tick.next_wake_nanos, Some(SEC));

        f.clock.advance(Duration::from_millis(500));
        let tick = f.tick();
        assert_eq!(tick.next_wake_nanos, Some(SEC));
        assert_eq!(f.script.attempts().len(), 1);

        f.clock.advance(Duration::from_millis(500));
        let tick = f.tick();
        assert_eq!(tick.sent, 1);
        assert_eq!(tick.next_wake_nanos, None);
        assert_eq!(f.script.attempts().len(), 2);
    }

    #[test]
    fn retry_after_overrides_the_backoff() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        f.script.plan([Scripted::Fail(ExportError::Retryable {
            after: Some(Duration::from_secs(7)),
        })]);
        f.push();
        let tick = f.tick();
        assert_eq!(tick.next_wake_nanos, Some(7 * SEC));
        f.advance(6);
        assert_eq!(f.tick().sent, 0);
        f.advance(1);
        assert_eq!(f.tick().sent, 1);
    }

    #[test]
    fn batch_is_retried_as_a_unit() {
        let mut f = Fixture::new(
            QueueConfig::default().with_max_batch(2),
            3,
            CircuitBreakerConfig::default(),
        );
        f.script.plan([fail()]);
        f.push();
        f.push();
        f.tick();
        f.push();
        f.push();
        f.advance(1);
        let tick = f.tick();
        assert_eq!(tick.sent, 4);
        let attempts = f.script.attempts();
        let names: Vec<_> = attempts.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(names.first(), names.get(1));
        assert_eq!(names.first().map(Vec::len), Some(2));
        assert_eq!(names.get(2).map(Vec::len), Some(2));
    }

    #[test]
    fn permanent_drops_and_counts_rejected() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        f.script.plan([Scripted::Fail(ExportError::Permanent)]);
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 1));
        assert_eq!(f.count(Reason::Rejected), 1);
        assert_eq!(f.sender.len(), 0);
        assert_eq!(f.script.attempts().len(), 1);
    }

    #[test]
    fn retries_exhausted_drops_and_counts_export_failed() {
        let mut f = Fixture::new(one_per_batch(), 1, CircuitBreakerConfig::default());
        f.script.plan([fail(), fail()]);
        f.push();
        assert_eq!(f.tick().next_wake_nanos, Some(SEC));
        f.advance(1);
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 1));
        assert_eq!(tick.next_wake_nanos, None);
        assert_eq!(f.count(Reason::ExportFailed), 1);
        assert_eq!(f.script.attempts().len(), 2);
    }

    #[test]
    fn open_breaker_drops_and_counts_circuit_open() {
        let mut f = Fixture::new(
            one_per_batch(),
            0,
            CircuitBreakerConfig::default().with_failure_threshold(1),
        );
        f.script.plan([fail()]);
        f.push();
        assert_eq!(f.tick().dropped, 1);
        assert_eq!(f.count(Reason::ExportFailed), 1);

        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 1));
        assert_eq!(f.count(Reason::CircuitOpen), 1);
        assert_eq!(f.script.attempts().len(), 1);
    }

    #[test]
    fn breaker_recovers_after_the_reset_timeout() {
        let mut f = Fixture::new(
            one_per_batch(),
            0,
            CircuitBreakerConfig::default()
                .with_failure_threshold(1)
                .with_reset_timeout(Duration::from_secs(10)),
        );
        f.script.plan([fail()]);
        f.push();
        f.tick();
        f.push();
        f.tick();
        assert_eq!(f.count(Reason::CircuitOpen), 1);

        f.advance(10);
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (1, 0));
        f.push();
        assert_eq!(f.tick().sent, 1);
        assert_eq!(f.count(Reason::CircuitOpen), 1);
    }

    fn open_fixture() -> Fixture {
        let mut f = Fixture::new(
            one_per_batch(),
            0,
            CircuitBreakerConfig::default()
                .with_failure_threshold(1)
                .with_reset_timeout(Duration::from_secs(10)),
        );
        f.script.plan([fail()]);
        f.push();
        assert_eq!(f.tick().dropped, 1);
        f
    }

    #[test]
    fn open_breaker_reports_half_open_after_the_reset_timeout() {
        let f = open_fixture();
        assert_eq!(f.sender.breaker.state_at_nanos(f.now()), CircuitState::Open);
        f.advance(9);
        assert_eq!(f.sender.breaker.state_at_nanos(f.now()), CircuitState::Open);
        f.advance(1);
        assert_eq!(
            f.sender.breaker.state_at_nanos(f.now()),
            CircuitState::HalfOpen
        );
    }

    #[test]
    fn half_open_probe_failure_reopens_the_circuit() {
        let mut f = open_fixture();
        f.advance(10);
        f.script.plan([fail()]);
        f.push();
        assert_eq!(f.tick().dropped, 1);
        assert_eq!(f.script.attempts().len(), 2);
        assert_eq!(f.sender.breaker.state_at_nanos(f.now()), CircuitState::Open);

        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 1));
        assert_eq!(f.count(Reason::CircuitOpen), 1);
        assert_eq!(f.script.attempts().len(), 2);
    }

    #[test]
    fn half_open_probe_success_closes_the_circuit() {
        let mut f = open_fixture();
        f.advance(10);
        f.push();
        assert_eq!(f.tick().sent, 1);
        assert_eq!(
            f.sender.breaker.state_at_nanos(f.now()),
            CircuitState::Closed
        );
        f.push();
        assert_eq!(f.tick().sent, 1);
        assert_eq!(f.count(Reason::CircuitOpen), 0);
    }

    #[test]
    fn panic_in_exporter_is_contained() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        f.script.plan([Scripted::Panic]);
        f.push();
        let tick = f.tick();
        assert_eq!((tick.sent, tick.dropped), (0, 1));
        assert_eq!(f.count(Reason::ExportFailed), 1);
        assert_eq!(f.sender.len(), 0);

        f.push();
        assert_eq!(f.tick().sent, 1);
    }

    #[test]
    fn tick_force_respects_the_deadline() {
        let mut f = Fixture::new(one_per_batch(), 3, CircuitBreakerConfig::default());
        f.script.step_nanos.store(400_000_000, Ordering::Relaxed);
        for _ in 0..5 {
            f.push();
        }
        let clock = f.clock.clone();
        let tick = f.sender.tick_force(&mut || clock.monotonic_nanos(), SEC);
        // Attempts start at 0, 0.4 s and 0.8 s; at 1.2 s the deadline has passed.
        assert_eq!(tick.sent, 3);
        assert_eq!(f.sender.len(), 2);
        assert!(tick.next_wake_nanos.is_some());

        let tick = f
            .sender
            .tick_force(&mut || clock.monotonic_nanos(), 100 * SEC);
        assert_eq!(tick.sent, 2);
        assert_eq!(f.sender.len(), 0);
        assert_eq!(tick.next_wake_nanos, None);
    }

    #[test]
    fn next_wake_is_none_when_idle() {
        let mut f = Fixture::new(QueueConfig::default(), 3, CircuitBreakerConfig::default());
        assert_eq!(f.tick().next_wake_nanos, None);
        f.advance(2);
        f.push();
        assert_eq!(f.tick().next_wake_nanos, Some(7 * SEC));
        f.advance(5);
        let tick = f.tick();
        assert_eq!(tick.sent, 1);
        assert_eq!(tick.next_wake_nanos, None);
    }

    #[test]
    fn full_queue_counts_queue_full() {
        let mut f = Fixture::new(
            QueueConfig::default().with_capacity(1),
            3,
            CircuitBreakerConfig::default(),
        );
        f.push();
        let outcome = f.sender.push(span(99), 0);
        assert_eq!(outcome, PushOutcome::DroppedNewest);
        assert_eq!(f.count(Reason::QueueFull), 1);
    }

    #[test]
    fn property_no_span_is_exported_twice() {
        const SPANS: u8 = 120;
        let mut f = Fixture::new(
            QueueConfig::default().with_max_batch(3).with_capacity(1024),
            2,
            CircuitBreakerConfig::default().with_reset_timeout(Duration::from_secs(5)),
        );
        let seed = SeededEntropy::new(0xA5E_u64);
        f.script.plan((0..2000).map(|_| match seed.next_u64() % 4 {
            0 => fail(),
            1 => Scripted::Fail(ExportError::Permanent),
            _ => Scripted::Ok,
        }));

        let (mut sent, mut dropped) = (0_u64, 0_u64);
        for round in 0..400_u64 {
            if round < u64::from(SPANS) {
                f.push();
            }
            let tick = f.tick();
            sent += tick.sent;
            dropped += tick.dropped;
            f.advance(1);
        }
        let clock = f.clock.clone();
        for _ in 0..50 {
            let tick = f
                .sender
                .tick_force(&mut || clock.monotonic_nanos(), u64::MAX);
            sent += tick.sent;
            dropped += tick.dropped;
            clock.advance(Duration::from_secs(10));
        }

        assert_eq!(f.sender.len(), 0);
        assert_eq!(sent + dropped, u64::from(SPANS));
        let delivered = f.script.delivered();
        let mut unique = delivered.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), delivered.len());
        assert_eq!(u64::try_from(delivered.len()).unwrap(), sent);
    }
}
