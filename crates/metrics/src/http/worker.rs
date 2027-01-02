//! Sender thread glue with bounded join (feature `http`).
//!
//! A [`SenderThread`] runs `step(now)` then parks until the wake time it returned, an unpark or
//! a stop. The loop owns no policy: the sans-io `LaneSender` decides what a step does. A panic in
//! `step` is contained and counted, and the loop goes on. [`SenderThread::stop`] signals, unparks
//! and waits for the thread at most the given bound; a thread still busy after that is detached.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use pawells_core::clock::Clock;

use crate::TelemetryError;

/// Prefix of every sender thread name; the signal follows it.
const THREAD_PREFIX: &str = "pawells-metrics-";

/// The longest a step may park without a wake time, so a lost wake can never stall a lane for good.
const IDLE_PARK: Duration = Duration::from_secs(3600);

/// Blocks a thread until an unpark or a timeout.
///
/// An unpark that arrives before the park is remembered: the next `park` returns at once.
pub(crate) trait Parker: Send + Sync {
    /// Blocks for at most `timeout`, or returns early after an unpark.
    fn park(&self, timeout: Duration);
    /// Wakes a parked thread, or makes the next `park` return at once.
    fn unpark(&self);
}

/// The production [`Parker`]: a token behind a `Condvar`.
#[derive(Debug, Default)]
pub(crate) struct CondvarParker {
    token: Mutex<bool>,
    wake: Condvar,
}

impl CondvarParker {
    /// A parker with no pending unpark.
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl Parker for CondvarParker {
    fn park(&self, timeout: Duration) {
        let mut token = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        if !*token {
            token = self
                .wake
                .wait_timeout(token, timeout)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *token = false;
    }

    fn unpark(&self) {
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_one();
    }
}

/// A [`Parker`] for tests: `park` ignores its timeout, blocks until an unpark and records the
/// timeout it was given.
#[cfg(any(test, feature = "testing"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests construct a `ManualParker`")
)]
#[derive(Debug, Default)]
pub(crate) struct ManualParker {
    state: Mutex<ManualState>,
    wake: Condvar,
}

#[cfg(any(test, feature = "testing"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests construct a `ManualParker`")
)]
#[derive(Debug, Default)]
struct ManualState {
    token: bool,
    timeouts: Vec<Duration>,
}

#[cfg(any(test, feature = "testing"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests construct a `ManualParker`")
)]
impl ManualParker {
    /// A parker with no pending unpark.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The timeouts of every `park` call so far, in order.
    pub(crate) fn timeouts(&self) -> Vec<Duration> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .timeouts
            .clone()
    }
}

#[cfg(any(test, feature = "testing"))]
impl Parker for ManualParker {
    fn park(&self, timeout: Duration) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.timeouts.push(timeout);
        while !state.token {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.token = false;
    }

    fn unpark(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .token = true;
        self.wake.notify_one();
    }
}

/// The live sender threads per signal (feature `testing`), so tests can assert that threads end
/// on every platform without reading OS thread lists.
#[cfg(feature = "testing")]
pub(crate) mod live {
    use std::collections::BTreeMap;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    static COUNTS: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());
    static CHANGED: Condvar = Condvar::new();

    fn counts() -> MutexGuard<'static, BTreeMap<String, usize>> {
        pawells_core::sync::lock(&COUNTS)
    }

    /// Counts one live thread of `signal` until dropped.
    pub(crate) struct Guard(String);

    impl Guard {
        pub(crate) fn new(signal: &str) -> Self {
            let mut counts = counts();
            let entry = counts.entry(signal.to_owned()).or_insert(0);
            *entry = entry.saturating_add(1);
            CHANGED.notify_all();
            Self(signal.to_owned())
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let mut counts = counts();
            if let Some(entry) = counts.get_mut(&self.0) {
                *entry = entry.saturating_sub(1);
            }
            CHANGED.notify_all();
        }
    }

    /// The live sender threads of `signal`.
    pub(crate) fn count(signal: &str) -> usize {
        counts().get(signal).copied().unwrap_or(0)
    }

    /// Waits until `signal` has exactly `expected` live threads or `timeout` passes; returns
    /// whether the count was reached.
    pub(crate) fn wait_for(signal: &str, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut counts = counts();
        loop {
            if counts.get(signal).copied().unwrap_or(0) == expected {
                return true;
            }
            let left = deadline.map_or(timeout, |d| d.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return false;
            }
            counts = CHANGED
                .wait_timeout(counts, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// What [`SenderThread::stop`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopReport {
    /// The thread finished and was joined within the bound.
    pub(crate) joined: bool,
}

struct Running {
    handle: JoinHandle<()>,
    done: Receiver<()>,
}

/// One OS thread driving a step function.
pub(crate) struct SenderThread {
    stop: Arc<AtomicBool>,
    /// Set when a `stop` gave up waiting; later calls keep reporting it.
    detached: AtomicBool,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only tests read the panic count")
    )]
    panics: Arc<AtomicU64>,
    parker: Arc<dyn Parker>,
    running: Mutex<Option<Running>>,
}

impl SenderThread {
    /// Starts a thread named `pawells-metrics-<signal>`.
    ///
    /// The loop calls `step(now)` with `clock.monotonic_nanos()`, then parks for the distance to
    /// the wake time `step` returned (an hour at most when it returned `None`). A step that
    /// panics counts one panic and the loop continues.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the operating system refuses the thread.
    pub(crate) fn spawn(
        signal: &str,
        parker: Arc<dyn Parker>,
        mut step: impl FnMut(u64) -> Option<u64> + Send + 'static,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, TelemetryError> {
        let stop = Arc::new(AtomicBool::new(false));
        let panics = Arc::new(AtomicU64::new(0));
        let (done_tx, done) = mpsc::channel::<()>();
        // Counts the thread from before the spawn until the closure returns; a refused spawn
        // drops the closure and with it the count.
        #[cfg(feature = "testing")]
        let live = live::Guard::new(signal);
        let handle = {
            let stop = Arc::clone(&stop);
            let panics = Arc::clone(&panics);
            let parker = Arc::clone(&parker);
            Builder::new()
                .name(format!("{THREAD_PREFIX}{signal}"))
                .spawn(move || {
                    #[cfg(feature = "testing")]
                    let _live = live;
                    while !stop.load(Ordering::Acquire) {
                        let now = clock.monotonic_nanos();
                        let next =
                            catch_unwind(AssertUnwindSafe(|| step(now))).unwrap_or_else(|_| {
                                panics.fetch_add(1, Ordering::Relaxed);
                                None
                            });
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let wait = next.map_or(IDLE_PARK, |at| {
                            Duration::from_nanos(at.saturating_sub(clock.monotonic_nanos()))
                                .min(IDLE_PARK)
                        });
                        parker.park(wait);
                    }
                    // The receiver may be gone after a detach.
                    let _ = done_tx.send(());
                })
                .map_err(|_| TelemetryError::Config)?
        };
        Ok(Self {
            stop,
            detached: AtomicBool::new(false),
            panics,
            parker,
            running: Mutex::new(Some(Running { handle, done })),
        })
    }

    /// Steps that panicked so far.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only tests read the panic count")
    )]
    pub(crate) fn panics(&self) -> u64 {
        self.panics.load(Ordering::Relaxed)
    }

    /// Wakes the thread so it runs a step now.
    pub(crate) fn wake(&self) {
        self.parker.unpark();
    }

    /// Signals the thread to stop and unparks it, without waiting.
    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.parker.unpark();
    }

    /// Signals the thread to stop, unparks it and waits at most `bound` for it to finish.
    ///
    /// A thread that is still inside a step after the bound is detached and the report says
    /// `joined: false`; it exits at the end of that step. A later call finds nothing to join and
    /// repeats that report; after a join it reports `joined: true`.
    pub(crate) fn stop(&self, bound: Duration) -> StopReport {
        self.stop.store(true, Ordering::Release);
        self.parker.unpark();
        let running = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(Running { handle, done }) = running else {
            return StopReport {
                joined: !self.detached.load(Ordering::Acquire),
            };
        };
        // A step that drops the last handle runs the handle's own stop on this very thread; it
        // cannot wait for itself, so the thread is left to exit at the end of its step.
        if handle.thread().id() == std::thread::current().id() {
            self.detached.store(true, Ordering::Release);
            return StopReport { joined: false };
        }
        match done.recv_timeout(bound) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                // The thread has left its loop; a panic payload is not needed.
                let _ = handle.join();
                StopReport { joined: true }
            }
            Err(RecvTimeoutError::Timeout) => {
                self.detached.store(true, Ordering::Release);
                StopReport { joined: false }
            }
        }
    }
}

impl Drop for SenderThread {
    /// Signals the thread and detaches it; use [`SenderThread::stop`] to wait.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.parker.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pawells_core::clock::ManualClock;
    use std::sync::mpsc::channel;

    /// A failure bound only: every wait below is released by a signal, so a healthy run never
    /// waits this long.
    const WAIT: Duration = Duration::from_secs(30);

    fn clock() -> Arc<dyn Clock + Send + Sync> {
        Arc::new(ManualClock::new(0))
    }

    /// A [`ManualParker`] that reports on a channel each time the thread enters `park`.
    struct SignalParker {
        inner: ManualParker,
        parked: Mutex<mpsc::Sender<()>>,
    }

    impl Parker for SignalParker {
        fn park(&self, timeout: Duration) {
            let _ = self
                .parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send(());
            self.inner.park(timeout);
        }

        fn unpark(&self) {
            self.inner.unpark();
        }
    }

    #[test]
    fn thread_runs_steps_when_unparked() {
        let (parked_tx, parked_rx) = channel::<()>();
        let parker = Arc::new(SignalParker {
            inner: ManualParker::new(),
            parked: Mutex::new(parked_tx),
        });
        let (tx, rx) = channel::<u64>();
        let thread = SenderThread::spawn(
            "traces",
            parker.clone(),
            move |now| {
                let _ = tx.send(now);
                Some(now + 5_000)
            },
            clock(),
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(WAIT), Ok(0));
        // The thread is parked and ignores the timeout, so no second step can run unwoken.
        assert!(parked_rx.recv_timeout(WAIT).is_ok());
        assert!(rx.try_recv().is_err());
        thread.wake();
        assert_eq!(rx.recv_timeout(WAIT), Ok(0));
        assert!(thread.stop(WAIT).joined);
        assert_eq!(
            parker.inner.timeouts().first().copied(),
            Some(Duration::from_nanos(5_000))
        );
    }

    #[test]
    fn stop_joins_within_the_bound() {
        let thread =
            SenderThread::spawn("metrics", Arc::new(CondvarParker::new()), |_| None, clock())
                .unwrap();
        assert_eq!(thread.stop(WAIT), StopReport { joined: true });
        assert_eq!(thread.stop(WAIT), StopReport { joined: true });
    }

    #[test]
    fn stop_detaches_a_blocked_step_and_reports_not_joined() {
        let (entered_tx, entered_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let thread = SenderThread::spawn(
            "traces",
            Arc::new(CondvarParker::new()),
            move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                None
            },
            clock(),
        )
        .unwrap();
        assert!(entered_rx.recv_timeout(WAIT).is_ok());
        assert_eq!(thread.stop(Duration::ZERO), StopReport { joined: false });
        assert_eq!(thread.stop(WAIT), StopReport { joined: false });
        drop(release_tx);
    }

    #[test]
    fn panic_in_step_is_contained_and_the_loop_continues() {
        let parker = Arc::new(ManualParker::new());
        let (tx, rx) = channel::<u32>();
        let mut calls = 0_u32;
        let thread = SenderThread::spawn(
            "traces",
            parker,
            move |_| {
                calls += 1;
                let _ = tx.send(calls);
                if calls == 1 {
                    panic!("scripted step failure");
                }
                None
            },
            clock(),
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(WAIT), Ok(1));
        thread.wake();
        assert_eq!(rx.recv_timeout(WAIT), Ok(2));
        assert_eq!(thread.panics(), 1);
        assert!(thread.stop(WAIT).joined);
    }

    #[test]
    fn thread_name_has_the_prefix() {
        let (tx, rx) = channel::<Option<String>>();
        let thread = SenderThread::spawn(
            "traces",
            Arc::new(CondvarParker::new()),
            move |_| {
                let _ = tx.send(std::thread::current().name().map(str::to_owned));
                None
            },
            clock(),
        )
        .unwrap();
        assert_eq!(
            rx.recv_timeout(WAIT),
            Ok(Some("pawells-metrics-traces".to_owned()))
        );
        assert!(thread.stop(WAIT).joined);
    }

    #[test]
    fn unpark_after_stop_is_harmless() {
        let parker = Arc::new(CondvarParker::new());
        let thread = SenderThread::spawn("traces", parker.clone(), |_| None, clock()).unwrap();
        assert!(thread.stop(WAIT).joined);
        parker.unpark();
        thread.wake();
        parker.park(Duration::ZERO);
    }

    #[test]
    fn parker_is_send_sync() {
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<CondvarParker>();
        assert_send_sync::<ManualParker>();
        assert_send_sync::<dyn Parker>();
        assert_send_sync::<SenderThread>();
    }
}
