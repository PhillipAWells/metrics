//! Exemplar reservoir (crate-private).
//!
//! An [`ExemplarReservoir`] keeps at most one [`Exemplar`] per histogram bucket (one for a
//! counter). Only a measurement made inside a sampled span is offered a slot. An empty slot always
//! fills; replacing an occupied slot is allowed at most once per series per second on the injected
//! clock. The reservoir draws no randomness, so equal input gives equal output. A rate-limited
//! offer is rejected from atomics, without the lock and without evaluating the filtered
//! attributes. Contract: `SPEC.md`.

use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use pawells_core::clock::Clock;

use crate::attributes::{Attributes, Value};
use crate::context::Context;
use crate::metrics::snapshot::Exemplar;

#[cfg(feature = "redaction")]
use std::sync::Arc;

#[cfg(feature = "redaction")]
use crate::redaction::AttributePolicy;

/// Most filtered attributes an exemplar keeps.
pub(crate) const MAX_EXEMPLAR_ATTRIBUTES: usize = 8;

/// Most bytes (keys plus values) the filtered attributes of an exemplar take.
pub(crate) const MAX_EXEMPLAR_ATTRIBUTE_BYTES: usize = 256;

/// Shortest time between two stores into an occupied slot of one series, in nanoseconds.
pub(crate) const MIN_REPLACE_INTERVAL_NANOS: u64 = 1_000_000_000;

/// Value of [`ExemplarReservoir::last_store_hint`] before the first store.
const NO_STORE: u64 = u64::MAX;

/// What [`ExemplarReservoir::offer`] did with a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offered {
    /// Stored in an empty slot.
    Stored,
    /// Stored in place of the previous exemplar of the slot.
    Replaced,
    /// Dropped: the slot is occupied and the series stored one less than a second ago.
    RateLimited,
    /// Dropped: no ambient span, or the span is not sampled.
    NotSampled,
    /// Dropped: the bucket index is out of range or the value is not finite.
    Invalid,
}

#[derive(Default)]
struct State {
    slots: Vec<Option<Exemplar>>,
    /// Time of the last store into this series, nanoseconds since the Unix epoch.
    last_store: Option<u64>,
}

impl State {
    /// Decides whether `bucket` accepts a store at `now`; `Stored` and `Replaced` mean yes.
    fn permit(&self, bucket: usize, now: u64) -> Offered {
        match self.slots.get(bucket) {
            None => Offered::Invalid,
            Some(None) => Offered::Stored,
            Some(Some(_)) => {
                let due = self
                    .last_store
                    .is_none_or(|t| now.saturating_sub(t) >= MIN_REPLACE_INTERVAL_NANOS);
                if due {
                    Offered::Replaced
                } else {
                    Offered::RateLimited
                }
            }
        }
    }
}

/// One exemplar slot per bucket of one series.
///
/// Thread-safe. A rate-limited or out-of-range offer is decided from atomics and takes no lock;
/// an offer that may store takes one short critical section, which makes the authoritative
/// decision. A poisoned lock is recovered. `Debug` prints the slot count and the number of stored
/// exemplars, never attributes.
pub(crate) struct ExemplarReservoir {
    state: Mutex<State>,
    /// One flag per slot, set under the lock when the slot is first filled; slots never empty.
    occupied: Box<[AtomicBool]>,
    /// `State::last_store` mirrored for the lock-free pre-check ([`NO_STORE`] for none); written
    /// only under the lock.
    last_store_hint: AtomicU64,
    #[cfg(feature = "redaction")]
    policy: Option<Arc<AttributePolicy>>,
}

impl ExemplarReservoir {
    /// A reservoir with `slots` empty slots (a histogram with `n` bounds has `n + 1`).
    pub(crate) fn new(slots: usize) -> Self {
        Self {
            state: Mutex::new(State {
                slots: vec![None; slots],
                last_store: None,
            }),
            occupied: (0..slots).map(|_| AtomicBool::new(false)).collect(),
            last_store_hint: AtomicU64::new(NO_STORE),
            #[cfg(feature = "redaction")]
            policy: None,
        }
    }

    /// A reservoir with one slot, for counters.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no production caller; used by tests")
    )]
    pub(crate) fn for_counter() -> Self {
        Self::new(1)
    }

    /// A reservoir for a histogram with `bounds` bucket bounds.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no production caller; used by tests")
    )]
    pub(crate) fn for_histogram(bounds: usize) -> Self {
        Self::new(bounds.saturating_add(1))
    }

    /// Redacts the filtered attributes of every stored exemplar with `policy` before bounding.
    #[cfg(feature = "redaction")]
    #[must_use]
    pub(crate) fn with_policy(mut self, policy: Arc<AttributePolicy>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Number of slots.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no production caller; used by tests")
    )]
    pub(crate) fn slots(&self) -> usize {
        self.occupied.len()
    }

    /// Offers `value`, measured in `bucket`, to the reservoir.
    ///
    /// Nothing is stored unless `cx` holds a sampled span and `value` is finite. The exemplar is
    /// timestamped from `clock` (zero for a reading before the epoch). The filtered attributes
    /// come from `filtered` and are bounded to [`MAX_EXEMPLAR_ATTRIBUTES`] attributes and
    /// [`MAX_EXEMPLAR_ATTRIBUTE_BYTES`] bytes.
    ///
    /// An out-of-range bucket, or an occupied slot within [`MIN_REPLACE_INTERVAL_NANOS`] of the
    /// last store, is rejected from atomics: it takes no lock and never calls `filtered`. An offer
    /// that passes calls `filtered` once, outside the lock, and the decision is re-checked under
    /// the lock before the store.
    pub(crate) fn offer<'a>(
        &self,
        bucket: usize,
        value: f64,
        cx: &Context,
        filtered: impl FnOnce() -> Cow<'a, Attributes>,
        clock: &dyn Clock,
    ) -> Offered {
        let Some(span) = cx.span_context().filter(|s| s.sampled) else {
            return Offered::NotSampled;
        };
        if !value.is_finite() {
            return Offered::Invalid;
        }
        let now = u64::try_from(clock.now_unix_nanos()).unwrap_or(0);
        // Lock-free early exit, so a rejected offer never pays for the lock, the filtered
        // attributes or redaction.
        if let Some(early) = self.precheck(bucket, now) {
            return early;
        }
        let exemplar = Exemplar::new(
            value,
            now,
            span.trace_id,
            span.span_id,
            self.bounded(&filtered()),
        );
        let mut state = self.lock();
        let verdict = state.permit(bucket, now);
        if matches!(verdict, Offered::Stored | Offered::Replaced)
            && let Some(slot) = state.slots.get_mut(bucket)
        {
            *slot = Some(exemplar);
            state.last_store = Some(now);
            self.last_store_hint.store(now, Ordering::Release);
            if let Some(flag) = self.occupied.get(bucket) {
                flag.store(true, Ordering::Release);
            }
        }
        verdict
    }

    /// The verdict for `bucket` at `now` when it is a rejection that needs no lock: `Invalid` for
    /// an out-of-range bucket, `RateLimited` for an occupied slot within the interval. `None`
    /// means the offer may store and the locked check decides.
    ///
    /// The flags only ever turn on, so a stale read errs towards `None`; the hint can never
    /// reject an empty slot, which always fills.
    fn precheck(&self, bucket: usize, now: u64) -> Option<Offered> {
        let Some(flag) = self.occupied.get(bucket) else {
            return Some(Offered::Invalid);
        };
        if !flag.load(Ordering::Acquire) {
            return None;
        }
        let last = self.last_store_hint.load(Ordering::Acquire);
        // `NO_STORE` defers to the lock, which also covers a real store at `u64::MAX` ns.
        if last == NO_STORE || now.saturating_sub(last) >= MIN_REPLACE_INTERVAL_NANOS {
            return None;
        }
        Some(Offered::RateLimited)
    }

    /// The stored exemplars with their bucket index, sorted by bucket then time.
    pub(crate) fn snapshot(&self) -> Vec<(usize, Exemplar)> {
        let state = self.lock();
        let mut out: Vec<(usize, Exemplar)> = state
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.clone().map(|e| (i, e)))
            .collect();
        out.sort_by_key(|(bucket, e)| (*bucket, e.time_unix_nano()));
        out
    }

    /// Redacts (feature `redaction`, when a policy is set) and then bounds `filtered`.
    ///
    /// Attributes are kept in key order until one would exceed a limit; it and every later one
    /// are dropped.
    fn bounded(&self, filtered: &Attributes) -> Attributes {
        #[cfg(feature = "redaction")]
        let redacted = self.policy.as_ref().map(|p| p.apply(filtered).0);
        #[cfg(feature = "redaction")]
        let source = redacted.as_ref().unwrap_or(filtered);
        #[cfg(not(feature = "redaction"))]
        let source = filtered;

        let mut bytes = 0_usize;
        let mut kept = Vec::new();
        for (key, value) in source {
            let total = bytes
                .saturating_add(key.as_str().len())
                .saturating_add(value_bytes(value));
            if kept.len() >= MAX_EXEMPLAR_ATTRIBUTES || total > MAX_EXEMPLAR_ATTRIBUTE_BYTES {
                break;
            }
            bytes = total;
            kept.push((key.clone(), value.clone()));
        }
        Attributes::from_pairs(kept)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Bytes a value counts against [`MAX_EXEMPLAR_ATTRIBUTE_BYTES`].
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Str(s) => s.len(),
        Value::Int(_) | Value::Float(_) => 8,
        Value::Bool(_) => 1,
        Value::Strs(items) => items.iter().map(String::len).fold(0, usize::saturating_add),
    }
}

impl fmt::Debug for ExemplarReservoir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("ExemplarReservoir")
            .field("slots", &state.slots.len())
            .field("stored", &state.slots.iter().flatten().count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use pawells_core::clock::ManualClock;
    use pawells_core::testing::{XorShift, assert_debug_no_sentinel};

    use super::*;
    use crate::attributes::Key;
    use crate::context::SpanContext;
    use crate::ids::{SpanId, TraceId};

    const SECOND: Duration = Duration::from_secs(1);

    fn cx(sampled: bool, n: u8) -> Context {
        let trace = TraceId::from_bytes([n.max(1); 16]).unwrap();
        let span = SpanId::from_bytes([n.max(1); 8]).unwrap();
        Context::with_span(SpanContext::new(trace, span, sampled))
    }

    fn attrs(pairs: &[(&str, Value)]) -> Attributes {
        Attributes::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (Key::new(*k).unwrap(), v.clone())),
        )
    }

    #[test]
    fn assert_send_sync() {
        fn check<T: Send + Sync>() {}
        check::<ExemplarReservoir>();
    }

    #[test]
    fn unsampled_and_absent_contexts_store_nothing() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(5);
        let none = Attributes::new();
        assert_eq!(
            r.offer(0, 1.0, &cx(false, 1), || Cow::Borrowed(&none), &clock),
            Offered::NotSampled
        );
        assert_eq!(
            r.offer(0, 1.0, &Context::empty(), || Cow::Borrowed(&none), &clock),
            Offered::NotSampled
        );
        assert!(r.snapshot().is_empty());
    }

    #[test]
    fn invalid_offers_store_nothing() {
        let r = ExemplarReservoir::for_histogram(2);
        assert_eq!(r.slots(), 3);
        let clock = ManualClock::new(0);
        let none = Attributes::new();
        assert_eq!(
            r.offer(3, 1.0, &cx(true, 1), || Cow::Borrowed(&none), &clock),
            Offered::Invalid
        );
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                r.offer(0, bad, &cx(true, 1), || Cow::Borrowed(&none), &clock),
                Offered::Invalid
            );
        }
        assert!(r.snapshot().is_empty());
    }

    #[test]
    fn empty_slot_fills_and_replacement_waits_a_second() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(10 * 1_000_000_000);
        let none = Attributes::new();
        assert_eq!(
            r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&none), &clock),
            Offered::Stored
        );
        clock.advance(Duration::from_millis(999));
        assert_eq!(
            r.offer(0, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
        assert_eq!(r.snapshot()[0].1.value(), 1.0);
        clock.advance(Duration::from_millis(1));
        assert_eq!(
            r.offer(0, 3.0, &cx(true, 3), || Cow::Borrowed(&none), &clock),
            Offered::Replaced
        );
        let snap = r.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].1.value(), 3.0);
        assert_eq!(snap[0].1.time_unix_nano(), 11_000_000_000);
        // The interval restarts at the replacement.
        clock.advance(Duration::from_millis(999));
        assert_eq!(
            r.offer(0, 4.0, &cx(true, 4), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
        clock.advance(SECOND);
        assert_eq!(
            r.offer(0, 5.0, &cx(true, 5), || Cow::Borrowed(&none), &clock),
            Offered::Replaced
        );
    }

    #[test]
    fn the_limit_is_per_series_not_per_bucket() {
        let r = ExemplarReservoir::for_histogram(2);
        let clock = ManualClock::new(0);
        let none = Attributes::new();
        for bucket in 0..3 {
            assert_eq!(
                r.offer(bucket, 1.0, &cx(true, 1), || Cow::Borrowed(&none), &clock),
                Offered::Stored
            );
        }
        assert_eq!(
            r.offer(1, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
        clock.advance(SECOND);
        assert_eq!(
            r.offer(1, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::Replaced
        );
        // One replacement used the second; the other occupied buckets wait.
        assert_eq!(
            r.offer(2, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
    }

    #[test]
    fn backwards_clock_never_replaces() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(5_000_000_000);
        let none = Attributes::new();
        r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&none), &clock);
        clock.set_unix_nanos(1);
        assert_eq!(
            r.offer(0, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
        clock.set_unix_nanos(-5);
        assert_eq!(
            r.offer(0, 2.0, &cx(true, 2), || Cow::Borrowed(&none), &clock),
            Offered::RateLimited
        );
    }

    #[test]
    fn attributes_are_bounded_by_count() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(0);
        let many: Vec<(String, Value)> = (0..20)
            .map(|i| (format!("k{i:02}"), Value::from(i)))
            .collect();
        let many = Attributes::from_pairs(many.into_iter().map(|(k, v)| (Key::new(k).unwrap(), v)));
        r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&many), &clock);
        let kept = r.snapshot()[0].1.filtered_attributes().clone();
        let keys: Vec<&str> = kept.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["k00", "k01", "k02", "k03", "k04", "k05", "k06", "k07"]
        );
    }

    #[test]
    fn attributes_are_bounded_by_bytes() {
        let at = |text_len: usize| {
            let r = ExemplarReservoir::for_counter();
            let clock = ManualClock::new(0);
            let a = attrs(&[
                ("a", Value::Str("x".repeat(text_len))),
                ("b", Value::from(1)),
            ]);
            r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&a), &clock);
            r.snapshot()[0].1.filtered_attributes().len()
        };
        // "a" + 253 = 254 bytes, "b" + 8 = 9 more would reach 263.
        assert_eq!(at(253), 1);
        // "a" + 247 = 248, then "b" + 8 = 257 > 256.
        assert_eq!(at(247), 1);
        // 246 + 1 = 247, +9 = 256 fits exactly.
        assert_eq!(at(246), 2);
        // A first attribute over the limit empties the set.
        assert_eq!(at(256), 0);
    }

    #[test]
    fn byte_accounting_per_value_kind() {
        assert_eq!(value_bytes(&Value::from("abc")), 3);
        assert_eq!(value_bytes(&Value::Int(1)), 8);
        assert_eq!(value_bytes(&Value::Float(1.0)), 8);
        assert_eq!(value_bytes(&Value::Bool(true)), 1);
        assert_eq!(value_bytes(&Value::from(vec!["ab", "c"])), 3);
    }

    #[test]
    fn snapshot_is_sorted_by_bucket_and_deterministic() {
        let build = || {
            let r = ExemplarReservoir::for_histogram(4);
            let clock = ManualClock::new(100);
            let none = Attributes::new();
            for bucket in [3, 0, 4, 1] {
                clock.advance(Duration::from_nanos(7));
                r.offer(
                    bucket,
                    bucket as f64,
                    &cx(true, 9),
                    || Cow::Borrowed(&none),
                    &clock,
                );
            }
            r.snapshot()
        };
        let snap = build();
        let buckets: Vec<usize> = snap.iter().map(|(b, _)| *b).collect();
        assert_eq!(buckets, [0, 1, 3, 4]);
        assert_eq!(snap, build());
    }

    #[test]
    fn exemplar_carries_span_and_value() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(42);
        let c = cx(true, 7);
        r.offer(0, 2.5, &c, || Cow::Owned(Attributes::new()), &clock);
        let e = &r.snapshot()[0].1;
        let span = c.span_context().unwrap();
        assert_eq!(e.value(), 2.5);
        assert_eq!(e.time_unix_nano(), 42);
        assert_eq!(e.trace_id(), span.trace_id);
        assert_eq!(e.span_id(), span.span_id);
    }

    #[test]
    fn eight_threads_never_exceed_one_slot_per_bucket() {
        let r = Arc::new(ExemplarReservoir::for_histogram(3));
        let clock = Arc::new(ManualClock::new(0));
        let handles: Vec<_> = (0..8_u8)
            .map(|t| {
                let (r, clock) = (Arc::clone(&r), Arc::clone(&clock));
                thread::spawn(move || {
                    let mut rng = XorShift::new(0x9A00 + u64::from(t));
                    let context = cx(true, t + 1);
                    for _ in 0..500 {
                        let bucket = usize::try_from(rng.next_u64() % 4).unwrap();
                        clock.advance(Duration::from_millis(rng.next_u64() % 400));
                        r.offer(
                            bucket,
                            1.0,
                            &context,
                            || Cow::Owned(Attributes::new()),
                            clock.as_ref(),
                        );
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let snap = r.snapshot();
        assert!(snap.len() <= 4);
        let mut buckets: Vec<usize> = snap.iter().map(|(b, _)| *b).collect();
        buckets.dedup();
        assert_eq!(buckets.len(), snap.len());
    }

    /// Fixed-seed property: whatever the sequence, replacements are at least a second apart and
    /// the stored set stays within bounds.
    #[test]
    fn property_replacements_are_a_second_apart() {
        let mut rng = XorShift::new(0x00E7_E3A1);
        for _ in 0..50 {
            let r = ExemplarReservoir::for_histogram(5);
            let clock = ManualClock::new(0);
            let mut stored_times: Vec<u64> = Vec::new();
            let mut occupied = [false; 6];
            for _ in 0..200 {
                clock.advance(Duration::from_millis(rng.next_u64() % 700));
                let bucket = usize::try_from(rng.next_u64() % 6).unwrap();
                let sampled = !rng.next_u64().is_multiple_of(4);
                let outcome = r.offer(
                    bucket,
                    1.0,
                    &cx(sampled, 3),
                    || Cow::Owned(Attributes::new()),
                    &clock,
                );
                let now = u64::try_from(clock.now_unix_nanos()).unwrap();
                match outcome {
                    Offered::Stored => {
                        assert!(sampled && !occupied[bucket]);
                        occupied[bucket] = true;
                        stored_times.push(now);
                    }
                    Offered::Replaced => {
                        assert!(sampled && occupied[bucket]);
                        let last = stored_times.last().copied().unwrap();
                        assert!(now - last >= MIN_REPLACE_INTERVAL_NANOS);
                        stored_times.push(now);
                    }
                    Offered::NotSampled => assert!(!sampled),
                    Offered::RateLimited => assert!(sampled && occupied[bucket]),
                    Offered::Invalid => unreachable!("inputs are valid"),
                }
            }
            assert!(r.snapshot().len() <= 6);
        }
    }

    #[test]
    fn rejected_offers_never_evaluate_the_filtered_attributes() {
        let r = ExemplarReservoir::for_histogram(1);
        let clock = ManualClock::new(10 * 1_000_000_000);
        let calls = std::cell::Cell::new(0_u32);
        let counted = || {
            calls.set(calls.get() + 1);
            Cow::Owned(Attributes::new())
        };
        assert_eq!(
            r.offer(0, 1.0, &cx(true, 1), counted, &clock),
            Offered::Stored
        );
        assert_eq!(calls.get(), 1);
        // Occupied and inside the interval: rate-limited without the closure or the lock (the
        // test holds the lock, so a locking path would block).
        clock.advance(Duration::from_millis(500));
        let held = r.state.lock().unwrap();
        assert_eq!(
            r.offer(0, 2.0, &cx(true, 2), counted, &clock),
            Offered::RateLimited
        );
        // Out of range, unsampled and non-finite offers skip it too.
        assert_eq!(
            r.offer(2, 2.0, &cx(true, 2), counted, &clock),
            Offered::Invalid
        );
        assert_eq!(
            r.offer(0, 2.0, &cx(false, 2), counted, &clock),
            Offered::NotSampled
        );
        assert_eq!(
            r.offer(0, f64::NAN, &cx(true, 2), counted, &clock),
            Offered::Invalid
        );
        drop(held);
        assert_eq!(calls.get(), 1);
        // An empty slot is never rate-limited, even right after a store.
        assert_eq!(
            r.offer(1, 3.0, &cx(true, 3), counted, &clock),
            Offered::Stored
        );
        assert_eq!(calls.get(), 2);
        clock.advance(SECOND);
        assert_eq!(
            r.offer(0, 4.0, &cx(true, 4), counted, &clock),
            Offered::Replaced
        );
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn debug_is_value_free() {
        let r = ExemplarReservoir::for_counter();
        let clock = ManualClock::new(0);
        let a = attrs(&[("k", Value::from("SENTINEL_9f3a"))]);
        r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&a), &clock);
        assert_debug_no_sentinel(&r, "SENTINEL_9f3a");
        assert_eq!(
            format!("{r:?}"),
            "ExemplarReservoir { slots: 1, stored: 1 }"
        );
    }

    #[test]
    fn poisoned_lock_is_recovered() {
        let r = Arc::new(ExemplarReservoir::for_counter());
        let r2 = Arc::clone(&r);
        let _ = thread::spawn(move || {
            let _guard = r2.state.lock().unwrap();
            panic!("poison");
        })
        .join();
        let clock = ManualClock::new(0);
        assert_eq!(
            r.offer(
                0,
                1.0,
                &cx(true, 1),
                || Cow::Owned(Attributes::new()),
                &clock
            ),
            Offered::Stored
        );
    }

    #[cfg(feature = "redaction")]
    #[test]
    fn redaction_policy_applies_before_bounding() {
        let policy = Arc::new(AttributePolicy::default());
        let r = ExemplarReservoir::for_counter().with_policy(policy);
        let clock = ManualClock::new(0);
        let a = attrs(&[
            ("password", Value::from("hunter2")),
            ("user", Value::from("alice")),
        ]);
        r.offer(0, 1.0, &cx(true, 1), || Cow::Borrowed(&a), &clock);
        let kept = r.snapshot()[0].1.filtered_attributes().clone();
        assert_ne!(kept.get("password"), Some(&Value::from("hunter2")));
        assert_eq!(kept.get("user"), Some(&Value::from("alice")));
    }
}
