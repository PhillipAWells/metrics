//! OTLP/JSON common encoders: ids, integers, attributes and resource.
//!
//! Every helper returns a [`serde_json::Value`] whose objects list their keys in a fixed
//! order (the workspace enables `serde_json/preserve_order`). Text is only ever placed in
//! JSON string values, so quotes, newlines and braces are escaped by the serializer and
//! cannot add fields. The mapping is documented in `SPEC.md`.

use std::fmt;

use pawells_core::encoding::hex;
use serde_json::{Value as Json, json};

use crate::attributes::{Attributes, Value};
use crate::redaction::AttributePolicy;
use crate::resource::Resource;

/// The event name sent in place of the real one under a strict (allow-list) policy.
pub(crate) const EVENT_NAME_TOKEN: &str = "event";

/// Options shared by the OTLP encoders: an optional [`AttributePolicy`] applied to every
/// attribute set before it is encoded. `Debug` prints only whether a policy is set.
#[derive(Clone, Default)]
pub struct OtlpOptions {
    policy: Option<AttributePolicy>,
}

impl OtlpOptions {
    /// Options with no attribute policy: attributes are encoded as given.
    #[must_use]
    pub const fn new() -> Self {
        Self { policy: None }
    }

    /// Applies `policy` to every attribute set before it is encoded.
    #[must_use]
    pub fn with_policy(mut self, policy: AttributePolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    /// A span or event name as encoded: as given without a policy, otherwise with secrets and
    /// URL credentials, queries and fragments redacted.
    pub(crate) fn name(&self, name: &str) -> String {
        if self.policy.is_some() {
            crate::redaction::redact_name(name)
        } else {
            name.to_owned()
        }
    }

    /// An event name as encoded: [`EVENT_NAME_TOKEN`] under a strict (allow-list) policy, which
    /// never lets free text out, otherwise as [`name`](Self::name).
    pub(crate) fn event_name(&self, name: &str) -> String {
        match &self.policy {
            Some(policy) if policy.drops_free_text() => EVENT_NAME_TOKEN.to_owned(),
            _ => self.name(name),
        }
    }

    /// A span status message as encoded: `None` under a strict (allow-list) policy, the
    /// secret-scanned text under any other policy, the text as given without a policy.
    pub(crate) fn status_message(&self, message: &str) -> Option<String> {
        match &self.policy {
            Some(policy) if policy.drops_free_text() => None,
            Some(_) => Some(crate::redaction::redact_text(message)),
            None => Some(message.to_owned()),
        }
    }

    /// The attribute policy, when one is set.
    #[must_use]
    pub const fn policy(&self) -> Option<&AttributePolicy> {
        self.policy.as_ref()
    }
}

impl fmt::Debug for OtlpOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpOptions")
            .field("policy", &self.policy.is_some())
            .finish()
    }
}

/// Encodes one attribute value as an OTLP `AnyValue`.
pub(crate) fn any_value(value: &Value) -> Json {
    match value {
        Value::Str(text) => json!({ "stringValue": text }),
        Value::Int(n) => json!({ "intValue": n.to_string() }),
        Value::Float(f) => match serde_json::Number::from_f64(*f) {
            Some(number) => json!({ "doubleValue": number }),
            // `Value` holds finite floats; a non-finite one is still written as text.
            None => json!({ "stringValue": f.to_string() }),
        },
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Strs(items) => {
            let values: Vec<Json> = items
                .iter()
                .map(|item| json!({ "stringValue": item }))
                .collect();
            json!({ "arrayValue": { "values": values } })
        }
    }
}

/// Encodes attributes as an OTLP `KeyValue` array in key order, applying `policy` first.
pub(crate) fn key_values(attributes: &Attributes, policy: Option<&AttributePolicy>) -> Json {
    let encode = |attrs: &Attributes| -> Vec<Json> {
        attrs
            .iter()
            .map(|(key, value)| json!({ "key": key.as_str(), "value": any_value(value) }))
            .collect()
    };
    match policy {
        Some(policy) => {
            let (clean, _stats) = policy.apply(attributes);
            Json::Array(encode(&clean))
        }
        None => Json::Array(encode(attributes)),
    }
}

/// Encodes a resource as `{ "attributes": [...] }`, applying `policy` to the attributes when
/// one is set, so an allow-list covers the resource too.
pub(crate) fn resource(resource: &Resource, policy: Option<&AttributePolicy>) -> Json {
    json!({ "attributes": key_values(resource.attributes(), policy) })
}

/// Encodes an instrumentation scope as `{ "name": name }`.
pub(crate) fn scope(name: &str) -> Json {
    json!({ "name": name })
}

/// Encodes a nanosecond timestamp or other `u64` as a decimal string (OTLP/JSON 64-bit rule).
pub(crate) fn unix_nano(nanos: u64) -> Json {
    Json::String(nanos.to_string())
}

/// Encodes a trace or span id as lowercase hex (OTLP/JSON uses hex, not base64).
pub(crate) fn hex_id(bytes: &[u8]) -> Json {
    Json::String(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::Key;
    use crate::redaction::AttributePolicy;

    fn attrs_of<const N: usize>(pairs: [(&str, Value); N]) -> Attributes {
        Attributes::from_pairs(
            pairs
                .into_iter()
                .map(|(k, v)| (Key::new(k).expect("valid key"), v)),
        )
    }

    fn text(value: &Json) -> String {
        serde_json::to_string(value).expect("serializes")
    }

    #[test]
    fn any_value_maps_every_variant() {
        assert_eq!(
            text(&any_value(&Value::from("a"))),
            r#"{"stringValue":"a"}"#
        );
        assert_eq!(text(&any_value(&Value::Int(-3))), r#"{"intValue":"-3"}"#);
        assert_eq!(
            text(&any_value(&Value::Float(1.5))),
            r#"{"doubleValue":1.5}"#
        );
        assert_eq!(
            text(&any_value(&Value::Bool(true))),
            r#"{"boolValue":true}"#
        );
        assert_eq!(
            text(&any_value(&Value::from(vec!["x", "y"]))),
            r#"{"arrayValue":{"values":[{"stringValue":"x"},{"stringValue":"y"}]}}"#
        );
        // A non-finite float is already a string by the time it is a `Value`.
        assert_eq!(
            text(&any_value(&Value::from(f64::NAN))),
            r#"{"stringValue":"NaN"}"#
        );
    }

    #[test]
    fn u64_and_i64_are_decimal_strings() {
        assert_eq!(text(&unix_nano(u64::MAX)), r#""18446744073709551615""#);
        assert_eq!(text(&unix_nano(0)), r#""0""#);
        assert_eq!(
            text(&any_value(&Value::Int(i64::MIN))),
            r#"{"intValue":"-9223372036854775808"}"#
        );
        assert_eq!(
            text(&any_value(&Value::Int(i64::MAX))),
            r#"{"intValue":"9223372036854775807"}"#
        );
    }

    #[test]
    fn ids_are_lowercase_hex() {
        let trace = [
            0xAB, 0xCD, 0xEF, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF,
        ];
        assert_eq!(
            text(&hex_id(&trace)),
            r#""abcdef010000000000000000000000ff""#
        );
        assert_eq!(
            text(&hex_id(&[0xB7, 0xAD, 0x6B, 0x71, 0x69, 0x20, 0x33, 0x31])),
            r#""b7ad6b7169203331""#
        );
    }

    #[test]
    fn attributes_are_in_sorted_key_order() {
        let attrs = attrs_of([("b", Value::Int(1)), ("a", Value::Int(2))]);
        let encoded = text(&key_values(&attrs, None));
        let a = encoded.find(r#""key":"a""#).expect("a present");
        let b = encoded.find(r#""key":"b""#).expect("b present");
        assert!(a < b);
        assert_eq!(
            encoded,
            r#"[{"key":"a","value":{"intValue":"2"}},{"key":"b","value":{"intValue":"1"}}]"#
        );
    }

    #[test]
    fn policy_redacts_values_and_keys() {
        const SENTINEL: &str = "sentinel-secret-value";
        let attrs = attrs_of([
            ("password", Value::from(SENTINEL)),
            ("note", Value::from("key is sk-abcdefghijklmnopqrstuvwx")),
            ("ok", Value::from("fine")),
        ]);
        let encoded = text(&key_values(&attrs, Some(&AttributePolicy::new())));
        assert!(!encoded.contains(SENTINEL), "{encoded}");
        assert!(
            !encoded.contains("sk-abcdefghijklmnopqrstuvwx"),
            "{encoded}"
        );
        assert!(encoded.contains("fine"));

        let strict = AttributePolicy::new().with_allow_keys(["ok"]);
        let encoded = text(&key_values(&attrs, Some(&strict)));
        assert!(!encoded.contains("password"), "{encoded}");
        assert!(!encoded.contains("note"), "{encoded}");
        assert!(encoded.contains(r#""key":"ok""#));
    }

    #[test]
    fn string_with_quotes_and_newlines_cannot_forge_fields() {
        let hostile = "\"}},{\"key\":\"forged\",\"value\":{\"stringValue\":\"x\"\n\r\t\\";
        let attrs = attrs_of([("k", Value::from(hostile))]);
        let encoded = key_values(&attrs, None);
        let reparsed: Json = serde_json::from_str(&text(&encoded)).expect("valid json");
        assert_eq!(reparsed, encoded);
        let list = reparsed.as_array().expect("array");
        assert_eq!(list.len(), 1);
        let entry = list.first().expect("one entry");
        assert_eq!(entry.as_object().expect("object").len(), 2);
        assert_eq!(entry["key"], "k");
        let stored = match attrs.get("k") {
            Some(Value::Str(s)) => s.as_str(),
            _ => "",
        };
        assert_eq!(entry["value"]["stringValue"], stored);
        assert!(stored.contains("forged"));
        assert!(!text(&encoded).contains('\n'));
    }

    #[test]
    fn empty_attributes_encode_to_an_empty_array() {
        assert_eq!(text(&key_values(&Attributes::new(), None)), "[]");
        assert_eq!(
            text(&key_values(
                &Attributes::new(),
                Some(&AttributePolicy::new())
            )),
            "[]"
        );
    }

    #[test]
    fn options_debug_is_value_free() {
        let policy = AttributePolicy::new().with_allow_keys(["sentinel-key"]);
        let options = OtlpOptions::new().with_policy(policy);
        let shown = format!("{options:?}");
        assert!(!shown.contains("sentinel-key"), "{shown}");
        assert_eq!(shown, "OtlpOptions { policy: true }");
        assert!(options.policy().is_some());
        assert_eq!(
            format!("{:?}", OtlpOptions::default()),
            "OtlpOptions { policy: false }"
        );
        assert_eq!(text(&scope("meter")), r#"{"name":"meter"}"#);
        let res = Resource::builder("svc").build().expect("resource");
        assert!(text(&resource(&res, None)).contains("service.name"));
    }
}
