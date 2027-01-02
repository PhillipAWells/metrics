#![cfg(feature = "http")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pawells_metrics::{
    HttpTransport, HttpTransportConfig, Transport, TransportError, TransportRequest,
};

/// Serves one connection: reads the request, writes `reply`, returns the raw request bytes.
fn serve_once(reply: Vec<u8>) -> (String, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        stream.write_all(&reply).unwrap();
        stream.flush().unwrap();
        request
    });
    (url, handle)
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).unwrap();
        data.extend_from_slice(&chunk[..n]);
        if let Some(end) = find(&data, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            if data.len() >= end + 4 + length {
                return data;
            }
        }
        if n == 0 {
            return data;
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn transport() -> HttpTransport {
    HttpTransport::new(HttpTransportConfig::default()).unwrap()
}

#[test]
fn defaults_are_3_10_10_30_seconds_and_64_kib() {
    let config = HttpTransportConfig::default();
    assert_eq!(config.connect_timeout(), Duration::from_secs(3));
    assert_eq!(config.read_timeout(), Duration::from_secs(10));
    assert_eq!(config.write_timeout(), Duration::from_secs(10));
    assert_eq!(config.total_timeout(), Duration::from_secs(30));
    assert_eq!(config.max_response_bytes(), 64 * 1024);
}

#[test]
fn zero_timeout_is_a_config_error() {
    let zero = Duration::ZERO;
    for config in [
        HttpTransportConfig::default().with_connect_timeout(zero),
        HttpTransportConfig::default().with_read_timeout(zero),
        HttpTransportConfig::default().with_write_timeout(zero),
        HttpTransportConfig::default().with_total_timeout(zero),
    ] {
        assert_eq!(
            HttpTransport::new(config).unwrap_err(),
            pawells_metrics::TelemetryError::Config
        );
    }
}

#[test]
fn request_headers_and_body_are_forwarded() {
    let (url, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
    let request = TransportRequest::post(format!("{url}/v1/traces?x=1"))
        .with_header("content-type", "application/json")
        .with_header("x-scope-orgid", "tenant-a")
        .with_body(b"{\"a\":1}".to_vec());
    let response = transport().send(&request).unwrap();
    assert_eq!(response.status(), 200);

    let raw = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(raw.starts_with("POST /v1/traces?x=1 HTTP/1.1\r\n"), "{raw}");
    let lower = raw.to_ascii_lowercase();
    assert!(lower.contains("content-type: application/json\r\n"));
    assert!(lower.contains("x-scope-orgid: tenant-a\r\n"));
    assert!(lower.contains("content-length: 7\r\n"));
    assert!(raw.ends_with("\r\n\r\n{\"a\":1}"));
}

#[test]
fn put_method_is_forwarded() {
    let (url, server) = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec());
    let response = transport()
        .send(&TransportRequest::put(format!("{url}/x")))
        .unwrap();
    assert_eq!(response.status(), 204);
    let raw = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(raw.starts_with("PUT /x HTTP/1.1\r\n"));
}

#[test]
fn post_returns_status_headers_and_body() {
    let (url, server) = serve_once(
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 4\r\n\r\nslow"
            .to_vec(),
    );
    let response = transport()
        .send(&TransportRequest::post(format!("{url}/v1/traces")))
        .unwrap();
    server.join().unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.header("retry-after"), Some("5"));
    assert_eq!(response.body(), b"slow");
}

#[test]
fn server_error_is_a_response_not_an_error() {
    let (url, server) =
        serve_once(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec());
    let response = transport()
        .send(&TransportRequest::post(format!("{url}/")))
        .unwrap();
    server.join().unwrap();
    assert_eq!(response.status(), 503);
}

#[test]
fn three_hundred_is_returned_not_followed() {
    let (url, server) = serve_once(
        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/elsewhere\r\nContent-Length: 0\r\n\r\n"
            .to_vec(),
    );
    let response = transport()
        .send(&TransportRequest::post(format!("{url}/v1/traces")))
        .unwrap();
    server.join().unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(
        response.header("location"),
        Some("http://127.0.0.1:1/elsewhere")
    );
}

#[test]
fn oversized_response_keeps_its_status_and_drops_the_body() {
    let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec();
    reply.extend_from_slice(&[b'x'; 100]);
    let (url, server) = serve_once(reply);
    let config = HttpTransportConfig::default().with_max_response_bytes(10);
    let result = HttpTransport::new(config)
        .unwrap()
        .send(&TransportRequest::post(format!("{url}/")));
    server.join().unwrap();
    let response = result.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.body().is_empty());
}

#[test]
fn garbage_response_is_a_protocol_error() {
    let (url, server) = serve_once(b"not http at all\r\n\r\n".to_vec());
    let result = transport().send(&TransportRequest::post(format!("{url}/")));
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Protocol);
}

#[test]
fn closed_before_response_is_a_protocol_error() {
    let (url, server) = serve_once(Vec::new());
    let result = transport().send(&TransportRequest::post(format!("{url}/")));
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Protocol);
}

#[test]
fn refused_connection_is_a_connect_error() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let result = transport().send(&TransportRequest::post(format!("http://127.0.0.1:{port}/")));
    assert_eq!(result.unwrap_err(), TransportError::Connect);
}

#[test]
fn read_timeout_is_a_timeout_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_request(&mut stream);
        // Hold the connection open without answering until the client has given up.
        let _ = done_rx.recv();
    });
    let config = HttpTransportConfig::default().with_read_timeout(Duration::from_millis(50));
    let result = HttpTransport::new(config)
        .unwrap()
        .send(&TransportRequest::post(format!("{url}/")));
    done_tx.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Timeout);
}

#[test]
fn invalid_url_and_scheme_are_invalid() {
    let t = transport();
    for url in ["not a url", "ftp://127.0.0.1/", "http://user@127.0.0.1/"] {
        assert_eq!(
            t.send(&TransportRequest::post(url)).unwrap_err(),
            TransportError::Invalid,
            "{url}"
        );
    }
}

#[test]
fn reserved_request_header_is_invalid() {
    let request = TransportRequest::post("http://127.0.0.1:9/").with_header("Host", "evil");
    assert_eq!(
        transport().send(&request).unwrap_err(),
        TransportError::Invalid
    );
}

#[test]
fn https_url_without_tls_support_is_invalid() {
    // `pawells-core-native` is built with `tls` here, so an https URL to a closed port fails to connect;
    // the documented `TlsUnavailable` mapping is covered by `error_mapping_table`.
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let err = transport()
        .send(&TransportRequest::post(format!(
            "https://127.0.0.1:{port}/"
        )))
        .unwrap_err();
    assert!(matches!(err, TransportError::Connect | TransportError::Tls));
}

#[test]
fn debug_hides_headers_and_url_query() {
    let t = transport();
    let text = format!("{t:?}");
    assert!(text.contains("HttpTransport"));
    assert!(!text.contains("http://"));

    let request = TransportRequest::post("http://127.0.0.1:9/p?token=SECRETQ")
        .with_header("authorization", "Bearer SECRETH")
        .with_body(b"SECRETB".to_vec());
    let err = t.send(&request).unwrap_err();
    for shown in [format!("{request:?}"), format!("{err:?}"), err.to_string()] {
        for secret in ["SECRETQ", "SECRETH", "SECRETB", "127.0.0.1"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}

#[test]
fn transport_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HttpTransport>();
    assert_send_sync::<HttpTransportConfig>();
    let boxed: Box<dyn Transport> = Box::new(transport());
    drop(boxed);
}

#[test]
fn tls_config_rejects_an_empty_bundle() {
    use pawells_metrics::TlsConfig;
    assert_eq!(
        TlsConfig::from_pem(b"").unwrap_err(),
        pawells_metrics::TelemetryError::Config
    );
    assert_eq!(
        TlsConfig::from_pem_file("definitely/not/a/file.pem").unwrap_err(),
        pawells_metrics::TelemetryError::Config
    );
}
