//! Trace and span identifiers and their generators.
//!
//! A [`TraceId`] is 16 bytes and a [`SpanId`] 8 bytes, both never all-zero. Their text form is
//! strictly 32 and 16 lowercase hex digits. Generators draw bytes from an injected
//! [`Entropy`], so a seeded source reproduces the same ids.

use std::fmt;
use std::str::FromStr;

use pawells_core::encoding::hex;
use pawells_core::ids::{Entropy, IdError};

/// How many times a generator redraws after an all-zero draw before forcing a non-zero byte.
const MAX_REDRAWS: usize = 4;

/// Parses exactly `2 * N` lowercase hex digits into `N` non-zero-checked bytes.
///
/// Upper case is rejected before decoding because `hex::decode` accepts both cases.
fn parse_lower_hex<const N: usize>(text: &str) -> Result<[u8; N], IdError> {
    let bytes = text.as_bytes();
    if bytes.len() != N.saturating_mul(2) {
        return Err(IdError::InvalidLength {
            length: bytes.len(),
        });
    }
    if let Some(index) = bytes
        .iter()
        .position(|b| !matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(IdError::InvalidCharacter { index });
    }
    let decoded = hex::decode(text).map_err(|_| IdError::InvalidCharacter { index: 0 })?;
    let out: [u8; N] = decoded.try_into().map_err(|_| IdError::InvalidLength {
        length: bytes.len(),
    })?;
    if out.iter().all(|b| *b == 0) {
        return Err(IdError::OutOfRange);
    }
    Ok(out)
}

/// Fills `buf` from `entropy`, redrawing a bounded number of times while it is all zero and then
/// forcing the last byte to 1.
fn draw_non_zero<const N: usize>(entropy: &dyn Entropy) -> [u8; N] {
    let mut buf = [0u8; N];
    for _ in 0..=MAX_REDRAWS {
        entropy.fill(&mut buf);
        if buf.iter().any(|b| *b != 0) {
            return buf;
        }
    }
    if let Some(last) = buf.last_mut() {
        *last = 1;
    }
    buf
}

/// A 128-bit trace identifier. Never all-zero.
///
/// # Examples
///
/// ```
/// use pawells_metrics::TraceId;
///
/// let id: TraceId = "0af7651916cd43dd8448eb211c80319c".parse()?;
/// assert_eq!(id.to_string(), "0af7651916cd43dd8448eb211c80319c");
/// assert!("00000000000000000000000000000000".parse::<TraceId>().is_err());
/// # Ok::<(), pawells_core::ids::IdError>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TraceId(pawells_core::ids::Id128);

impl TraceId {
    /// The id for `bytes`, or `None` when they are all zero.
    pub fn from_bytes(bytes: [u8; 16]) -> Option<Self> {
        bytes
            .iter()
            .any(|b| *b != 0)
            .then(|| Self(pawells_core::ids::Id128::from_bytes(bytes)))
    }

    /// The 16 bytes of the id.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        self.0.as_bytes()
    }

    /// The id as an [`Id128`](pawells_core::ids::Id128).
    pub const fn to_id128(self) -> pawells_core::ids::Id128 {
        self.0
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0.as_bytes()))
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TraceId({self})")
    }
}

impl FromStr for TraceId {
    type Err = IdError;

    /// Parses exactly 32 lowercase hex digits.
    ///
    /// # Errors
    ///
    /// [`IdError::InvalidLength`] for a wrong length, [`IdError::InvalidCharacter`] for upper
    /// case or a non-hex byte, and [`IdError::OutOfRange`] for all zeros. The text is never echoed.
    fn from_str(s: &str) -> Result<Self, IdError> {
        parse_lower_hex::<16>(s).map(|b| Self(pawells_core::ids::Id128::from_bytes(b)))
    }
}

/// A 64-bit span identifier. Never all-zero.
///
/// # Examples
///
/// ```
/// use pawells_metrics::SpanId;
///
/// let id: SpanId = "b7ad6b7169203331".parse()?;
/// assert_eq!(id.to_string(), "b7ad6b7169203331");
/// assert!("0000000000000000".parse::<SpanId>().is_err());
/// # Ok::<(), pawells_core::ids::IdError>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpanId([u8; 8]);

impl SpanId {
    /// The id for `bytes`, or `None` when they are all zero.
    pub fn from_bytes(bytes: [u8; 8]) -> Option<Self> {
        if bytes.iter().all(|b| *b == 0) {
            None
        } else {
            Some(Self(bytes))
        }
    }

    /// The 8 bytes of the id.
    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}

impl fmt::Display for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

impl fmt::Debug for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpanId({self})")
    }
}

impl FromStr for SpanId {
    type Err = IdError;

    /// Parses exactly 16 lowercase hex digits.
    ///
    /// # Errors
    ///
    /// [`IdError::InvalidLength`] for a wrong length, [`IdError::InvalidCharacter`] for upper
    /// case or a non-hex byte, and [`IdError::OutOfRange`] for all zeros. The text is never echoed.
    fn from_str(s: &str) -> Result<Self, IdError> {
        parse_lower_hex::<8>(s).map(Self)
    }
}

/// A source of trace and span ids. Implementations never return an all-zero id.
pub trait IdGenerator: Send + Sync {
    /// A new trace id.
    fn new_trace_id(&self) -> TraceId;

    /// A new span id.
    fn new_span_id(&self) -> SpanId;
}

/// An [`IdGenerator`] that draws bytes from an injected [`Entropy`].
///
/// An all-zero draw is redrawn a bounded number of times and then fixed up by forcing a non-zero
/// byte, so generation never loops without bound.
///
/// # Examples
///
/// ```
/// use pawells_core::ids::SeededEntropy;
/// use pawells_metrics::{EntropyIds, IdGenerator};
///
/// let ids = EntropyIds::new(SeededEntropy::new(7));
/// let trace = ids.new_trace_id();
/// let span = ids.new_span_id();
/// assert_eq!(trace.to_string().len(), 32);
/// assert_eq!(span.to_string().len(), 16);
/// ```
#[derive(Debug)]
pub struct EntropyIds<E: Entropy + Send + Sync> {
    entropy: E,
}

impl<E: Entropy + Send + Sync> EntropyIds<E> {
    /// A generator drawing from `entropy`.
    pub fn new(entropy: E) -> Self {
        Self { entropy }
    }
}

impl<E: Entropy + Send + Sync> IdGenerator for EntropyIds<E> {
    fn new_trace_id(&self) -> TraceId {
        TraceId(pawells_core::ids::Id128::from_bytes(draw_non_zero::<16>(
            &self.entropy,
        )))
    }

    fn new_span_id(&self) -> SpanId {
        SpanId(draw_non_zero::<8>(&self.entropy))
    }
}
