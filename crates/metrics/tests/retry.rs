//! Response classification and retry state.

use std::time::Duration;

use pawells_core::resilience::Backoff;
use pawells_metrics::{
    ExportError, RetryPolicy, RetryState, TransportError, Verdict, classify_error, classify_status,
};

const RETRY: Verdict = Verdict::Retryable { after: None };

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn status_classification_table() {
    let table: &[(u16, Verdict)] = &[
        (100, Verdict::Permanent),
        (101, Verdict::Permanent),
        (200, Verdict::Success),
        (201, Verdict::Success),
        (202, Verdict::Success),
        (204, Verdict::Success),
        (206, Verdict::Success),
        (299, Verdict::Success),
        (300, Verdict::Permanent),
        (301, Verdict::Permanent),
        (302, Verdict::Permanent),
        (303, Verdict::Permanent),
        (304, Verdict::Permanent),
        (307, Verdict::Permanent),
        (308, Verdict::Permanent),
        (400, Verdict::Permanent),
        (401, Verdict::Permanent),
        (403, Verdict::Permanent),
        (404, Verdict::Permanent),
        (405, Verdict::Permanent),
        (408, RETRY),
        (409, Verdict::Permanent),
        (410, Verdict::Permanent),
        (413, Verdict::Permanent),
        (415, Verdict::Permanent),
        (422, Verdict::Permanent),
        (429, RETRY),
        (451, Verdict::Permanent),
        (499, Verdict::Permanent),
        (500, Verdict::Permanent),
        (501, Verdict::Permanent),
        (502, RETRY),
        (503, RETRY),
        (504, RETRY),
        (505, Verdict::Permanent),
        (507, Verdict::Permanent),
        (511, Verdict::Permanent),
        (599, Verdict::Permanent),
        (0, Verdict::Permanent),
        (600, Verdict::Permanent),
        (u16::MAX, Verdict::Permanent),
    ];
    assert!(table.len() >= 40);
    for (status, expected) in table {
        assert_eq!(classify_status(*status, None), *expected, "status {status}");
    }
}

#[test]
fn retry_after_seconds_is_capped_at_60() {
    let cases = [
        ("0", 0),
        ("1", 1),
        ("5", 5),
        (" 7 ", 7),
        ("060", 60),
        ("60", 60),
        ("61", 60),
        ("3600", 60),
        ("99999999999999999999999999", 60),
    ];
    for (text, seconds) in cases {
        assert_eq!(
            classify_status(429, Some(text)),
            Verdict::Retryable {
                after: Some(secs(seconds))
            },
            "{text:?}"
        );
    }
    // The header is read only for retryable statuses.
    assert_eq!(classify_status(400, Some("5")), Verdict::Permanent);
    assert_eq!(classify_status(200, Some("5")), Verdict::Success);
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

#[test]
fn retry_after_garbage_is_ignored_fixed_seed_fuzz() {
    for fixed in [
        "",
        " ",
        "-1",
        "+5",
        "1.5",
        "1e3",
        "0x10",
        "five",
        "Wed, 21 Oct 2026 07:28:00 GMT",
        "5 seconds",
        "\u{663}",
        "NaN",
    ] {
        assert_eq!(classify_status(503, Some(fixed)), RETRY, "{fixed:?}");
    }
    let alphabet: Vec<char> = "0123456789 .-+eE:,GMTabc\t\u{e9}\u{663}".chars().collect();
    let mut rng = Lcg(0x5EED_1234);
    for _ in 0..5000 {
        let len = usize::try_from(rng.next() % 24).unwrap_or(0);
        let text: String = (0..len)
            .map(|_| alphabet[usize::try_from(rng.next()).unwrap_or(0) % alphabet.len()])
            .collect();
        let pure_digits = {
            let t = text.trim_matches([' ', '\t']);
            !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
        };
        match classify_status(503, Some(&text)) {
            Verdict::Retryable { after: None } => assert!(!pure_digits, "{text:?}"),
            Verdict::Retryable { after: Some(d) } => {
                assert!(pure_digits, "{text:?}");
                assert!(d <= secs(60));
            }
            other => panic!("unexpected {other:?} for {text:?}"),
        }
    }
}

/// A policy with jitter 0.5 so the injected randomness moves the delay.
fn jitter_policy() -> RetryPolicy {
    let backoff = Backoff::default()
        .with_initial_delay(Duration::from_millis(1000))
        .with_max_delay(Duration::from_secs(30))
        .with_multiplier(2.0)
        .with_jitter(0.5);
    RetryPolicy::new(3, backoff).expect("valid")
}

#[test]
fn delays_follow_the_backoff_with_injected_randomness() {
    let mut state = RetryState::new(jitter_policy());
    // Stored vector: base 1000, 2000, 4000 ms with jitter 0.5 and random 0.0, 0.5, 1.0.
    let randoms = [0.0, 0.5, 1.0];
    let expected = [500_u64, 2000, 6000];
    let got: Vec<Duration> = randoms
        .iter()
        .map(|r| state.next_delay(&RETRY, || *r).expect("retry"))
        .collect();
    let want: Vec<Duration> = expected.iter().map(|m| Duration::from_millis(*m)).collect();
    assert_eq!(got, want);

    // Default policy without jitter noise (random 0.5 means no offset).
    let mut state = RetryState::new(RetryPolicy::default());
    let defaults: Vec<Duration> = (0..3)
        .map(|_| state.next_delay(&RETRY, || 0.5).expect("retry"))
        .collect();
    assert_eq!(defaults, vec![secs(1), secs(2), secs(4)]);
}

#[test]
fn after_overrides_the_backoff() {
    let mut state = RetryState::new(jitter_policy());
    let asked = Verdict::Retryable {
        after: Some(secs(9)),
    };
    assert_eq!(state.next_delay(&asked, || 1.0), Some(secs(9)));
    // The override still counts as a retry; the next delay uses attempt 1.
    assert_eq!(state.retries(), 1);
    assert_eq!(
        state.next_delay(&RETRY, || 0.5),
        Some(Duration::from_millis(2000))
    );
    // A direct verdict above the cap is capped too.
    let mut state = RetryState::new(RetryPolicy::default());
    let long = Verdict::Retryable {
        after: Some(secs(500)),
    };
    assert_eq!(state.next_delay(&long, || 0.5), Some(secs(60)));
}

#[test]
fn retries_are_exhausted_after_three() {
    let mut state = RetryState::new(RetryPolicy::default());
    for _ in 0..3 {
        assert!(state.next_delay(&RETRY, || 0.5).is_some());
    }
    assert_eq!(state.next_delay(&RETRY, || 0.5), None);
    assert_eq!(state.next_delay(&RETRY, || 0.5), None);
    assert_eq!(state.retries(), 3);

    let mut none = RetryState::new(RetryPolicy::new(0, Backoff::default()).expect("valid"));
    assert_eq!(none.next_delay(&RETRY, || 0.5), None);
}

#[test]
fn permanent_never_retries() {
    let mut state = RetryState::new(RetryPolicy::default());
    let mut called = false;
    assert_eq!(
        state.next_delay(&Verdict::Permanent, || {
            called = true;
            0.5
        }),
        None
    );
    assert_eq!(state.next_delay(&Verdict::Success, || 0.5), None);
    assert!(!called);
    assert_eq!(state.retries(), 0);
}

#[test]
fn error_classification_table() {
    let table = [
        (TransportError::Connect, RETRY),
        (TransportError::Timeout, RETRY),
        (TransportError::Io, RETRY),
        (TransportError::Tls, Verdict::Permanent),
        (TransportError::Protocol, Verdict::Permanent),
        (TransportError::TooLarge, Verdict::Permanent),
        (TransportError::Invalid, Verdict::Permanent),
    ];
    for (error, expected) in table {
        assert_eq!(classify_error(error), expected, "{error:?}");
    }
}

#[test]
fn verdict_converts_to_export_error() {
    assert_eq!(Verdict::Success.into_result(), Ok(()));
    assert_eq!(
        classify_status(503, Some("3")).into_result(),
        Err(ExportError::Retryable {
            after: Some(secs(3))
        })
    );
    assert_eq!(
        Verdict::Permanent.into_result(),
        Err(ExportError::Permanent)
    );
}

#[test]
fn invalid_backoff_is_rejected() {
    assert!(RetryPolicy::new(3, Backoff::default().with_multiplier(0.5)).is_err());
    assert!(RetryPolicy::new(3, Backoff::default().with_jitter(f64::NAN)).is_err());
}
