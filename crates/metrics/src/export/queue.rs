//! Bounded, sans-io batch queue for exporters.
//!
//! [`BatchQueue`] buffers items until a batch is ready by size or age. It reads no clock and owns
//! no thread, timer or socket: the caller passes the current time in nanoseconds to every call and
//! decides when to poll. At most one batch is in flight; the caller reports its fate with
//! [`BatchQueue::complete`]. When the queue is full the newest item is dropped
//! ([`PushOutcome::DroppedNewest`]); the caller counts that as `Reason::QueueFull`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_QUEUE_ID: AtomicU64 = AtomicU64::new(1);

/// Limits of a [`BatchQueue`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::QueueConfig;
/// use std::time::Duration;
///
/// let config = QueueConfig::default();
/// assert_eq!(config.capacity(), 2048);
/// assert_eq!(config.max_batch(), 512);
/// assert_eq!(config.interval(), Duration::from_secs(5));
/// assert_eq!(config.export_timeout(), Duration::from_secs(10));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueueConfig {
    capacity: usize,
    max_batch: usize,
    interval: Duration,
    export_timeout: Duration,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            capacity: 2048,
            max_batch: 512,
            interval: Duration::from_secs(5),
            export_timeout: Duration::from_secs(10),
        }
    }
}

impl QueueConfig {
    /// Sets the most items held (queued plus in flight); 0 is raised to 1.
    #[must_use]
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Sets the most items in one batch; 0 is raised to 1.
    #[must_use]
    pub fn with_max_batch(mut self, max_batch: usize) -> Self {
        self.max_batch = max_batch;
        self
    }

    /// Sets the age at which the oldest item makes a partial batch ready.
    #[must_use]
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Sets the time budget the sender allows one export; the queue only carries it.
    #[must_use]
    pub fn with_export_timeout(mut self, export_timeout: Duration) -> Self {
        self.export_timeout = export_timeout;
        self
    }

    /// The most items held, queued plus in flight.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// The most items in one batch.
    #[must_use]
    pub const fn max_batch(&self) -> usize {
        self.max_batch
    }

    /// The age at which the oldest item makes a partial batch ready.
    #[must_use]
    pub const fn interval(&self) -> Duration {
        self.interval
    }

    /// The time budget for one export.
    #[must_use]
    pub const fn export_timeout(&self) -> Duration {
        self.export_timeout
    }
}

/// What [`BatchQueue::push`] did with an item.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{BatchQueue, PushOutcome, QueueConfig};
///
/// let mut queue = BatchQueue::new(QueueConfig::default().with_capacity(1));
/// assert_eq!(queue.push(1, 0), PushOutcome::Accepted);
/// assert_eq!(queue.push(2, 0), PushOutcome::DroppedNewest);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushOutcome {
    /// The item was queued.
    Accepted,
    /// The queue was full and the pushed item was dropped.
    DroppedNewest,
}

/// How an export of a [`Batch`] ended, as reported to [`BatchQueue::complete`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// The batch was delivered; its items are released.
    Done,
    /// The batch is put back at the front, unsplit, to be sent again.
    Retry,
    /// The batch is given up on; its items are released and counted as dropped.
    Drop,
}

/// A group of items taken from a [`BatchQueue`] for one export.
///
/// `Debug` prints the length only.
pub struct Batch<T> {
    queue: u64,
    seq: u64,
    items: Vec<T>,
    stamps: Vec<u64>,
}

impl<T> Batch<T> {
    /// The items, oldest first.
    #[must_use]
    pub fn items(&self) -> &[T] {
        &self.items
    }

    /// The number of items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the batch holds no item.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl<T> fmt::Debug for Batch<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Batch")
            .field("len", &self.items.len())
            .finish()
    }
}

/// A bounded FIFO queue that assembles batches by size or age.
///
/// Sans-io: it holds no clock, thread or socket. Every call takes `now_nanos`, a monotonic time in
/// nanoseconds the caller reads; time going backwards counts as no time passing. Share it between
/// threads behind a `Mutex`. `Debug` prints lengths only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{BatchQueue, Outcome, QueueConfig};
///
/// let mut queue = BatchQueue::new(QueueConfig::default().with_max_batch(2));
/// queue.push("a", 0);
/// assert!(queue.poll(0).is_none());
/// queue.push("b", 1);
/// let batch = queue.poll(1).unwrap();
/// assert_eq!(batch.items(), &["a", "b"]);
/// queue.complete(batch, Outcome::Done);
/// assert_eq!(queue.len(), 0);
/// ```
pub struct BatchQueue<T> {
    id: u64,
    config: QueueConfig,
    queued: VecDeque<(u64, T)>,
    in_flight: Option<InFlight>,
    next_seq: u64,
    dropped: u64,
}

#[derive(Clone, Copy)]
struct InFlight {
    seq: u64,
    len: usize,
}

impl<T> BatchQueue<T> {
    /// An empty queue with `config`; a zero capacity or batch size is raised to 1.
    #[must_use]
    pub fn new(config: QueueConfig) -> Self {
        let mut config = config;
        config.capacity = config.capacity.max(1);
        config.max_batch = config.max_batch.max(1);
        Self {
            id: NEXT_QUEUE_ID.fetch_add(1, Ordering::Relaxed),
            config,
            queued: VecDeque::new(),
            in_flight: None,
            next_seq: 0,
            dropped: 0,
        }
    }

    /// The effective configuration.
    #[must_use]
    pub const fn config(&self) -> &QueueConfig {
        &self.config
    }

    /// Items held: queued plus the in-flight batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queued
            .len()
            .saturating_add(self.in_flight.map_or(0, |f| f.len))
    }

    /// Whether no item is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The push stamp of the oldest queued item (not counting an in-flight batch), or `None`
    /// when nothing is queued.
    #[must_use]
    pub fn oldest_stamp(&self) -> Option<u64> {
        self.queued.front().map(|(stamp, _)| *stamp)
    }

    /// Items dropped so far: pushes refused when full and batches completed with [`Outcome::Drop`].
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Queues `item` stamped `now_nanos`, or drops it when the queue is full.
    pub fn push(&mut self, item: T, now_nanos: u64) -> PushOutcome {
        if self.len() >= self.config.capacity {
            self.dropped = self.dropped.saturating_add(1);
            return PushOutcome::DroppedNewest;
        }
        self.queued.push_back((now_nanos, item));
        PushOutcome::Accepted
    }

    /// Takes the next batch when one is ready: `max_batch` items are queued or the oldest item is
    /// at least `interval` old. Returns `None` while a batch is in flight.
    pub fn poll(&mut self, now_nanos: u64) -> Option<Batch<T>> {
        if self.in_flight.is_some() {
            return None;
        }
        let (oldest, _) = self.queued.front()?;
        let age = now_nanos.saturating_sub(*oldest);
        let interval = u64::try_from(self.config.interval.as_nanos()).unwrap_or(u64::MAX);
        if self.queued.len() >= self.config.max_batch || age >= interval {
            self.take()
        } else {
            None
        }
    }

    /// Takes the next batch whenever anything is queued (flush); `None` while a batch is in
    /// flight or the queue is empty.
    pub fn poll_force(&mut self, _now_nanos: u64) -> Option<Batch<T>> {
        if self.in_flight.is_some() {
            return None;
        }
        self.take()
    }

    fn take(&mut self) -> Option<Batch<T>> {
        let n = self.queued.len().min(self.config.max_batch);
        if n == 0 {
            return None;
        }
        let mut items = Vec::with_capacity(n);
        let mut stamps = Vec::with_capacity(n);
        for (stamp, item) in self.queued.drain(..n) {
            stamps.push(stamp);
            items.push(item);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.in_flight = Some(InFlight {
            seq,
            len: items.len(),
        });
        Some(Batch {
            queue: self.id,
            seq,
            items,
            stamps,
        })
    }

    /// Reports the fate of the in-flight `batch`. A batch that is not the one in flight (from
    /// another queue, or already completed) is ignored.
    pub fn complete(&mut self, batch: Batch<T>, outcome: Outcome) {
        let matches = batch.queue == self.id && self.in_flight.is_some_and(|f| f.seq == batch.seq);
        if !matches {
            return;
        }
        self.in_flight = None;
        match outcome {
            Outcome::Done => {}
            Outcome::Drop => {
                let n = u64::try_from(batch.items.len()).unwrap_or(u64::MAX);
                self.dropped = self.dropped.saturating_add(n);
            }
            Outcome::Retry => {
                for (stamp, item) in batch.stamps.into_iter().zip(batch.items).rev() {
                    self.queued.push_front((stamp, item));
                }
            }
        }
    }
}

impl<T> fmt::Debug for BatchQueue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchQueue")
            .field("queued", &self.queued.len())
            .field("in_flight", &self.in_flight.map_or(0, |b| b.len))
            .field("dropped", &self.dropped)
            .finish()
    }
}
