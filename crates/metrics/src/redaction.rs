//! Attribute and text redaction (feature `redaction`).

#[cfg(feature = "otlp")]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
#[cfg(feature = "otlp")]
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(feature = "otlp")]
use pawells_core::secrets::registry_generation;
use pawells_core::secrets::{
    MAX_SCAN_INPUT_LENGTH, OVERSIZED_INPUT_MARKER, REDACTED_MARKER, is_sensitive_key_name,
    redact_string,
};

use crate::attributes::{AttributeLimits, Attributes, NormalizeReport, Value};

/// Attribute keys whose string value is a URL; user info, query and fragment are stripped.
const URL_KEYS: [&str; 5] = [
    "url.full",
    "url.original",
    "url.path",
    "http.url",
    "http.target",
];

/// Attribute keys whose whole value is a query string and is replaced by the redaction marker.
const QUERY_KEYS: [&str; 2] = ["url.query", "http.query"];

/// What [`AttributePolicy::apply`] changed. `Debug` prints counts only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::redaction::AttributePolicy;
/// use pawells_metrics::{Attributes, Key, Value};
///
/// let attrs = Attributes::from_pairs([(Key::new("password")?, Value::from("x"))]);
/// let (_, stats) = AttributePolicy::default().apply(&attrs);
/// assert_eq!(stats.keys_denied, 1);
/// assert_eq!(stats.total(), 1);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RedactionStats {
    /// Attributes whose value was replaced because the key is denied.
    pub keys_denied: usize,
    /// Attributes dropped because the key is not allowed or itself carries a secret.
    pub keys_dropped: usize,
    /// Values changed by secret scanning, URL stripping or the oversized marker.
    pub values_redacted: usize,
    /// What the size limits cut afterwards.
    pub limits: NormalizeReport,
}

impl RedactionStats {
    /// Sum of every count.
    #[must_use]
    pub fn total(&self) -> usize {
        self.keys_denied
            .saturating_add(self.keys_dropped)
            .saturating_add(self.values_redacted)
            .saturating_add(self.limits.total())
    }
}

/// Redaction rules for an attribute set.
///
/// Per attribute, in key order: a key that itself contains a secret, or that is not in
/// `allow_keys` when that list is set, is dropped; a key matched by `deny_keys` keeps its name and
/// its value becomes the redaction marker; otherwise string values (`Str`, each `Strs` item) are
/// scanned for secrets, after URL stripping for the URL keys. Under any other key, every
/// space-separated `scheme://` URL token that carries user info, a query or a fragment is
/// stripped the same way before the scan. The size limits apply last.
/// `Debug` prints the shape of the policy, never key names.
///
/// The struct is `#[non_exhaustive]` in every feature set, so it is built with
/// [`new`](Self::new) or `default` and the `with_*` builders, never with a struct literal; its
/// public fields can still be read and assigned.
///
/// ```compile_fail
/// use pawells_metrics::redaction::AttributePolicy;
///
/// let policy = AttributePolicy {
///     limits: AttributePolicy::default().limits,
///     deny_keys: |_| false,
///     allow_keys: None,
/// };
/// ```
///
/// # Examples
///
/// ```
/// use pawells_metrics::redaction::AttributePolicy;
/// use pawells_metrics::{Attributes, Key, Value};
///
/// let attrs = Attributes::from_pairs([
///     (Key::new("url.full")?, Value::from("https://u:p@h.example/a?t=1#f")),
///     (Key::new("user")?, Value::from("alice")),
/// ]);
/// let (clean, _) = AttributePolicy::default().apply(&attrs);
/// assert_eq!(clean.get("url.full"), Some(&Value::from("https://h.example/a")));
/// assert_eq!(clean.get("user"), Some(&Value::from("alice")));
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct AttributePolicy {
    /// Size limits applied after redaction.
    pub limits: AttributeLimits,
    /// Decides whether a key name is sensitive; defaults to
    /// [`pawells_core::secrets::is_sensitive_key_name`].
    pub deny_keys: fn(&str) -> bool,
    /// When set, only these keys are kept (strict mode); others are dropped.
    pub allow_keys: Option<BTreeSet<String>>,
    /// The per-exporter memo of [`AttributePolicy::apply`] results. Only the OTLP metric exporter
    /// attaches one, to its own copy of the policy; every other policy has none.
    #[cfg(feature = "otlp")]
    memo: Option<Arc<ApplyMemo>>,
}

impl Default for AttributePolicy {
    fn default() -> Self {
        Self {
            limits: AttributeLimits::default(),
            deny_keys: is_sensitive_key_name,
            allow_keys: None,
            #[cfg(feature = "otlp")]
            memo: None,
        }
    }
}

/// Results of [`AttributePolicy::apply`] by input set, kept for one generation.
///
/// The OTLP metric exporter encodes every cumulative series on every flush, with attributes that
/// never change, so it memoises the policy result per attribute set instead of redacting the
/// same series again. [`ApplyMemo::rotate`] closes a generation after each export: the sets used
/// in that export are kept for the next one, and every other entry is dropped. Between exports
/// the memo therefore holds exactly the attribute sets of the last export (its live series and
/// exemplars). The key is the whole set, compared by value, and the policy is fixed once the
/// memo is attached. The memo also records the generation of the default secret registry
/// ([`pawells_core::secrets::registry_generation`]) its entries were computed under and drops every
/// entry (current and previous) when that generation changes, so a pattern added with
/// `register_pattern` applies to live series from the next lookup on. A hit therefore returns
/// exactly what `apply` would compute for a fixed policy and an unchanged registry.
#[cfg(feature = "otlp")]
#[derive(Default)]
pub(crate) struct ApplyMemo {
    state: Mutex<MemoState>,
}

#[cfg(feature = "otlp")]
#[derive(Default)]
struct MemoState {
    /// The default secret registry generation the entries were computed under.
    generation: u64,
    current: BTreeMap<Attributes, (Attributes, RedactionStats)>,
    previous: BTreeMap<Attributes, (Attributes, RedactionStats)>,
    hits: u64,
    misses: u64,
}

#[cfg(feature = "otlp")]
impl MemoState {
    /// Drops every entry when the default secret registry changed since they were computed.
    fn sync_generation(&mut self) {
        let generation = registry_generation();
        if generation != self.generation {
            self.current.clear();
            self.previous.clear();
            self.generation = generation;
        }
    }
}

#[cfg(feature = "otlp")]
impl ApplyMemo {
    /// The memoised result for `attrs`, computing it with `apply` on a miss.
    fn get_or_apply(
        &self,
        attrs: &Attributes,
        apply: impl FnOnce() -> (Attributes, RedactionStats),
    ) -> (Attributes, RedactionStats) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.sync_generation();
        if let Some(found) = state.current.get(attrs) {
            let found = found.clone();
            state.hits = state.hits.saturating_add(1);
            return found;
        }
        let result = match state.previous.remove(attrs) {
            Some(found) => {
                state.hits = state.hits.saturating_add(1);
                found
            }
            None => {
                state.misses = state.misses.saturating_add(1);
                apply()
            }
        };
        state.current.insert(attrs.clone(), result.clone());
        result
    }

    /// Closes a generation: the entries used since the previous call are kept, the rest dropped.
    pub(crate) fn rotate(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.sync_generation();
        state.previous = std::mem::take(&mut state.current);
    }

    /// `(hits, misses, entries held)`, for tests.
    #[cfg_attr(
        not(all(test, feature = "testing")),
        expect(dead_code, reason = "only the exporter tests read the counters")
    )]
    pub(crate) fn counts(&self) -> (u64, u64, usize) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            state.hits,
            state.misses,
            state.current.len().saturating_add(state.previous.len()),
        )
    }
}

impl fmt::Debug for AttributePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttributePolicy")
            .field("limits", &self.limits)
            .field("allow_keys", &self.allow_keys.as_ref().map(BTreeSet::len))
            .finish_non_exhaustive()
    }
}

impl AttributePolicy {
    /// A policy with the default limits, the default deny catalog and no allow list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the size limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: AttributeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Replaces the sensitive-key predicate.
    #[must_use]
    pub const fn with_deny_keys(mut self, deny_keys: fn(&str) -> bool) -> Self {
        self.deny_keys = deny_keys;
        self
    }

    /// Switches to strict mode: only `keys` are kept.
    #[must_use]
    pub fn with_allow_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allow_keys = Some(keys.into_iter().map(Into::into).collect());
        self
    }

    /// A strict policy that keeps only `keys` and drops every other attribute at record time.
    #[must_use]
    pub fn allow_only<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::default().with_allow_keys(keys)
    }

    /// Whether exporters must not send free text (span status messages, event names): true in
    /// strict mode, where an allow list is the only data that leaves the machine.
    #[cfg(feature = "otlp")]
    pub(crate) fn drops_free_text(&self) -> bool {
        self.allow_keys.is_some()
    }

    /// Attaches a fresh memo of `apply` results (see [`ApplyMemo`]); used by the OTLP metric
    /// exporter on its own copy of the policy.
    #[cfg(feature = "otlp")]
    pub(crate) fn with_memo(mut self) -> Self {
        self.memo = Some(Arc::default());
        self
    }

    /// The attached memo, if any.
    #[cfg(feature = "otlp")]
    pub(crate) fn memo(&self) -> Option<&ApplyMemo> {
        self.memo.as_deref()
    }

    /// Redacts `attrs`; applying the result again changes nothing.
    #[must_use]
    pub fn apply(&self, attrs: &Attributes) -> (Attributes, RedactionStats) {
        #[cfg(feature = "otlp")]
        if let Some(memo) = &self.memo
            && !attrs.is_empty()
        {
            return memo.get_or_apply(attrs, || self.apply_uncached(attrs));
        }
        self.apply_uncached(attrs)
    }

    fn apply_uncached(&self, attrs: &Attributes) -> (Attributes, RedactionStats) {
        let mut stats = RedactionStats::default();
        let mut pairs = Vec::with_capacity(attrs.len());
        for (key, value) in attrs {
            let name = key.as_str();
            let allowed = self
                .allow_keys
                .as_ref()
                .is_none_or(|set| set.contains(name));
            if !allowed || redact_string(name) != name {
                stats.keys_dropped = stats.keys_dropped.saturating_add(1);
                continue;
            }
            let value = if (self.deny_keys)(name) {
                stats.keys_denied = stats.keys_denied.saturating_add(1);
                Value::Str(REDACTED_MARKER.to_owned())
            } else {
                scrub_value(name, value, &mut stats)
            };
            pairs.push((key.clone(), value));
        }
        let (out, report) = Attributes::normalize(pairs, &self.limits);
        stats.limits = report;
        (out, stats)
    }
}

/// Scans `text` for secrets and replaces each with a placeholder.
///
/// Input over [`MAX_SCAN_INPUT_LENGTH`] bytes is not scanned: the whole text becomes the
/// oversized-input marker (fail closed).
///
/// # Examples
///
/// ```
/// use pawells_metrics::redaction::redact_text;
///
/// assert_eq!(
///     redact_text("key is sk-abcdefghijklmnopqrstuvwx"),
///     "key is [REDACTED_OPENAI_KEY]"
/// );
/// assert_eq!(redact_text("plain"), "plain");
/// ```
#[must_use]
pub fn redact_text(text: &str) -> String {
    if text.len() > MAX_SCAN_INPUT_LENGTH {
        return OVERSIZED_INPUT_MARKER.to_owned();
    }
    redact_string(text)
}

/// True when `name` may be used as a metric label name.
///
/// A name the sensitive-key catalog matches is rejected, so a secret-bearing dimension never
/// reaches a series.
///
/// # Examples
///
/// ```
/// use pawells_metrics::redaction::is_label_name_allowed;
///
/// assert!(is_label_name_allowed("method"));
/// assert!(!is_label_name_allowed("api_key"));
/// ```
#[must_use]
pub fn is_label_name_allowed(name: &str) -> bool {
    !is_sensitive_key_name(name)
}

fn scrub_value(name: &str, value: &Value, stats: &mut RedactionStats) -> Value {
    match value {
        Value::Str(text) => Value::Str(scrub_text(name, text, stats)),
        Value::Strs(items) => Value::Strs(
            items
                .iter()
                .map(|item| scrub_text(name, item, stats))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn scrub_text(name: &str, text: &str, stats: &mut RedactionStats) -> String {
    let out = if QUERY_KEYS.contains(&name) {
        REDACTED_MARKER.to_owned()
    } else if URL_KEYS.contains(&name) {
        redact_text(&strip_url(text))
    } else {
        redact_name(text)
    };
    if out != text {
        stats.values_redacted = stats.values_redacted.saturating_add(1);
    }
    out
}

/// Redacts a free-text value: a span name, an event name or a string attribute under a key that
/// is not a URL key.
///
/// Every space-separated token that is a `scheme://` URL carrying user info, a query or a
/// fragment is stripped like a URL-key value (see [`strip_url`]); the result is then scanned with
/// [`redact_text`]. Text without such a token is only scanned. Idempotent.
pub(crate) fn redact_name(text: &str) -> String {
    if text.len() > MAX_SCAN_INPUT_LENGTH {
        return OVERSIZED_INPUT_MARKER.to_owned();
    }
    if text.split(' ').any(is_secret_bearing_url) {
        let stripped: Vec<String> = text
            .split(' ')
            .map(|token| {
                if is_secret_bearing_url(token) {
                    strip_url(token)
                } else {
                    token.to_owned()
                }
            })
            .collect();
        redact_text(&stripped.join(" "))
    } else {
        redact_text(text)
    }
}

/// True when `token` is `scheme://...` with a valid scheme and carries user info (an `@` before
/// the first `/` of the rest), a query or a fragment.
fn is_secret_bearing_url(token: &str) -> bool {
    let Some((scheme, rest)) = token.split_once("://") else {
        return false;
    };
    if !is_scheme(scheme) {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    authority.contains('@') || rest.contains(['?', '#'])
}

/// True when `scheme` is a syntactically valid URL scheme.
fn is_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Removes user info, query and fragment from a URL-like text.
///
/// Fails closed: the authority is everything up to the first `/` of the original text (so an
/// unencoded `?` or `#` inside user info cannot hide it), user info is everything up to the last
/// `@` of that authority, and a value that still holds an `@` afterwards becomes the redaction
/// marker.
fn strip_url(text: &str) -> String {
    let (head, tail) = match text.split_once("://") {
        Some((scheme, rest)) if is_scheme(scheme) => (format!("{scheme}://"), rest),
        _ => match text.strip_prefix("//") {
            Some(rest) => ("//".to_owned(), rest),
            None => (String::new(), text),
        },
    };
    let (authority, path) = match tail.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (tail, None),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let mut joined = head;
    joined.push_str(host);
    if let Some(path) = path {
        joined.push('/');
        joined.push_str(path);
    }
    let cut = joined.split(['?', '#']).next().unwrap_or_default();
    if cut.contains('@') {
        REDACTED_MARKER.to_owned()
    } else {
        cut.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_user_info_query_and_fragment() {
        let rows = [
            ("https://u:p@h.example/a/b?x=1#f", "https://h.example/a/b"),
            ("https://h.example", "https://h.example"),
            ("//u@h/x", "//h/x"),
            ("/path?token=abc", "/path"),
            ("https://us#er:pw@h/x", "https://h/x"),
            ("https://a@b@h/x", "https://h/x"),
            ("https://u:p?ss@h/x", "https://h/x"),
            ("https://u:p#x@h/", "https://h/"),
            ("//u:p@h", "//h"),
            ("https://u:pa/ss@host/x", REDACTED_MARKER),
            ("user:pw@host/x", "host/x"),
            ("/path?email=a@b", "/path"),
            ("https://h.example/a?x=1", "https://h.example/a"),
            ("", ""),
        ];
        for (input, want) in rows {
            assert_eq!(strip_url(input), want, "{input}");
            assert_eq!(strip_url(want), want, "idempotent {input}");
        }
    }

    #[test]
    fn names_strip_secret_bearing_url_tokens() {
        let rows = [
            ("GET https://u:p@h.example/a?t=1", "GET https://h.example/a"),
            ("https://h.example/a?token=x", "https://h.example/a"),
            ("ftp://user@files.example/x", "ftp://files.example/x"),
            ("https://h.example/a", "https://h.example/a"),
            ("call user@example.com", "call [REDACTED_EMAIL_ADDRESS]"),
            ("plain name", "plain name"),
            ("a b  c", "a b  c"),
            ("not a://scheme?x", "not a://scheme"),
            ("1x://h?q", "1x://h?q"),
            ("", ""),
        ];
        for (input, want) in rows {
            assert_eq!(redact_name(input), want, "{input}");
            assert_eq!(redact_name(want), want, "idempotent {input}");
        }
        let big = "a".repeat(MAX_SCAN_INPUT_LENGTH + 1);
        assert_eq!(redact_name(&big), OVERSIZED_INPUT_MARKER);
    }

    #[test]
    fn oversized_text_fails_closed() {
        let big = "a".repeat(MAX_SCAN_INPUT_LENGTH + 1);
        assert_eq!(redact_text(&big), OVERSIZED_INPUT_MARKER);
    }
}
