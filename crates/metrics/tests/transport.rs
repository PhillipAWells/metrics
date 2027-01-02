//! Transport models and the recording transport.

use pawells_metrics::{Transport, TransportError, TransportRequest, TransportResponse};

#[test]
fn debug_never_prints_header_values_url_query_or_body() {
    let request = TransportRequest::post("https://host.example/v1?token=SENTINEL_QUERY")
        .with_header("authorization", "Bearer SENTINEL_HEADER")
        .with_body(b"SENTINEL_BODY".to_vec());
    let response = TransportResponse::new(200)
        .with_header("set-cookie", "SENTINEL_RESPONSE_HEADER")
        .with_body(b"SENTINEL_RESPONSE_BODY".to_vec());
    let text = format!(
        "{request:?} {response:?} {:?}",
        std::slice::from_ref(&request)
    );
    assert!(text.contains("TransportRequest"));
    for sentinel in [
        "SENTINEL",
        "host.example",
        "authorization",
        "set-cookie",
        "token",
    ] {
        assert!(!text.contains(sentinel), "leaked {sentinel}: {text}");
    }
    #[cfg(feature = "testing")]
    {
        use pawells_metrics::RecordingTransport;
        let transport = RecordingTransport::new();
        transport.respond_with(response);
        let _ = transport.send(&request);
        let text = format!("{transport:?}");
        assert!(!text.contains("SENTINEL") && !text.contains("host.example"));
    }
}

#[test]
fn header_lookup_is_case_insensitive() {
    let response = TransportResponse::new(429)
        .with_header("Retry-After", "7")
        .with_header("retry-after", "9");
    assert_eq!(response.header("RETRY-AFTER"), Some("7"));
    assert_eq!(response.header("retry-after"), Some("7"));
    assert_eq!(response.header("x-other"), None);
    let request = TransportRequest::put("u").with_header("Content-Type", "a");
    assert_eq!(request.header("content-type"), Some("a"));
}

#[test]
fn transport_error_is_value_free() {
    fn assert_copy<T: Copy>() {}
    assert_copy::<TransportError>();
    for error in [
        TransportError::Connect,
        TransportError::Timeout,
        TransportError::Tls,
        TransportError::Io,
        TransportError::Protocol,
        TransportError::TooLarge,
        TransportError::Invalid,
    ] {
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("://"));
        assert!(shown.len() < 80, "{shown}");
    }
}

#[test]
fn types_are_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TransportRequest>();
    assert_send_sync::<TransportResponse>();
    assert_send_sync::<TransportError>();
    assert_send_sync::<Box<dyn Transport>>();
    #[cfg(feature = "testing")]
    assert_send_sync::<pawells_metrics::RecordingTransport>();
}

#[cfg(feature = "testing")]
mod recording {
    use pawells_metrics::{
        RecordingTransport, Transport, TransportError, TransportRequest, TransportResponse,
    };

    #[test]
    fn recording_transport_returns_scripted_results_in_order() {
        let transport = RecordingTransport::new();
        transport.respond_with(TransportResponse::new(503));
        transport.fail_with(TransportError::Connect);
        transport.respond_with(TransportResponse::new(204));
        let request = TransportRequest::post("https://h.example/");
        assert_eq!(transport.send(&request).unwrap().status(), 503);
        assert_eq!(transport.send(&request), Err(TransportError::Connect));
        assert_eq!(transport.send(&request).unwrap().status(), 204);
        assert_eq!(transport.remaining(), 0);
        assert_eq!(transport.send(&request).unwrap().status(), 200);
        assert_eq!(transport.sent(), 4);
    }

    #[test]
    fn recording_transport_keeps_a_bounded_history() {
        let transport = RecordingTransport::with_history(2);
        for n in 0..5_u8 {
            let _ = transport.send(&TransportRequest::post("u").with_body(vec![n]));
        }
        let kept = transport.requests();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].body(), [3]);
        assert_eq!(kept[1].body(), [4]);
        assert_eq!(transport.sent(), 5);
    }
}

#[test]
fn cloned_request_shares_its_body() {
    let bytes = b"payload".to_vec();
    let pointer = bytes.as_ptr();
    let request = TransportRequest::post("https://host.example/v1").with_body(bytes);
    // A moved `Vec` keeps its allocation: the body bytes are not copied.
    assert_eq!(request.body().as_ptr(), pointer);
    let clone = request.clone();
    assert!(std::sync::Arc::ptr_eq(
        &request.shared_body(),
        &clone.shared_body()
    ));
    let shared = request.shared_body();
    let again = TransportRequest::post("https://host.example/v1").with_body(shared.clone());
    assert!(std::sync::Arc::ptr_eq(&again.shared_body(), &shared));
    assert_eq!(again.body(), b"payload");
}
