//! OTLP endpoint policy: `SPEC.md`.
#![cfg(feature = "otlp")]

use pawells_metrics::{Endpoint, EndpointOptions, Signal, TENANT_HEADER, TelemetryError};

fn none() -> EndpointOptions {
    EndpointOptions::default()
}
fn dev() -> EndpointOptions {
    EndpointOptions::default().with_allow_insecure_dev(true)
}
fn private() -> EndpointOptions {
    EndpointOptions::default().with_allow_private_hosts(true)
}
fn both() -> EndpointOptions {
    dev().with_allow_private_hosts(true)
}

#[test]
fn endpoint_table() {
    let overlong = format!("https://{}.example.com", "a".repeat(9000));
    // (input, options, expected normalised base or None for a rejection)
    let rows: Vec<(&str, EndpointOptions, Option<&str>)> = vec![
        // https public
        (
            "https://otel.example.com",
            none(),
            Some("https://otel.example.com"),
        ),
        (
            "https://otel.example.com:4318",
            none(),
            Some("https://otel.example.com:4318"),
        ),
        (
            "HTTPS://OTEL.Example.com",
            none(),
            Some("https://otel.example.com"),
        ),
        ("https://8.8.8.8", none(), Some("https://8.8.8.8")),
        (
            "https://internal.example",
            none(),
            Some("https://internal.example"),
        ),
        // trailing slash and paths
        (
            "https://otel.example.com/",
            none(),
            Some("https://otel.example.com"),
        ),
        (
            "https://otel.example.com//",
            none(),
            Some("https://otel.example.com"),
        ),
        (
            "https://otel.example.com/tempo",
            none(),
            Some("https://otel.example.com/tempo"),
        ),
        (
            "https://otel.example.com/tempo/",
            none(),
            Some("https://otel.example.com/tempo"),
        ),
        (
            "https://otel.example.com/v1/traces",
            none(),
            Some("https://otel.example.com/v1/traces"),
        ),
        // http
        ("http://otel.example.com", none(), None),
        ("http://otel.example.com", private(), None),
        // plaintext never reaches a DNS name or a public address
        ("http://otel.example.com", dev(), None),
        ("http://otel.example.com", both(), None),
        // localhost and loopback
        ("http://localhost:4318", none(), None),
        (
            "http://localhost:4318",
            dev(),
            Some("http://localhost:4318"),
        ),
        ("https://localhost", none(), None),
        ("https://localhost", dev(), Some("https://localhost")),
        ("https://localhost", private(), Some("https://localhost")),
        (
            "http://127.0.0.1:4318",
            dev(),
            Some("http://127.0.0.1:4318"),
        ),
        ("http://[::1]:4318", dev(), Some("http://[::1]:4318")),
        (
            "https://api.localhost",
            dev(),
            Some("https://api.localhost"),
        ),
        ("https://0x7f.1", none(), None),
        // user info
        ("https://user:pw@otel.example.com", none(), None),
        ("https://user@otel.example.com", none(), None),
        ("https://:pw@otel.example.com", none(), None),
        // query and fragment
        ("https://otel.example.com?a=b", none(), None),
        ("https://otel.example.com/?", none(), None),
        ("https://otel.example.com#frag", none(), None),
        // private address literals
        ("https://10.0.0.1", none(), None),
        ("https://10.0.0.1", dev(), None),
        ("https://10.0.0.1", private(), Some("https://10.0.0.1")),
        ("http://10.0.0.1", private(), None),
        ("http://10.0.0.1", both(), Some("http://10.0.0.1")),
        ("https://192.168.1.5", none(), None),
        ("https://172.16.0.1", none(), None),
        ("https://169.254.169.254", none(), None),
        ("https://[fd00::1]", none(), None),
        ("https://[fd00::1]", private(), Some("https://[fd00::1]")),
        ("https://[::ffff:10.0.0.1]", none(), None),
        // not an endpoint
        ("", none(), None),
        ("   ", none(), None),
        ("not a url", none(), None),
        ("https://", none(), None),
        ("ftp://otel.example.com", none(), None),
        ("ws://localhost", dev(), None),
        ("file:///etc/passwd", both(), None),
        (&overlong, none(), None),
    ];
    assert!(rows.len() >= 30);
    for (input, options, expected) in rows {
        let shown: String = input.chars().take(60).collect();
        let result = Endpoint::parse(input, &options);
        match expected {
            Some(base) => {
                let endpoint = result.unwrap_or_else(|e| panic!("{shown}: {e}"));
                assert!(!endpoint.is_override(), "{shown}");
                assert_eq!(
                    endpoint.signal_url(Signal::Traces),
                    format!("{base}/v1/traces"),
                    "{shown}"
                );
            }
            None => assert_eq!(
                result.unwrap_err(),
                TelemetryError::InvalidEndpoint,
                "{shown}"
            ),
        }
    }
}

#[test]
fn signal_url_joins_without_double_slashes() {
    for input in [
        "https://otel.example.com",
        "https://otel.example.com/",
        "https://otel.example.com///",
    ] {
        let endpoint = Endpoint::parse(input, &none()).unwrap();
        assert_eq!(
            endpoint.signal_url(Signal::Traces),
            "https://otel.example.com/v1/traces"
        );
        assert_eq!(
            endpoint.signal_url(Signal::Metrics),
            "https://otel.example.com/v1/metrics"
        );
    }
    let prefixed = Endpoint::parse("https://otel.example.com/tempo/", &none()).unwrap();
    assert_eq!(
        prefixed.signal_url(Signal::Metrics),
        "https://otel.example.com/tempo/v1/metrics"
    );
}

#[test]
fn override_url_is_used_as_given() {
    let endpoint =
        Endpoint::parse_override("https://otel.example.com/custom/path", &none()).unwrap();
    assert!(endpoint.is_override());
    for signal in Signal::ALL {
        assert_eq!(
            endpoint.signal_url(signal),
            "https://otel.example.com/custom/path"
        );
    }
    let with_query = Endpoint::parse_override("https://otel.example.com/x?a=b", &none()).unwrap();
    assert_eq!(
        with_query.signal_url(Signal::Traces),
        "https://otel.example.com/x?a=b"
    );
    // The same policy applies to an override.
    for input in [
        "http://otel.example.com/x",
        "https://u:p@otel.example.com/x",
        "https://otel.example.com/x#f",
        "https://10.0.0.1/x",
        "",
    ] {
        assert_eq!(
            Endpoint::parse_override(input, &none()).unwrap_err(),
            TelemetryError::InvalidEndpoint,
            "{input}"
        );
    }
}

#[test]
fn error_and_debug_never_echo_the_input() {
    const SENTINEL: &str = "SENTINEL-s3cr3t";
    let inputs = [
        format!("https://user:{SENTINEL}@otel.example.com"),
        format!("https://{SENTINEL}@otel.example.com"),
        format!("https://otel.example.com/?token={SENTINEL}"),
        format!("http://otel.example.com/{SENTINEL}"),
        format!("https://otel.example.com/#{SENTINEL}"),
        format!("https://10.0.0.1/{SENTINEL}"),
        format!("not a url {SENTINEL}"),
        format!("https://{}{SENTINEL}.example.com", "a".repeat(9000)),
    ];
    for input in &inputs {
        for result in [
            Endpoint::parse(input, &none()),
            Endpoint::parse_override(input, &none()),
        ] {
            if let Err(error) = result {
                assert!(!error.to_string().contains(SENTINEL));
                assert!(!format!("{error:?}").contains(SENTINEL));
            }
        }
        assert!(Endpoint::parse(input, &none()).is_err(), "{input:.40}");
    }
    // A value accepted by an override keeps its query out of Debug.
    let accepted = Endpoint::parse_override(
        &format!("https://otel.example.com/?token={SENTINEL}"),
        &none(),
    )
    .unwrap();
    assert!(!format!("{accepted:?}").contains(SENTINEL));
    assert!(!format!("{accepted:?}").contains("otel.example.com"));
    let base = Endpoint::parse("https://otel.example.com", &none()).unwrap();
    assert!(!format!("{base:?}").contains("otel.example.com"));
}

#[test]
fn empty_authority_is_refused_for_every_signal() {
    const SENTINEL: &str = "SENTINEL-s3cr3t";
    // One endpoint per signal: traces and metrics, which both share the base policy.
    for signal in Signal::ALL {
        for input in [
            format!("https:///{SENTINEL}"),
            format!("https:////{SENTINEL}"),
            format!("http:///{SENTINEL}"),
        ] {
            for result in [
                Endpoint::parse(&input, &both()),
                Endpoint::parse_override(&input, &both()),
            ] {
                let error = result.unwrap_err();
                assert_eq!(error, TelemetryError::InvalidEndpoint, "{signal:?}");
                assert!(!error.to_string().contains(SENTINEL));
                assert!(!format!("{error:?}").contains(SENTINEL));
            }
        }
    }
}

#[test]
fn tempo_default_needs_insecure_dev() {
    assert_eq!(
        Endpoint::tempo_default(&none()).unwrap_err(),
        TelemetryError::InvalidEndpoint
    );
    assert_eq!(
        Endpoint::tempo_default(&private()).unwrap_err(),
        TelemetryError::InvalidEndpoint
    );
    let endpoint = Endpoint::tempo_default(&dev()).unwrap();
    assert_eq!(
        endpoint.signal_url(Signal::Traces),
        "http://localhost:4318/v1/traces"
    );
    assert_eq!(
        endpoint,
        Endpoint::parse("http://localhost:4318", &dev()).unwrap()
    );
}

#[test]
fn tenant_header_name() {
    assert_eq!(TENANT_HEADER, "X-Scope-OrgID");
}

#[test]
fn options_builders() {
    let options = EndpointOptions::default()
        .with_allow_insecure_dev(true)
        .with_allow_private_hosts(true);
    assert_eq!(options, both());
    assert_eq!(EndpointOptions::default(), none());
}

#[test]
fn private_policy_checks_literals_only() {
    // A literal private address is refused without `allow_private_hosts`.
    assert_eq!(
        Endpoint::parse("https://10.0.0.5", &none()).err(),
        Some(TelemetryError::InvalidEndpoint)
    );
    assert_eq!(
        Endpoint::parse("https://localhost", &none()).err(),
        Some(TelemetryError::InvalidEndpoint)
    );
    // A DNS name is not resolved, so a name that may point at a private address is accepted:
    // the option is not an SSRF control.
    for name in [
        "https://internal.corp.example",
        "https://10.0.0.5.nip.io",
        "https://metadata.example.internal",
    ] {
        assert!(Endpoint::parse(name, &none()).is_ok(), "{name}");
    }
}

/// Plain `http` with `allow_insecure_dev` reaches loopback hosts, and private hosts only with
/// `allow_private_hosts` too; a DNS name or a public address is refused.
#[test]
fn insecure_dev_restricts_plaintext_to_loopback_and_private_hosts() {
    // (input, accepted with dev(), accepted with both())
    let rows = [
        ("http://collector.example.com", false, false),
        ("http://collector.example.com:4318/v1/traces", false, false),
        ("http://8.8.8.8", false, false),
        ("http://[2001:4860:4860::8888]", false, false),
        ("http://127.0.0.1", true, true),
        ("http://127.0.0.1:4318", true, true),
        ("http://[::1]", true, true),
        ("http://localhost", true, true),
        ("http://api.localhost:4318", true, true),
        ("http://10.0.0.5", false, true),
        ("http://192.168.1.5:4318", false, true),
        ("http://[fd00::1]", false, true),
    ];
    for (input, with_dev, with_both) in rows {
        for (options, accepted) in [(dev(), with_dev), (both(), with_both)] {
            for (kind, result) in [
                ("parse", Endpoint::parse(input, &options)),
                ("override", Endpoint::parse_override(input, &options)),
            ] {
                match result {
                    Ok(_) => assert!(accepted, "{kind} {input} {options:?} accepted"),
                    Err(e) => {
                        assert!(!accepted, "{kind} {input} {options:?} rejected");
                        assert_eq!(e, TelemetryError::InvalidEndpoint);
                    }
                }
            }
        }
        // Without `allow_insecure_dev` plain `http` is never accepted.
        for options in [none(), private()] {
            assert!(Endpoint::parse(input, &options).is_err(), "{input}");
            assert!(
                Endpoint::parse_override(input, &options).is_err(),
                "{input}"
            );
        }
    }
    // `https` is unchanged: a public name or address needs no option.
    for input in ["https://collector.example.com", "https://8.8.8.8"] {
        for options in [none(), dev(), private(), both()] {
            assert!(Endpoint::parse(input, &options).is_ok(), "{input}");
            assert!(Endpoint::parse_override(input, &options).is_ok(), "{input}");
        }
    }
    assert!(Endpoint::tempo_default(&dev()).is_ok());
}
