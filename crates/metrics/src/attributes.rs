//! Attribute keys, values, the normalised attribute set and its limits.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use crate::error::TelemetryError;

/// Marker appended to a value that was cut to fit `max_value_len`.
const TRUNCATION_MARKER: &str = "...";

/// A validated attribute or label key.
///
/// A key is non-empty, at most [`Key::MAX_LEN`] bytes and has no control characters.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Key;
///
/// let key = Key::new("http.method")?;
/// assert_eq!(key.as_str(), "http.method");
/// assert!(Key::new("bad\nkey").is_err());
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(String);

impl Key {
    /// Longest accepted key in bytes.
    pub const MAX_LEN: usize = 256;

    /// Validates `key`.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::InvalidLabel`] when the key is empty, longer than [`Key::MAX_LEN`] bytes
    /// or contains a control character. The error does not carry the key.
    pub fn new(key: impl Into<String>) -> Result<Self, TelemetryError> {
        let key = key.into();
        if key.is_empty() || key.len() > Self::MAX_LEN || key.chars().any(char::is_control) {
            return Err(TelemetryError::InvalidLabel);
        }
        Ok(Self(key))
    }

    /// The key text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({:?})", self.0)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Key {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for Key {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for Key {
    type Err = TelemetryError;

    fn from_str(key: &str) -> Result<Self, Self::Err> {
        Self::new(key)
    }
}

impl TryFrom<String> for Key {
    type Error = TelemetryError;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        Self::new(key)
    }
}

/// The kind of a [`Value`], without its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValueKind {
    /// [`Value::Str`].
    Str,
    /// [`Value::Int`].
    Int,
    /// [`Value::Float`].
    Float,
    /// [`Value::Bool`].
    Bool,
    /// [`Value::Strs`].
    Strs,
}

/// An attribute value. There is no bytes variant.
///
/// `Debug` prints the kind only, never the content. A non-finite float is stored as a
/// [`Value::Str`] by the `From<f64>` and `From<f32>` conversions and by normalisation.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Value;
///
/// assert_eq!(Value::from("a"), Value::Str("a".to_owned()));
/// assert_eq!(Value::from(f64::NAN), Value::Str("NaN".to_owned()));
/// assert_eq!(format!("{:?}", Value::from("secret")), "Str");
/// ```
#[derive(Clone)]
pub enum Value {
    /// Text.
    Str(String),
    /// A signed 64-bit integer.
    Int(i64),
    /// A finite 64-bit float.
    Float(f64),
    /// A boolean.
    Bool(bool),
    /// A list of strings.
    Strs(Vec<String>),
}

impl Value {
    /// The kind of this value.
    #[must_use]
    pub const fn kind(&self) -> ValueKind {
        match self {
            Self::Str(_) => ValueKind::Str,
            Self::Int(_) => ValueKind::Int,
            Self::Float(_) => ValueKind::Float,
            Self::Bool(_) => ValueKind::Bool,
            Self::Strs(_) => ValueKind::Strs,
        }
    }

    /// Applies `limits` to this value and counts what was cut in `report`.
    fn sanitize(self, limits: &AttributeLimits, report: &mut NormalizeReport) -> Self {
        match self {
            Self::Str(text) => Self::Str(sanitize_text(text, limits.max_value_len, report)),
            Self::Float(f) if !f.is_finite() => Self::Str(sanitize_text(
                non_finite_text(f).to_owned(),
                limits.max_value_len,
                report,
            )),
            Self::Strs(items) => {
                let mut kept = Vec::with_capacity(items.len().min(limits.max_array_len));
                for item in items {
                    if kept.len() >= limits.max_array_len {
                        report.array_items = report.array_items.saturating_add(1);
                        continue;
                    }
                    kept.push(sanitize_text(item, limits.max_value_len, report));
                }
                Self::Strs(kept)
            }
            other => other,
        }
    }

    const fn rank(&self) -> u8 {
        match self {
            Self::Str(_) => 0,
            Self::Int(_) => 1,
            Self::Float(_) => 2,
            Self::Bool(_) => 3,
            Self::Strs(_) => 4,
        }
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.kind(), f)
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Strs(a), Self::Strs(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Str(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<u32> for Value {
    fn from(v: u32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

/// A `u64` above `i64::MAX` becomes its decimal string.
impl From<u64> for Value {
    fn from(v: u64) -> Self {
        i64::try_from(v).map_or_else(|_| Self::Str(v.to_string()), Self::Int)
    }
}

/// A non-finite float becomes a string (`NaN`, `+Inf`, `-Inf`).
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        if v.is_finite() {
            Self::Float(v)
        } else {
            Self::Str(non_finite_text(v).to_owned())
        }
    }
}

/// A non-finite float becomes a string (`NaN`, `+Inf`, `-Inf`).
impl From<f32> for Value {
    fn from(v: f32) -> Self {
        Self::from(f64::from(v))
    }
}

impl From<Vec<String>> for Value {
    fn from(v: Vec<String>) -> Self {
        Self::Strs(v)
    }
}

impl From<Vec<&str>> for Value {
    fn from(v: Vec<&str>) -> Self {
        Self::Strs(v.into_iter().map(str::to_owned).collect())
    }
}

fn non_finite_text(f: f64) -> &'static str {
    if f.is_nan() {
        "NaN"
    } else if f.is_sign_positive() {
        "+Inf"
    } else {
        "-Inf"
    }
}

/// Escapes control characters, then cuts to `max` bytes at a character boundary with a marker.
fn sanitize_text(text: String, max: usize, report: &mut NormalizeReport) -> String {
    let mut text = if text.chars().any(char::is_control) {
        let mut out = String::with_capacity(text.len().saturating_add(8));
        for c in text.chars() {
            match c {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => out.extend(c.escape_unicode()),
                c => out.push(c),
            }
        }
        out
    } else {
        text
    };
    if text.len() > max {
        let with_marker = max >= TRUNCATION_MARKER.len();
        let mut cut = if with_marker {
            max - TRUNCATION_MARKER.len()
        } else {
            max
        };
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        if with_marker {
            text.push_str(TRUNCATION_MARKER);
        }
        report.values = report.values.saturating_add(1);
    }
    text
}

/// Size limits applied when attributes are normalised.
///
/// # Examples
///
/// ```
/// use pawells_metrics::AttributeLimits;
///
/// let limits = AttributeLimits::default();
/// assert_eq!(limits.max_attributes, 128);
/// assert_eq!(limits.max_key_len, 256);
/// assert_eq!(limits.max_value_len, 1024);
/// assert_eq!(limits.max_array_len, 64);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributeLimits {
    /// Most attributes kept; the keys sorting last are dropped first.
    pub max_attributes: usize,
    /// Longest key kept, in bytes; an attribute with a longer key is dropped.
    pub max_key_len: usize,
    /// Longest string value in bytes, including the truncation marker.
    pub max_value_len: usize,
    /// Most items kept in a [`Value::Strs`].
    pub max_array_len: usize,
}

impl Default for AttributeLimits {
    fn default() -> Self {
        Self {
            max_attributes: 128,
            max_key_len: Key::MAX_LEN,
            max_value_len: 1024,
            max_array_len: 64,
        }
    }
}

/// What normalisation dropped or cut, per limit kind.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{AttributeLimits, Attributes, Key, Value};
///
/// let limits = AttributeLimits { max_attributes: 1, ..AttributeLimits::default() };
/// let pairs = [
///     (Key::new("a")?, Value::from(1)),
///     (Key::new("b")?, Value::from(2)),
/// ];
/// let (attrs, report) = Attributes::normalize(pairs, &limits);
/// assert_eq!(attrs.len(), 1);
/// assert_eq!(report.attributes, 1);
/// assert_eq!(report.total(), 1);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NormalizeReport {
    /// Attributes dropped because of `max_attributes`.
    pub attributes: usize,
    /// Attributes dropped because the key exceeded `max_key_len`.
    pub keys: usize,
    /// String values cut because of `max_value_len`.
    pub values: usize,
    /// Array items dropped because of `max_array_len`.
    pub array_items: usize,
}

impl NormalizeReport {
    /// Sum of every count.
    #[must_use]
    pub fn total(&self) -> usize {
        self.attributes
            .saturating_add(self.keys)
            .saturating_add(self.values)
            .saturating_add(self.array_items)
    }
}

/// A set of attributes: sorted by key, unique and within [`AttributeLimits`].
///
/// `Attributes` is `Ord` and `Eq`, so it can key a `BTreeMap`. `Debug` prints keys and value kinds
/// only, never values. A set is immutable once built and its entries are shared: `clone` copies a
/// pointer, never the keys or values, and an empty set allocates nothing.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Attributes, Key, Value};
///
/// let attrs = Attributes::from_pairs([
///     (Key::new("b")?, Value::from(1)),
///     (Key::new("a")?, Value::from("x")),
///     (Key::new("b")?, Value::from(2)),
/// ]);
/// let keys: Vec<&str> = attrs.iter().map(|(k, _)| k.as_str()).collect();
/// assert_eq!(keys, ["a", "b"]);
/// assert_eq!(attrs.get("b"), Some(&Value::Int(2)));
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Attributes(Option<Arc<BTreeMap<Key, Value>>>);

/// The entries of every empty set. `None` is used only for an empty set, so the derived order and
/// equality agree with those of the maps (an empty map sorts first).
static EMPTY: BTreeMap<Key, Value> = BTreeMap::new();

impl Attributes {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalises `pairs` with the default [`AttributeLimits`], discarding the report.
    #[must_use]
    pub fn from_pairs<I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (Key, Value)>,
    {
        Self::normalize(pairs, &AttributeLimits::default()).0
    }

    /// Builds a set from `pairs` within `limits`.
    ///
    /// The last value for a repeated key wins. Keys longer than `max_key_len` are dropped, string
    /// values have control characters escaped and are truncated with a marker, arrays are cut to
    /// `max_array_len`, non-finite floats become strings, and attributes beyond `max_attributes`
    /// are dropped (the keys sorting last first). The report counts each cut per limit kind.
    #[must_use]
    pub fn normalize<I>(pairs: I, limits: &AttributeLimits) -> (Self, NormalizeReport)
    where
        I: IntoIterator<Item = (Key, Value)>,
    {
        let mut report = NormalizeReport::default();
        let mut map = BTreeMap::new();
        for (key, value) in pairs {
            if key.as_str().len() > limits.max_key_len {
                report.keys = report.keys.saturating_add(1);
                continue;
            }
            map.insert(key, value.sanitize(limits, &mut report));
        }
        while map.len() > limits.max_attributes {
            if map.pop_last().is_none() {
                break;
            }
            report.attributes = report.attributes.saturating_add(1);
        }
        let shared = (!map.is_empty()).then(|| Arc::new(map));
        (Self(shared), report)
    }

    /// The entries, shared by every clone.
    fn map(&self) -> &BTreeMap<Key, Value> {
        self.0.as_deref().unwrap_or(&EMPTY)
    }

    /// Applies `limits` to this set; the result equals normalising it again.
    #[must_use]
    pub fn limited(&self, limits: &AttributeLimits) -> (Self, NormalizeReport) {
        Self::normalize(
            self.map().iter().map(|(k, v)| (k.clone(), v.clone())),
            limits,
        )
    }

    /// Number of attributes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map().len()
    }

    /// True when there are no attributes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// The value stored under `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.map().get(key)
    }

    /// Iterates in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&Key, &Value)> {
        self.map().iter()
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = (&'a Key, &'a Value);
    type IntoIter = std::collections::btree_map::Iter<'a, Key, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.map().iter()
    }
}

impl fmt::Debug for Attributes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.map().iter().map(|(k, v)| (k.as_str(), v.kind())))
            .finish()
    }
}
