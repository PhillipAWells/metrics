//! Sans-io batch queue (M2-3c).

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pawells_metrics::{BatchQueue, Outcome, PushOutcome, QueueConfig};

const SEC: u64 = 1_000_000_000;

fn config(capacity: usize, max_batch: usize) -> QueueConfig {
    QueueConfig::default()
        .with_capacity(capacity)
        .with_max_batch(max_batch)
        .with_interval(Duration::from_secs(5))
}

#[test]
fn push_beyond_capacity_drops_the_newest() {
    let mut q = BatchQueue::new(config(2, 10));
    assert_eq!(q.push(1, 0), PushOutcome::Accepted);
    assert_eq!(q.push(2, 0), PushOutcome::Accepted);
    assert_eq!(q.push(3, 0), PushOutcome::DroppedNewest);
    assert_eq!(q.len(), 2);
    assert_eq!(q.dropped(), 1);
    let b = q.poll_force(0).unwrap();
    assert_eq!(b.items(), &[1, 2]);
}

#[test]
fn poll_waits_for_interval_or_max_batch() {
    let mut q = BatchQueue::new(config(10, 3));
    q.push(1, 0);
    q.push(2, SEC);
    assert!(q.poll(4 * SEC).is_none());
    let b = q.poll(5 * SEC).unwrap();
    assert_eq!(b.items(), &[1, 2]);
    q.complete(b, Outcome::Done);

    q.push(3, 10 * SEC);
    q.push(4, 10 * SEC);
    assert!(q.poll(10 * SEC).is_none());
    q.push(5, 10 * SEC);
    assert_eq!(q.poll(10 * SEC).unwrap().len(), 3);
}

#[test]
fn poll_force_returns_a_partial_batch() {
    let mut q = BatchQueue::new(config(10, 5));
    assert!(q.poll_force(0).is_none());
    q.push(1, 0);
    let b = q.poll_force(0).unwrap();
    assert_eq!(b.items(), &[1]);
}

#[test]
fn retry_returns_the_batch_unsplit_to_the_front() {
    let mut q = BatchQueue::new(config(10, 2));
    for i in 0..4 {
        q.push(i, 0);
    }
    let b = q.poll(0).unwrap();
    assert_eq!(b.items(), &[0, 1]);
    q.push(9, 0);
    q.complete(b, Outcome::Retry);
    assert_eq!(q.len(), 5);
    let again = q.poll(0).unwrap();
    assert_eq!(again.items(), &[0, 1]);
    q.complete(again, Outcome::Done);
    assert_eq!(q.dropped(), 0);
}

#[test]
fn order_is_fifo_across_batches() {
    let mut q = BatchQueue::new(config(20, 3));
    for i in 0..7 {
        q.push(i, 0);
    }
    let mut seen = Vec::new();
    while let Some(b) = q.poll_force(0) {
        seen.extend_from_slice(b.items());
        q.complete(b, Outcome::Done);
    }
    assert_eq!(seen, (0..7).collect::<Vec<_>>());
    assert!(q.is_empty());
}

#[test]
fn second_poll_while_in_flight_returns_none() {
    let mut q = BatchQueue::new(config(10, 1));
    q.push(1, 0);
    q.push(2, 0);
    let b = q.poll(0).unwrap();
    assert!(q.poll(0).is_none());
    assert!(q.poll_force(0).is_none());
    q.complete(b, Outcome::Done);
    assert!(q.poll(0).is_some());
}

#[test]
fn complete_with_a_foreign_batch_is_ignored() {
    let mut a = BatchQueue::new(config(10, 1));
    let mut b = BatchQueue::new(config(10, 1));
    a.push(1, 0);
    b.push(2, 0);
    let from_a = a.poll(0).unwrap();
    let from_b = b.poll(0).unwrap();
    a.complete(from_b, Outcome::Drop);
    assert_eq!(a.len(), 1);
    assert_eq!(a.dropped(), 0);
    assert!(a.poll_force(0).is_none());
    a.complete(from_a, Outcome::Done);
    assert!(a.is_empty());
}

#[test]
fn drop_outcome_releases_and_counts() {
    let mut q = BatchQueue::new(config(10, 2));
    q.push(1, 0);
    q.push(2, 0);
    let b = q.poll(0).unwrap();
    q.complete(b, Outcome::Drop);
    assert!(q.is_empty());
    assert_eq!(q.dropped(), 2);
}

#[test]
fn debug_prints_lengths_only() {
    let mut q = BatchQueue::new(config(10, 2));
    q.push("secret-value", 0);
    let text = format!("{q:?}");
    assert!(!text.contains("secret"));
    assert!(text.contains("queued"));
    let b = q.poll_force(0).unwrap();
    assert!(!format!("{b:?}").contains("secret"));
}

#[test]
fn queue_behind_a_mutex_survives_8_threads_x_20000_pushes() {
    let q = Arc::new(Mutex::new(BatchQueue::new(config(1000, 100))));
    let accepted = Arc::new(Mutex::new(0_u64));
    let handles: Vec<_> = (0..8_u32)
        .map(|t| {
            let q = Arc::clone(&q);
            let accepted = Arc::clone(&accepted);
            thread::spawn(move || {
                let mut ok = 0_u64;
                for i in 0..20_000_u32 {
                    let mut g = q.lock().unwrap();
                    if g.push((t, i), u64::from(i)) == PushOutcome::Accepted {
                        ok += 1;
                    }
                    if i % 97 == 0
                        && let Some(b) = g.poll_force(0)
                    {
                        g.complete(b, Outcome::Done);
                    }
                }
                *accepted.lock().unwrap() += ok;
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let g = q.lock().unwrap();
    let accepted = *accepted.lock().unwrap();
    assert_eq!(accepted + g.dropped(), 8 * 20_000);
}

#[test]
fn property_no_item_is_lost_or_duplicated() {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..50 {
        let capacity = (next() % 20 + 1) as usize;
        let max_batch = (next() % 6 + 1) as usize;
        let mut q = BatchQueue::new(config(capacity, max_batch));
        let (mut accepted, mut done, mut pushed) = (Vec::new(), Vec::new(), 0_u32);
        let mut in_flight = None;
        let mut now = 0_u64;
        for _ in 0..300 {
            now += next() % SEC;
            match next() % 4 {
                0 | 1 => {
                    if q.push(pushed, now) == PushOutcome::Accepted {
                        accepted.push(pushed);
                    }
                    pushed += 1;
                }
                2 => {
                    if in_flight.is_none() {
                        in_flight = q.poll(now);
                    } else if let Some(b) = in_flight.take() {
                        let outcome = if next() % 2 == 0 {
                            done.extend_from_slice(b.items());
                            Outcome::Done
                        } else {
                            Outcome::Retry
                        };
                        q.complete(b, outcome);
                    }
                }
                _ => {
                    if in_flight.is_none() {
                        in_flight = q.poll_force(now);
                    }
                }
            }
        }
        if let Some(b) = in_flight.take() {
            q.complete(b, Outcome::Retry);
        }
        while let Some(b) = q.poll_force(now) {
            done.extend_from_slice(b.items());
            q.complete(b, Outcome::Done);
        }
        assert_eq!(done, accepted);
    }
}
