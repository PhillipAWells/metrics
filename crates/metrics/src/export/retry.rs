//! Response classification and retry state.
//!
//! [`classify_status`] and [`classify_error`] turn one attempt into a [`Verdict`] following the
//! OTLP rule, and [`RetryState`] decides how long to wait before the next attempt. Both are pure
//! and sans-io: randomness is passed in and nothing sleeps, so the caller owns the clock.

use std::time::Duration;

use pawells_core::resilience::{Backoff, ResilienceError};

use super::{ExportError, TransportError};

/// The longest delay a server-requested or computed retry may wait.
const MAX_DELAY: Duration = Duration::from_secs(60);

/// The default number of retries after the first attempt.
const DEFAULT_MAX_RETRIES: u32 = 3;

/// How one attempt ended.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Verdict, classify_status};
///
/// assert_eq!(classify_status(200, None), Verdict::Success);
/// assert!(classify_status(503, None).is_retryable());
/// assert_eq!(classify_status(400, None), Verdict::Permanent);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// The collector accepted the request.
    Success,
    /// The attempt failed in a way a later attempt may fix.
    Retryable {
        /// The delay the server asked for (`Retry-After`), capped at 60 s.
        after: Option<Duration>,
    },
    /// The attempt failed in a way retrying cannot fix.
    Permanent,
}

impl Verdict {
    /// Whether the verdict is [`Verdict::Retryable`].
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Verdict::Retryable { .. })
    }

    /// Converts to the exporter result: `Success` to `Ok`, the others to the matching
    /// [`ExportError`].
    ///
    /// # Errors
    ///
    /// [`ExportError::Retryable`] (keeping `after`) or [`ExportError::Permanent`].
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{ExportError, Verdict, classify_status};
    /// use std::time::Duration;
    ///
    /// assert_eq!(classify_status(204, None).into_result(), Ok(()));
    /// assert_eq!(
    ///     classify_status(429, Some("2")).into_result(),
    ///     Err(ExportError::Retryable { after: Some(Duration::from_secs(2)) }),
    /// );
    /// assert_eq!(Verdict::Permanent.into_result(), Err(ExportError::Permanent));
    /// ```
    pub const fn into_result(self) -> Result<(), ExportError> {
        match self {
            Verdict::Success => Ok(()),
            Verdict::Retryable { after } => Err(ExportError::Retryable { after }),
            Verdict::Permanent => Err(ExportError::Permanent),
        }
    }
}

/// Classifies an HTTP status and an optional `Retry-After` header value.
///
/// `200` to `299` is success. `408`, `429`, `502`, `503` and `504` are retryable (the OTLP
/// rule). Every other status, including other `4xx`, `5xx` such as `500` and `501`, and every
/// `3xx` (redirects are never followed), is permanent. `retry_after` is read only as decimal
/// seconds and capped at 60 s; an HTTP date or any other text is ignored.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Verdict, classify_status};
/// use std::time::Duration;
///
/// assert_eq!(
///     classify_status(503, Some("120")),
///     Verdict::Retryable { after: Some(Duration::from_secs(60)) },
/// );
/// assert_eq!(
///     classify_status(503, Some("Wed, 21 Oct 2026 07:28:00 GMT")),
///     Verdict::Retryable { after: None },
/// );
/// assert_eq!(classify_status(500, None), Verdict::Permanent);
/// assert_eq!(classify_status(301, None), Verdict::Permanent);
/// ```
#[must_use]
pub fn classify_status(status: u16, retry_after: Option<&str>) -> Verdict {
    match status {
        200..=299 => Verdict::Success,
        408 | 429 | 502 | 503 | 504 => Verdict::Retryable {
            after: retry_after.and_then(parse_retry_after),
        },
        _ => Verdict::Permanent,
    }
}

/// Classifies a transport failure: `Connect`, `Timeout` and `Io` are retryable (with no
/// delay), every other error is permanent.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{TransportError, Verdict, classify_error};
///
/// assert_eq!(classify_error(TransportError::Io), Verdict::Retryable { after: None });
/// assert_eq!(classify_error(TransportError::Tls), Verdict::Permanent);
/// ```
#[must_use]
pub const fn classify_error(error: TransportError) -> Verdict {
    match error {
        TransportError::Connect | TransportError::Timeout | TransportError::Io => {
            Verdict::Retryable { after: None }
        }
        _ => Verdict::Permanent,
    }
}

/// Parses decimal seconds (ASCII digits only, surrounding blanks allowed) and caps at 60 s.
fn parse_retry_after(value: &str) -> Option<Duration> {
    let digits = value.trim_matches([' ', '\t']);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let cap = MAX_DELAY.as_secs();
    let seconds = digits.bytes().fold(0_u64, |acc, b| {
        acc.saturating_mul(10)
            .saturating_add(u64::from(b.saturating_sub(b'0')))
            .min(cap)
    });
    Some(Duration::from_secs(seconds.min(cap)))
}

/// How many retries are allowed and how long to wait between them.
///
/// The default allows 3 retries after the first attempt with the [`Backoff`] default
/// (exponential, 1 s initial delay, 30 s cap, multiplier 2, jitter 0.2).
///
/// # Examples
///
/// ```
/// use pawells_core::resilience::Backoff;
/// use pawells_metrics::RetryPolicy;
/// use std::time::Duration;
///
/// let policy = RetryPolicy::default();
/// assert_eq!(policy.max_retries(), 3);
///
/// let custom = RetryPolicy::new(5, Backoff::default().with_initial_delay(Duration::from_millis(100)))?;
/// assert_eq!(custom.max_retries(), 5);
/// assert!(RetryPolicy::new(1, Backoff::default().with_jitter(2.0)).is_err());
/// # Ok::<(), pawells_core::resilience::ResilienceError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    max_retries: u32,
    backoff: Backoff,
}

impl RetryPolicy {
    /// A policy allowing `max_retries` retries with `backoff`.
    ///
    /// # Errors
    ///
    /// The [`ResilienceError`] from [`Backoff::validate`] when `backoff` is invalid.
    pub fn new(max_retries: u32, backoff: Backoff) -> Result<Self, ResilienceError> {
        backoff.validate()?;
        Ok(Self {
            max_retries,
            backoff,
        })
    }

    /// The number of retries after the first attempt.
    #[must_use]
    pub const fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// The backoff curve.
    #[must_use]
    pub const fn backoff(&self) -> &Backoff {
        &self.backoff
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            backoff: Backoff::default(),
        }
    }
}

/// The retries used so far for one batch.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{RetryPolicy, RetryState, Verdict};
/// use std::time::Duration;
///
/// let mut state = RetryState::new(RetryPolicy::default());
/// let retry = Verdict::Retryable { after: Some(Duration::from_secs(7)) };
/// assert_eq!(state.next_delay(&retry, || 0.5), Some(Duration::from_secs(7)));
/// assert_eq!(state.retries(), 1);
/// assert_eq!(state.next_delay(&Verdict::Permanent, || 0.5), None);
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryState {
    policy: RetryPolicy,
    retries: u32,
}

impl RetryState {
    /// A fresh state with no retries used.
    #[must_use]
    pub const fn new(policy: RetryPolicy) -> Self {
        Self { policy, retries: 0 }
    }

    /// The retries granted so far.
    #[must_use]
    pub const fn retries(&self) -> u32 {
        self.retries
    }

    /// The delay before the next attempt, or `None` when the verdict is not retryable or the
    /// retries are used up.
    ///
    /// A `Retryable` verdict with `after` waits that long (capped at 60 s); otherwise the delay
    /// follows the backoff for the current attempt, with `random` (a value in `[0, 1)`) as the
    /// jitter source, called at most once. A granted retry counts; a refusal does not.
    pub fn next_delay(
        &mut self,
        verdict: &Verdict,
        random: impl FnOnce() -> f64,
    ) -> Option<Duration> {
        let Verdict::Retryable { after } = verdict else {
            return None;
        };
        if self.retries >= self.policy.max_retries {
            return None;
        }
        let delay = match after {
            Some(after) => *after,
            None => self.policy.backoff.delay(self.retries, random),
        };
        self.retries = self.retries.saturating_add(1);
        Some(delay.min(MAX_DELAY))
    }
}
