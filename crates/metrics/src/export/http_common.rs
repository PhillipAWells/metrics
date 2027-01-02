//! Crate-private HTTP helpers shared by every exporter that posts to a collector (the two OTLP
//! exporters): header-value validation, the `Basic` and
//! `Bearer` `Authorization` values, the builders' tenant and credential check and the common request
//! headers.

use super::secret::Secret;
use crate::{TENANT_HEADER, TelemetryError, TransportRequest};

/// Whether `value` can be sent as a header value: only visible ASCII (`0x21..=0x7E`), space and
/// horizontal tab. Control characters (which could split a header) and every non-ASCII character
/// are refused. A tenant id is held to the narrower [`tenant_safe`].
pub(crate) fn header_safe(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b' ' || b == b'\t' || (0x21..=0x7e).contains(&b))
}

/// Whether `value` is a valid tenant id: only visible ASCII (`0x21..=0x7E`) and space, so no tab.
/// Every builder shares this one
/// check.
pub(crate) fn tenant_safe(value: &str) -> bool {
    value.chars().all(|c| c.is_ascii_graphic() || c == ' ')
}

/// The builders' header check: [`TelemetryError::Config`] when the tenant fails [`tenant_safe`]
/// or the `Authorization` value is set and fails [`header_safe`]. The error carries neither value.
pub(crate) fn check_headers(
    tenant: Option<&str>,
    authorization: Option<&Secret>,
) -> Result<(), TelemetryError> {
    let tenant_ok = tenant.is_none_or(tenant_safe);
    let auth_ok = authorization.is_none_or(|secret| header_safe(secret.expose_secret()));
    if tenant_ok && auth_ok {
        Ok(())
    } else {
        Err(TelemetryError::Config)
    }
}

/// The `Authorization` value `Bearer <token>`, built with a single copy of the token.
pub(crate) fn bearer_value(token: &Secret) -> Secret {
    let token = token.expose_secret();
    let mut value = String::with_capacity(token.len().saturating_add(7));
    value.push_str("Bearer ");
    value.push_str(token);
    Secret::new(value)
}

/// The `Authorization` value `Basic <base64(user:password)>`, or `None` when `user` contains
/// `:` (the separator, so the credential would be ambiguous).
///
/// The plain `user:password` buffer is the only intermediate copy of the password.
pub(crate) fn basic_value(user: &str, password: &Secret) -> Option<Secret> {
    if user.contains(':') {
        return None;
    }
    let password = password.expose_secret();
    let mut raw = Vec::with_capacity(user.len().saturating_add(password.len()).saturating_add(1));
    raw.extend_from_slice(user.as_bytes());
    raw.push(b':');
    raw.extend_from_slice(password.as_bytes());
    let encoded = pawells_core::encoding::base64::encode(&raw);
    raw.fill(0);
    // The fill is a dead store just before the free, which the optimiser may remove; reading the
    // buffer through `black_box` keeps it (best effort: no guarantee without `unsafe`).
    std::hint::black_box(&raw);
    let mut value = String::with_capacity(encoded.len().saturating_add(6));
    value.push_str("Basic ");
    value.push_str(&encoded);
    Some(Secret::new(value))
}

/// Appends the headers every exporter request shares after its `content-type`:
/// the tenant header when a tenant is set and `authorization` when a credential is set, in that
/// order.
pub(crate) fn with_common_headers(
    mut request: TransportRequest,
    tenant: Option<&str>,
    authorization: Option<&Secret>,
) -> TransportRequest {
    if let Some(tenant) = tenant {
        request = request.with_header(TENANT_HEADER, tenant);
    }
    if let Some(authorization) = authorization {
        request = request.with_header("authorization", authorization.expose_secret());
    }
    request
}

#[cfg(test)]
mod tests {
    use super::super::secret::Secret;
    use super::{basic_value, bearer_value, check_headers, header_safe, with_common_headers};
    use crate::{TENANT_HEADER, TelemetryError, TransportRequest};

    fn secret(value: &str) -> Secret {
        Secret::new(value)
    }

    #[test]
    fn header_safe_accepts_visible_ascii_space_and_tab() {
        let visible: String = (0x21u8..=0x7e).map(char::from).collect();
        assert!(header_safe(&visible));
        assert!(header_safe("tenant a\tb"));
        assert!(header_safe(""));
    }

    #[test]
    fn tenant_safe_is_header_safe_without_the_tab() {
        assert!(super::tenant_safe("tenant a"));
        assert!(!super::tenant_safe("tenant\ta"));
        assert!(!super::tenant_safe("caf\u{e9}"));
        assert_eq!(
            check_headers(Some("tenant\ta"), None),
            Err(TelemetryError::Config)
        );
        assert_eq!(check_headers(None, Some(&secret("a\tb"))), Ok(()));
    }

    #[test]
    fn header_safe_rejects_controls_and_non_ascii() {
        for bad in [
            "a\nb",
            "a\rb",
            "a\0b",
            "a\u{7f}b",
            "a\u{1b}b",
            "caf\u{e9}",
            "\u{a0}",
            "\u{2028}",
            "\u{85}",
            "\u{200b}",
        ] {
            assert!(!header_safe(bad), "{bad:?}");
        }
    }

    #[test]
    fn credential_values() {
        let secret = secret("open sesame");
        assert_eq!(bearer_value(&secret).expose_secret(), "Bearer open sesame");
        // RFC 7617 example: Aladdin / open sesame.
        let basic = basic_value("Aladdin", &secret).unwrap();
        assert_eq!(basic.expose_secret(), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert!(basic_value("a:b", &secret).is_none());
    }

    #[test]
    fn check_headers_accepts_unset_and_safe_values() {
        assert!(check_headers(None, None).is_ok());
        let auth = secret("Bearer t");
        assert!(check_headers(Some("tenant-a"), Some(&auth)).is_ok());
    }

    #[test]
    fn check_headers_rejects_unsafe_tenant_or_credential() {
        let good = secret("Bearer t");
        let bad = secret("Bearer t\r\nx-injected: 1");
        assert!(matches!(
            check_headers(Some("a\nb"), Some(&good)),
            Err(TelemetryError::Config)
        ));
        assert!(matches!(
            check_headers(Some("tenant"), Some(&bad)),
            Err(TelemetryError::Config)
        ));
        assert!(matches!(
            check_headers(None, Some(&bad)),
            Err(TelemetryError::Config)
        ));
        let message = check_headers(None, Some(&bad)).unwrap_err().to_string();
        assert!(!message.contains("injected"), "{message}");
    }

    #[test]
    fn common_headers_in_order() {
        let auth = secret("Bearer t");
        let request = with_common_headers(
            TransportRequest::post("https://c.example/x").with_header("content-type", "a/b"),
            Some("tenant-a"),
            Some(&auth),
        );
        let headers: Vec<(&str, &str)> = request
            .headers()
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            headers,
            [
                ("content-type", "a/b"),
                (TENANT_HEADER, "tenant-a"),
                ("authorization", "Bearer t"),
            ]
        );
    }

    #[test]
    fn common_headers_none_set() {
        let request = with_common_headers(TransportRequest::post("u"), None, None);
        assert!(request.headers().is_empty());
    }
}
