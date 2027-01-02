#![cfg(all(feature = "http", feature = "otlp", feature = "testing"))]
//! The lane sender (retry, `Retry-After`, circuit breaker) driven end to end through
//! `TelemetryBuilder::span_sender`.
//!
//! `OtlpTraceExporter` sends through a real `HttpTransport` to the scripted loopback server in
//! `tests/common/fake_otlp.rs`. The telemetry runs on a `ManualClock`, which the sender thread and
//! the sender lane both read, so backoff and circuit timing advance only when a test says so.
//! The sender thread parks on real time but wakes on every new span, so a test moves the clock
//! and then ends a span to make the thread look at the clock again.
//!
//! The sender reads the clock again after an export returns and computes the retry time from that
//! reading, so a test that moves the clock must first wait until that read has happened. The
//! telemetry's clock is a [`Watched`] wrapper, and an attempt is settled once the thread that made
//! it has taken [`SETTLE_READS`] readings since: the telemetry's own export timer also reads the
//! clock after the export returns, so the first reading alone does not prove the sender has read. No test sleeps or depends on how fast a thread runs; the only
//! real waits are condvar waits for the exporter wrapper and the server thread, bounded by a hang
//! guard that a passing run never reaches.

#[path = "common/fake_otlp.rs"]
mod fake_otlp;

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use fake_otlp::{FakeOtlp, Reply};
use pawells_core::clock::{Clock, ManualClock};
use pawells_core::ids::SeededEntropy;
use pawells_metrics::{
    Endpoint, EndpointOptions, EntropyIds, ExportError, ExporterStats, HttpTransport,
    HttpTransportConfig, OtlpTraceExporter, QueueConfig, Reason, Resource, SenderConfig, Signal,
    SpanData, SpanExporter, Telemetry,
};

const FLUSH: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// The hang guard of every wait for the sender thread or the server; a passing run never waits
/// this long, because each wait ends on a condvar signal. It only turns a hang into a failure, so
/// it is generous enough for a heavily loaded machine.
const WAIT: Duration = Duration::from_secs(60);
const SEC: Duration = Duration::from_secs(1);
const SENDER_THREAD: &str = "pawells-metrics-traces";
/// The clock readings the sender thread takes after an export returns, in order: the metered
/// exporter's timer (inside the telemetry, around the wrapper below), the lane sender's reading
/// the retry time is computed from, and the reading that closes its tick. The third reading proves
/// the second happened, so an attempt is settled once its thread has taken all three.
const SETTLE_READS: usize = 3;

/// One export attempt as the wrapper saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Attempt {
    /// The monotonic clock at the start of the attempt.
    at: Duration,
    result: Result<(), ExportError>,
    thread: Option<String>,
}

/// The attempt log shared by the exporter wrapper and the clock wrapper.
#[derive(Default)]
struct Log {
    attempts: Vec<Attempt>,
    /// The thread of each attempt, in step with `attempts`.
    threads: Vec<ThreadId>,
    /// How many attempts are settled: the thread that made the attempt has taken
    /// [`SETTLE_READS`] clock readings since it logged the attempt.
    settled: usize,
    /// The clock readings the oldest unsettled attempt's thread has taken since it logged it.
    reads: usize,
}

/// Wraps the real exporter and logs each attempt with the injected clock's time.
struct Logged {
    inner: Arc<OtlpTraceExporter>,
    clock: Arc<ManualClock>,
    log: Mutex<Log>,
    changed: Condvar,
}

impl Logged {
    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits (bounded) until `ready` holds for the log and returns the log's attempts.
    fn wait_until(&self, what: &str, ready: impl Fn(&Log) -> bool) -> Vec<Attempt> {
        let deadline = Instant::now() + WAIT;
        let mut log = self.log();
        while !ready(&log) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "waited for {what}, saw {} attempts ({} settled)",
                log.attempts.len(),
                log.settled
            );
            log = self
                .changed
                .wait_timeout(log, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        log.attempts.clone()
    }

    /// Waits (bounded) until `count` attempts are logged and returns the log.
    fn wait_for(&self, count: usize) -> Vec<Attempt> {
        self.wait_until(&format!("{count} attempts"), |log| {
            log.attempts.len() >= count
        })
    }

    /// Waits (bounded) until `count` attempts are logged and settled: the thread of each has taken
    /// its [`SETTLE_READS`] readings after its export returned, so its retry time does not depend
    /// on a later clock move. Returns the log.
    fn wait_settled(&self, count: usize) -> Vec<Attempt> {
        self.wait_until(&format!("{count} settled attempts"), |log| {
            log.settled >= count
        })
    }

    /// Counts a reading by the thread of the oldest unsettled attempt; the attempt is settled after
    /// [`SETTLE_READS`] of them.
    fn clock_read(&self) {
        let mut log = self.log();
        let current = thread::current().id();
        if log.threads.get(log.settled) == Some(&current) {
            log.reads += 1;
            if log.reads >= SETTLE_READS {
                log.reads = 0;
                log.settled += 1;
                self.changed.notify_all();
            }
        }
    }
}

impl SpanExporter for Logged {
    fn export(&self, spans: &[SpanData]) -> Result<(), ExportError> {
        let at = Duration::from_nanos(self.clock.monotonic_nanos());
        let result = self.inner.export(spans);
        let mut log = self.log();
        log.attempts.push(Attempt {
            at,
            result,
            thread: thread::current().name().map(str::to_owned),
        });
        log.threads.push(thread::current().id());
        drop(log);
        self.changed.notify_all();
        result
    }

    fn force_flush(&self, timeout: Duration) -> Result<(), ExportError> {
        self.inner.force_flush(timeout)
    }

    fn shutdown(&self, timeout: Duration) -> Result<(), ExportError> {
        self.inner.shutdown(timeout)
    }

    fn stats(&self) -> ExporterStats {
        self.inner.stats()
    }
}

/// The telemetry's clock: reads the manual clock and reports each read to the exporter wrapper, so
/// a test can wait until the sender has taken the post-export reading its retry time comes from.
struct Watched {
    inner: Arc<ManualClock>,
    exporter: Arc<Logged>,
}

impl Clock for Watched {
    fn now_unix_nanos(&self) -> i64 {
        self.inner.now_unix_nanos()
    }

    fn monotonic_nanos(&self) -> u64 {
        // Read first: the value is fixed before the attempt counts as settled.
        let now = self.inner.monotonic_nanos();
        self.exporter.clock_read();
        now
    }
}

/// A telemetry whose only span lane is a sender lane over a real transport.
struct Rig {
    clock: Arc<ManualClock>,
    exporter: Arc<Logged>,
    telemetry: Telemetry,
    server: FakeOtlp,
}

/// `max_batch` spans fill a batch; the age interval never elapses, so only a full batch (the
/// thread) or a flush sends.
fn config(max_batch: usize) -> SenderConfig {
    SenderConfig::default().with_queue(
        QueueConfig::default()
            .with_capacity(32)
            .with_max_batch(max_batch)
            .with_interval(Duration::from_secs(3600)),
    )
}

fn rig(replies: Vec<Reply>, max_batch: usize) -> Rig {
    let server = FakeOtlp::start(replies);
    let transport = Arc::new(
        HttpTransport::new(
            HttpTransportConfig::default()
                .with_connect_timeout(IO_TIMEOUT)
                .with_read_timeout(IO_TIMEOUT)
                .with_write_timeout(IO_TIMEOUT),
        )
        .unwrap(),
    );
    let options = EndpointOptions::default().with_allow_insecure_dev(true);
    let endpoint = Endpoint::parse(server.base_url(), &options).unwrap();
    let inner = Arc::new(
        OtlpTraceExporter::builder(endpoint, transport)
            .build()
            .unwrap(),
    );
    let clock = Arc::new(ManualClock::new(1_000));
    let exporter = Arc::new(Logged {
        inner,
        clock: Arc::clone(&clock),
        log: Mutex::new(Log::default()),
        changed: Condvar::new(),
    });
    let watched = Arc::new(Watched {
        inner: Arc::clone(&clock),
        exporter: Arc::clone(&exporter),
    });
    let builder = Telemetry::builder(Resource::builder("svc").build().unwrap())
        .clock(watched)
        .id_generator(Arc::new(EntropyIds::new(SeededEntropy::new(7))))
        .span_sender(exporter.clone(), config(max_batch));
    #[cfg(feature = "prometheus")]
    let builder = builder.metrics_pull(true);
    Rig {
        clock,
        exporter,
        telemetry: builder.build().unwrap(),
        server,
    }
}

fn end_spans(telemetry: &Telemetry, count: usize) {
    let tracer = telemetry.tracer("app");
    for _ in 0..count {
        tracer.span("work").start().end();
    }
}

/// The value of one `pawells.telemetry.exports` outcome in the scrape, if present.
#[cfg(feature = "prometheus")]
fn outcome(telemetry: &Telemetry, outcome: &str) -> Option<String> {
    let body = pawells_metrics::prometheus::scrape(telemetry, None).into_body();
    let prefix =
        format!("pawells_telemetry_exports_total{{outcome=\"{outcome}\",signal=\"traces\"}} ");
    body.lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .map(|rest| rest.trim().to_owned())
}

/// Plays `Retry-After: <seconds>` through the sender thread.
///
/// The first span's attempt gets a `429`. Once the sender thread has read the clock after that
/// attempt (the reading its retry time is computed from), the clock moves to one second short of the
/// header's time, a second span wakes the thread (no retry may happen), the clock reaches the
/// header's time and a third span wakes it again. The retry and the two later batches then run at
/// exactly that time.
fn run_retry_after(seconds: u64) -> Rig {
    let rig = rig(
        vec![
            Reply::status(429).header("Retry-After", &seconds.to_string()),
            Reply::status(200),
            Reply::status(200),
            Reply::status(200),
        ],
        1,
    );
    end_spans(&rig.telemetry, 1);
    let first = rig.exporter.wait_settled(1);
    assert_eq!(
        first.first().map(|a| a.result),
        Some(Err(ExportError::Retryable {
            after: Some(Duration::from_secs(seconds))
        }))
    );

    rig.clock.advance(Duration::from_secs(seconds - 1));
    end_spans(&rig.telemetry, 1);
    rig.clock.advance(SEC);
    end_spans(&rig.telemetry, 1);

    let log = rig.exporter.wait_for(4);
    let at = Duration::from_secs(seconds);
    let times: Vec<Duration> = log.iter().map(|a| a.at).collect();
    assert_eq!(times, [Duration::ZERO, at, at, at]);
    let results: Vec<_> = log.iter().skip(1).map(|a| a.result).collect();
    assert_eq!(results, [Ok(()), Ok(()), Ok(())]);
    rig
}

#[test]
fn status_429_with_retry_after_is_retried_at_that_time_through_telemetry() {
    let rig = run_retry_after(7);
    // The sender thread logs an attempt before the self-metrics count it. A flush waits for the
    // thread to leave its step (the lane is empty, so it sends nothing).
    assert_eq!(rig.telemetry.force_flush(FLUSH).exported(), 0);

    // The same batch was sent twice, then the other two spans.
    let stats = rig.exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (3, 0, 1));
    assert_eq!(rig.telemetry.diagnostics().total(), 0);
    #[cfg(feature = "prometheus")]
    {
        assert_eq!(outcome(&rig.telemetry, "retried").as_deref(), Some("1"));
        assert_eq!(outcome(&rig.telemetry, "ok").as_deref(), Some("3"));
        assert_eq!(outcome(&rig.telemetry, "rejected"), None);
        assert_eq!(outcome(&rig.telemetry, "dropped"), None);
    }
    let seen = rig.server.finish();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen.first().unwrap().body, seen.get(1).unwrap().body);
    assert_eq!(
        seen.first().unwrap().request_line,
        "POST /v1/traces HTTP/1.1"
    );
    assert_eq!(
        seen.first().unwrap().header("content-type"),
        Some("application/json")
    );
}

#[test]
fn retry_after_is_honoured_by_the_sender_thread() {
    let rig = run_retry_after(2);

    // Every attempt, the retry included, ran on the sender thread.
    let log = rig.exporter.wait_for(4);
    assert!(
        log.iter()
            .all(|a| a.thread.as_deref() == Some(SENDER_THREAD)),
        "{log:?}"
    );
    assert_eq!(rig.server.finish().len(), 4);
}

#[test]
fn status_503_then_200_exports_once_through_telemetry() {
    let rig = rig(vec![Reply::status(503), Reply::status(200).body("{}")], 1);
    end_spans(&rig.telemetry, 1);
    let first = rig.exporter.wait_for(1);
    assert_eq!(
        first.first().map(|a| a.result),
        Some(Err(ExportError::Retryable { after: None }))
    );

    // The clock is frozen, so the thread's backoff is not due; a flush retries at once.
    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (1, 0));
    let log = rig.exporter.wait_for(2);
    assert_eq!(log.get(1).map(|a| a.result), Some(Ok(())));

    let stats = rig.exporter.stats();
    assert_eq!((stats.sent(), stats.rejected(), stats.failed()), (1, 0, 1));
    assert_eq!(rig.telemetry.diagnostics().total(), 0);
    // A second flush has nothing left to send.
    assert_eq!(rig.telemetry.force_flush(FLUSH).exported(), 0);
    let seen = rig.server.finish();
    assert_eq!(seen.first().unwrap().body, seen.get(1).unwrap().body);
}

#[test]
fn circuit_opens_after_five_failures_and_closes_after_the_timeout_through_telemetry() {
    // Default breaker: five failures open it for 30 s. A flush makes four attempts for one batch
    // (the first and three retries), so the second flush's first attempt is the fifth failure.
    let mut replies = vec![Reply::status(503); 5];
    replies.push(Reply::status(200));
    let rig = rig(replies, 100);
    let diagnostics = |reason| rig.telemetry.diagnostics().count(Signal::Traces, reason);

    end_spans(&rig.telemetry, 1);
    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    assert_eq!(rig.exporter.wait_for(4).len(), 4);
    assert_eq!(diagnostics(Reason::ExportFailed), 1);
    assert_eq!(diagnostics(Reason::CircuitOpen), 0);

    end_spans(&rig.telemetry, 1);
    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    // Five requests reached the server; the retry after the fifth failure met an open circuit.
    assert_eq!(rig.exporter.wait_for(5).len(), 5);
    assert_eq!(diagnostics(Reason::ExportFailed), 1);
    assert_eq!(diagnostics(Reason::CircuitOpen), 1);

    // Open: nothing is sent until the reset timeout (30 s) has passed.
    rig.clock.advance(Duration::from_secs(29));
    end_spans(&rig.telemetry, 1);
    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (0, 1));
    assert_eq!(diagnostics(Reason::CircuitOpen), 2);
    assert_eq!(rig.exporter.log().attempts.len(), 5);

    // Half-open: one probe goes out, succeeds and closes the circuit.
    rig.clock.advance(SEC);
    end_spans(&rig.telemetry, 1);
    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (1, 0));
    assert_eq!(rig.exporter.wait_for(6).len(), 6);
    assert_eq!(rig.exporter.stats().sent(), 1);

    assert_eq!(diagnostics(Reason::CircuitOpen), 2);
    drop(rig.telemetry);
    assert_eq!(rig.server.finish().len(), 6);
}

#[test]
fn permanent_status_400_counts_rejected_on_a_sender_lane() {
    let rig = rig(vec![Reply::status(400)], 100);
    end_spans(&rig.telemetry, 2);

    let report = rig.telemetry.force_flush(FLUSH);
    assert_eq!((report.exported(), report.dropped()), (0, 2));
    let diagnostics = rig.telemetry.diagnostics();
    // A permanent verdict is dropped after one attempt under the sender's `rejected` reason.
    assert_eq!(diagnostics.count(Signal::Traces, Reason::Rejected), 2);
    assert_eq!(diagnostics.count(Signal::Traces, Reason::ExportFailed), 0);
    assert_eq!(diagnostics.count(Signal::Traces, Reason::CircuitOpen), 0);
    assert_eq!(diagnostics.total(), 2);
    let log = rig.exporter.wait_for(1);
    assert_eq!(
        log.first().map(|a| a.result),
        Some(Err(ExportError::Permanent))
    );
    #[cfg(feature = "prometheus")]
    {
        assert_eq!(outcome(&rig.telemetry, "rejected").as_deref(), Some("2"));
        assert_eq!(outcome(&rig.telemetry, "retried"), None);
        assert_eq!(outcome(&rig.telemetry, "ok"), None);
    }
    assert_eq!(rig.server.finish().len(), 1);
}
