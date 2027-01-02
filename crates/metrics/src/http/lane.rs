//! A span lane served by its own sender thread (feature `http`).
//!
//! Ended spans go into a small intake; the thread moves them into the sans-io `LaneSender` and
//! runs it. `force` runs the same sender in force mode on the caller's thread. The sender is
//! locked for a whole export, so the intake keeps recording from ever waiting on an exporter.
//! A `busy` flag with a `Condvar` gives the caller a lock it can wait for with a bound.
//!
//! The thread is not woken for every span. A span wakes it only when the thread has no wake time
//! (it parked idle, so it must learn the batch deadline of the new span) or when the held count
//! reaches a multiple of the batch size (a full batch is ready). Otherwise the thread already
//! sleeps until a wake time no later than the new span's batch deadline (the batch timer of an
//! older span or a retry time, before which nothing can be sent), and absorbs the span then.
//! `force` always wakes the thread afterwards: the thread may have parked until a retry or
//! breaker time that the forced drain made stale, and its next step re-arms its timer for the
//! spans that remain, or disarms the lane when none do, so the next offer wakes it again.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use pawells_core::clock::Clock;
use pawells_core::ids::Entropy;
use pawells_core::sync::lock;

use super::worker::{CondvarParker, Parker, SenderThread, StopReport};
use crate::TelemetryError;
use crate::diagnostics::{DropCounters, Reason, Signal};
use crate::export::sender::{LaneSender, Tick};
use crate::export::{PushOutcome, SpanExporter};
use crate::telemetry::SenderConfig;
use crate::trace::SpanData;

/// The right to run an exporter, with a wait the caller can bound: a `busy` flag and a `Condvar`.
#[derive(Default)]
struct Gate {
    busy: Mutex<bool>,
    idle: Condvar,
}

/// Exclusive right to run the exporter behind a [`Gate`]; released on drop.
struct Busy<'a>(&'a Gate);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        *lock(&self.0.busy) = false;
        self.0.idle.notify_all();
    }
}

impl Gate {
    /// Takes the right to run, waiting at most `wait` (for ever when `None`).
    fn acquire(&self, wait: Option<Duration>) -> Option<Busy<'_>> {
        let mut busy = lock(&self.busy);
        busy = match wait {
            None => self
                .idle
                .wait_while(busy, |busy| *busy)
                .unwrap_or_else(PoisonError::into_inner),
            Some(limit) => {
                let (guard, result) = self
                    .idle
                    .wait_timeout_while(busy, limit, |busy| *busy)
                    .unwrap_or_else(PoisonError::into_inner);
                if result.timed_out() && *guard {
                    return None;
                }
                guard
            }
        };
        *busy = true;
        Some(Busy(self))
    }
}

/// State shared by the handle, the sender thread and the flush path.
struct Core {
    sender: Mutex<LaneSender>,
    gate: Gate,
    intake: Mutex<Vec<(SpanData, u64)>>,
    /// Spans accepted and not yet exported or dropped: intake plus sender.
    held: AtomicUsize,
    capacity: usize,
    /// The queue's batch size (at least 1): reaching a multiple of it in `held` wakes the thread.
    max_batch: usize,
    /// Whether the thread will step again by itself, at a wake time no later than the batch
    /// deadline of a span offered now (or at once, after a wake). Written and read under the
    /// intake lock; `false` means the thread parked idle and an offer must wake it.
    armed: AtomicBool,
    drops: Arc<DropCounters>,
    closed: Arc<AtomicBool>,
}

impl Core {
    /// Moves the intake into the sender.
    fn absorb(&self, sender: &mut LaneSender) {
        let pending = std::mem::take(&mut *lock(&self.intake));
        for (span, at) in pending {
            if sender.push(span, at) == PushOutcome::DroppedNewest {
                self.settle(1);
            }
        }
    }

    /// Releases `n` spans from the held count.
    fn settle(&self, n: u64) {
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        let _ = self
            .held
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                Some(held.saturating_sub(n))
            });
    }

    fn settle_tick(&self, tick: &Tick) {
        self.settle(tick.sent.saturating_add(tick.dropped));
    }

    /// One thread step: absorb, then run what is due. The first reading is `now` (the thread's);
    /// later ones, after each export, come from `clock`. Ends by re-arming under the intake lock:
    /// a span that arrived during the step while the thread had no wake time makes it step again
    /// at once, so no span waits in the intake without a deadline.
    fn step(&self, now: u64, clock: &dyn Clock) -> Option<u64> {
        // A step that unwinds leaves the lane unarmed, so the next offer wakes the thread.
        let disarm = Disarm(&self.armed);
        let _busy = self.gate.acquire(None)?;
        let mut sender = lock(&self.sender);
        self.absorb(&mut sender);
        let mut first = Some(now);
        let tick = sender.tick(&mut || first.take().unwrap_or_else(|| clock.monotonic_nanos()));
        self.settle_tick(&tick);
        drop(sender);
        let intake = lock(&self.intake);
        let next = match tick.next_wake_nanos {
            None if !intake.is_empty() => Some(clock.monotonic_nanos()),
            next => next,
        };
        self.armed.store(next.is_some(), Ordering::Release);
        drop(intake);
        std::mem::forget(disarm);
        next
    }
}

/// Clears the armed flag when dropped; `step` forgets it on its normal return.
struct Disarm<'a>(&'a AtomicBool);

impl Drop for Disarm<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One span lane with its own thread.
pub(crate) struct SenderLane {
    core: Arc<Core>,
    thread: SenderThread,
    shutdown_bound: Duration,
}

impl SenderLane {
    /// Builds the lane and spawns its thread.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the breaker is invalid or the thread cannot start.
    pub(crate) fn new(
        exporter: Arc<dyn SpanExporter>,
        config: &SenderConfig,
        entropy: Arc<dyn Entropy + Send + Sync>,
        drops: Arc<DropCounters>,
        closed: Arc<AtomicBool>,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, TelemetryError> {
        Self::with_parker(
            exporter,
            config,
            entropy,
            drops,
            closed,
            clock,
            Arc::new(CondvarParker::new()),
        )
    }

    /// [`new`](Self::new) with the thread parked on `parker`.
    fn with_parker(
        exporter: Arc<dyn SpanExporter>,
        config: &SenderConfig,
        entropy: Arc<dyn Entropy + Send + Sync>,
        drops: Arc<DropCounters>,
        closed: Arc<AtomicBool>,
        clock: Arc<dyn Clock + Send + Sync>,
        parker: Arc<dyn Parker>,
    ) -> Result<Self, TelemetryError> {
        let queue = config.queue();
        let sender = LaneSender::new(
            exporter,
            queue,
            config.retry(),
            config.breaker(),
            entropy,
            Arc::clone(&drops),
            Arc::clone(&clock),
        )
        .map_err(|_| TelemetryError::Config)?;
        let core = Arc::new(Core {
            sender: Mutex::new(sender),
            gate: Gate::default(),
            intake: Mutex::new(Vec::new()),
            held: AtomicUsize::new(0),
            capacity: queue.capacity().max(1),
            max_batch: queue.max_batch().max(1),
            armed: AtomicBool::new(false),
            drops,
            closed,
        });
        let stepper = Arc::clone(&core);
        let step_clock = Arc::clone(&clock);
        let thread = SenderThread::spawn(
            "traces",
            parker,
            move |now| stepper.step(now, &*step_clock),
            clock,
        )?;
        Ok(Self {
            core,
            thread,
            shutdown_bound: config.shutdown_bound(),
        })
    }

    /// Queues `span`. Never waits on the exporter. The closed flag is read under the intake lock,
    /// so a span queued before a shutdown is seen by the drain that follows it.
    ///
    /// Wakes the thread only when it is not armed (it then learns this span's batch deadline) or
    /// when the held count reaches a multiple of the batch size; see the module docs.
    pub(crate) fn offer(&self, span: SpanData, now: u64) {
        let core = &self.core;
        let mut intake = lock(&core.intake);
        if core.closed.load(Ordering::SeqCst) {
            drop(intake);
            core.drops.record(Signal::Traces, Reason::Rejected, 1);
            return;
        }
        if core.held.load(Ordering::Acquire) >= core.capacity {
            drop(intake);
            core.drops.record(Signal::Traces, Reason::QueueFull, 1);
            return;
        }
        let held = core.held.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        intake.push((span, now));
        let arm = !core.armed.load(Ordering::Acquire);
        if arm {
            // The woken thread steps and re-arms under this lock, so later offers need no wake.
            core.armed.store(true, Ordering::Release);
        }
        drop(intake);
        if arm || held.is_multiple_of(core.max_batch) {
            self.thread.wake();
        }
    }

    /// Drains the lane in force mode on the calling thread until it is empty or `now()` reaches
    /// `deadline`. `None` when the thread kept the sender busy for the whole wait.
    pub(crate) fn force(&self, clock: &dyn Clock, deadline: u64) -> Option<Tick> {
        let wait = Duration::from_nanos(deadline.saturating_sub(clock.monotonic_nanos()));
        let _busy = self.core.gate.acquire(Some(wait))?;
        let mut sender = lock(&self.core.sender);
        self.core.absorb(&mut sender);
        let tick = sender.tick_force(&mut || clock.monotonic_nanos(), deadline);
        self.core.settle_tick(&tick);
        drop(sender);
        // The thread may sleep until a retry or breaker time this drain made stale: its step
        // re-arms for the spans that remain, or clears `armed` so the next offer wakes it.
        self.thread.wake();
        Some(tick)
    }

    /// Spans accepted and not yet exported or dropped.
    pub(crate) fn held(&self) -> usize {
        self.core.held.load(Ordering::Acquire)
    }

    /// The configured bound on joining the thread at shutdown.
    pub(crate) fn shutdown_bound(&self) -> Duration {
        self.shutdown_bound
    }

    /// Signals the thread to stop without waiting.
    pub(crate) fn signal_stop(&self) {
        self.thread.signal_stop();
    }

    /// Stops the thread, waiting at most `bound`.
    pub(crate) fn stop(&self, bound: Duration) -> StopReport {
        self.thread.stop(bound)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use pawells_core::clock::ManualClock;
    use pawells_core::ids::SeededEntropy;

    use super::*;
    use crate::export::{ExportError, QueueConfig};
    use crate::{Resource, SpanContext, SpanId, SpanKind, TraceId};

    /// A failure bound only: every wait below ends on a signal, so a healthy run never waits this
    /// long.
    const WAIT: Duration = Duration::from_secs(30);
    const MS: u64 = 1_000_000;

    /// A parker whose park timeout runs on the injected [`ManualClock`], so no test waits for a
    /// real timer: `park` returns on an unpark or once the clock reaches the timeout, and
    /// [`ClockParker::advance`] moves the clock and wakes a parked thread to re-check it. It counts
    /// unparks: every wake of the lane is one unpark.
    ///
    /// `park` turns its relative timeout into a deadline by reading the clock, so a clock move
    /// between the thread's step and that reading would push the deadline past the move and the
    /// thread would sleep through it. A test therefore moves the clock only once
    /// [`ClockParker::wait_parked`] has seen the thread parked on the deadline it expects.
    struct ClockParker {
        clock: Arc<ManualClock>,
        state: Mutex<ParkState>,
        wake: Condvar,
        /// Signalled whenever the thread starts or stops waiting in `park`.
        parked: Condvar,
        unparks: AtomicUsize,
    }

    #[derive(Default)]
    struct ParkState {
        token: bool,
        /// The deadline the thread waits for, while it waits in `park`.
        parked: Option<u64>,
    }

    impl ClockParker {
        fn new(clock: Arc<ManualClock>) -> Self {
            Self {
                clock,
                state: Mutex::new(ParkState::default()),
                wake: Condvar::new(),
                parked: Condvar::new(),
                unparks: AtomicUsize::new(0),
            }
        }

        /// Moves the clock; a thread parked past its new reading returns from `park`.
        fn advance(&self, by: Duration) {
            self.clock.advance(by);
            // Taking the lock orders the advance with a parked thread's clock check, so the
            // notification below cannot be lost.
            drop(lock(&self.state));
            self.wake.notify_all();
        }

        /// Waits (bounded by [`WAIT`], a hang guard only) until the thread waits in `park` for
        /// the clock to reach `deadline`.
        fn wait_parked(&self, deadline: u64) {
            let state = lock(&self.state);
            let (state, result) = self
                .parked
                .wait_timeout_while(state, WAIT, |state| state.parked != Some(deadline))
                .unwrap_or_else(PoisonError::into_inner);
            assert!(
                !result.timed_out(),
                "the thread never parked until {deadline} ns; it waits for {:?}",
                state.parked
            );
        }
    }

    impl Parker for ClockParker {
        fn park(&self, timeout: Duration) {
            let timeout = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            let deadline = self.clock.monotonic_nanos().saturating_add(timeout);
            let mut state = lock(&self.state);
            while !state.token && self.clock.monotonic_nanos() < deadline {
                state.parked = Some(deadline);
                self.parked.notify_all();
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.parked = None;
            state.token = false;
            drop(state);
            self.parked.notify_all();
        }

        fn unpark(&self) {
            self.unparks.fetch_add(1, Ordering::SeqCst);
            lock(&self.state).token = true;
            self.wake.notify_all();
        }
    }

    /// An exporter that reports the size of every export attempt on a channel; while `fail` is
    /// set, each attempt fails with a retryable error that asks for a 60 s delay.
    struct Batches {
        tx: Mutex<Sender<usize>>,
        fail: AtomicBool,
    }

    impl SpanExporter for Batches {
        fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
            // Read the flag before reporting, so a test that flips it after the report cannot
            // change the outcome of this attempt.
            let fail = self.fail.load(Ordering::SeqCst);
            let _ = lock(&self.tx).send(spans.len());
            if fail {
                return Err(ExportError::Retryable {
                    after: Some(Duration::from_secs(60)),
                });
            }
            Ok(())
        }

        fn force_flush(&self, _timeout: Duration) -> Result<(), ExportError> {
            Ok(())
        }

        fn shutdown(&self, _timeout: Duration) -> Result<(), ExportError> {
            Ok(())
        }
    }

    struct Fixture {
        lane: SenderLane,
        parker: Arc<ClockParker>,
        clock: Arc<ManualClock>,
        exporter: Arc<Batches>,
        batches: Receiver<usize>,
    }

    impl Fixture {
        fn new(max_batch: usize, interval: Duration) -> Self {
            let clock = Arc::new(ManualClock::new(0));
            let parker = Arc::new(ClockParker::new(clock.clone()));
            let (tx, batches) = channel();
            let exporter = Arc::new(Batches {
                tx: Mutex::new(tx),
                fail: AtomicBool::new(false),
            });
            let config = SenderConfig::default().with_queue(
                QueueConfig::default()
                    .with_max_batch(max_batch)
                    .with_interval(interval),
            );
            let lane = SenderLane::with_parker(
                exporter.clone(),
                &config,
                Arc::new(SeededEntropy::new(7)),
                Arc::new(DropCounters::new()),
                Arc::new(AtomicBool::new(false)),
                clock.clone(),
                parker.clone(),
            )
            .unwrap();
            Self {
                lane,
                parker,
                clock,
                exporter,
                batches,
            }
        }

        fn offer(&self, n: u8) {
            self.lane.offer(span(n), self.clock.monotonic_nanos());
        }

        /// Moves the injected clock to `at` once the thread is parked until `at`, so the move
        /// cannot land before the thread has turned its wake time into a park deadline.
        fn advance_to_parked(&self, at: u64) {
            self.parker.wait_parked(at);
            let now = self.clock.monotonic_nanos();
            self.parker
                .advance(Duration::from_nanos(at.saturating_sub(now)));
        }

        fn wakes(&self) -> usize {
            self.parker.unparks.load(Ordering::SeqCst)
        }

        /// Waits for the next exported batch and returns its size.
        fn next_batch(&self) -> usize {
            self.batches.recv_timeout(WAIT).unwrap()
        }

        fn stop(&self) {
            assert!(self.lane.stop(WAIT).joined);
        }
    }

    fn span(n: u8) -> SpanData {
        let cx = SpanContext::new(
            TraceId::from_bytes([n.max(1); 16]).unwrap(),
            SpanId::from_bytes([n.max(1); 8]).unwrap(),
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

    #[test]
    fn spans_below_the_batch_size_wake_the_thread_at_most_once() {
        let f = Fixture::new(100, Duration::from_millis(20));
        for n in 0..50 {
            f.offer(n);
        }
        assert!(f.wakes() <= 1, "{} wakes for 50 spans", f.wakes());
        assert!(f.batches.try_recv().is_err());
        f.stop();
    }

    #[test]
    fn the_batch_timer_exports_spans_below_the_batch_size() {
        let f = Fixture::new(100, Duration::from_millis(20));
        for n in 0..3 {
            f.offer(n);
        }
        // The spans are only due once the injected clock passes their batch deadline.
        f.advance_to_parked(20 * MS);
        assert_eq!(f.next_batch(), 3);
        assert!(f.wakes() <= 1);
        f.stop();
    }

    #[test]
    fn reaching_the_batch_size_wakes_the_thread_and_exports_a_full_batch() {
        // An hour-long interval: only the batch size can make the batch ready.
        let f = Fixture::new(4, Duration::from_secs(3600));
        for n in 0..3 {
            f.offer(n);
        }
        let before = f.wakes();
        assert!(before <= 1);
        f.offer(3);
        assert_eq!(f.wakes(), before + 1);
        assert_eq!(f.next_batch(), 4);
        f.stop();
    }

    #[test]
    fn force_exports_every_held_span() {
        let f = Fixture::new(100, Duration::from_secs(3600));
        for n in 0..7 {
            f.offer(n);
        }
        let tick = f.lane.force(&*f.clock, u64::MAX).unwrap();
        assert_eq!(tick.sent, 7);
        assert_eq!(f.lane.held(), 0);
        assert_eq!(f.next_batch(), 7);
        f.stop();
    }

    #[test]
    fn a_span_after_a_force_that_cleared_a_retry_is_exported_at_its_batch_deadline() {
        let f = Fixture::new(100, Duration::from_millis(20));
        f.exporter.fail.store(true, Ordering::SeqCst);
        f.offer(0);
        f.advance_to_parked(20 * MS);
        // The thread's attempt fails and it parks until the retry time, 60 s away.
        assert_eq!(f.next_batch(), 1);
        f.exporter.fail.store(false, Ordering::SeqCst);
        let tick = f.lane.force(&*f.clock, u64::MAX).unwrap();
        assert_eq!(tick.sent, 1);
        assert_eq!(tick.next_wake_nanos, None);
        assert_eq!(f.next_batch(), 1);
        // A span offered now must not wait for the stale retry time.
        f.offer(1);
        f.advance_to_parked(40 * MS);
        assert_eq!(f.next_batch(), 1);
        f.stop();
    }
}
