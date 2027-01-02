#![cfg(feature = "http")]
//! Fault tests for `HttpTransport` against a scripted loopback server.
//!
//! Every timeout is 50 ms and no test calls `thread::sleep`: the server thread is coordinated with
//! channels and socket timeouts, and a stalled connection is released only after the client has
//! returned. The elapsed-time assertions are hang guards with generous headroom, not tight bounds.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pawells_metrics::{
    HttpTransport, HttpTransportConfig, Transport, TransportError, TransportRequest, Verdict,
    classify_error, classify_status,
};

const TIMEOUT: Duration = Duration::from_millis(50);
/// Upper bound that only a hung call can reach; the real wait is about one 50 ms timeout.
const HANG_GUARD: Duration = Duration::from_secs(2);

fn config() -> HttpTransportConfig {
    HttpTransportConfig::default()
        .with_connect_timeout(TIMEOUT)
        .with_read_timeout(TIMEOUT)
        .with_write_timeout(TIMEOUT)
}

fn transport(config: HttpTransportConfig) -> HttpTransport {
    HttpTransport::new(config).unwrap()
}

/// Runs `script` on the first accepted connection. The script receives the stream and a receiver
/// that yields once the client call has returned (or the sender was dropped).
fn serve<F>(script: F) -> (String, Sender<()>, JoinHandle<()>)
where
    F: FnOnce(TcpStream, mpsc::Receiver<()>) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        script(stream, done_rx);
    });
    (url, done_tx, handle)
}

/// Reads until the request head and the declared body are in.
fn read_request(stream: &mut TcpStream) {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return;
        }
        data.extend_from_slice(&chunk[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap_or(0));
            if data.len() >= end + 4 + length {
                return;
            }
        }
    }
}

/// Serves `reply` after the request, then closes. A write failure (the client gave up early) is
/// not a test failure.
fn serve_reply(reply: Vec<u8>) -> (String, JoinHandle<()>) {
    let (url, _done, handle) = serve(move |mut stream, _| {
        read_request(&mut stream);
        let _ = stream.write_all(&reply);
        let _ = stream.flush();
    });
    (url, handle)
}

fn post(url: &str) -> TransportRequest {
    TransportRequest::post(format!("{url}/v1/traces"))
}

fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[test]
fn slow_response_is_a_timeout_error() {
    let (url, done, server) = serve(|mut stream, done| {
        read_request(&mut stream);
        let _ = done.recv();
    });
    let started = Instant::now();
    let result = transport(config()).send(&post(&url));
    let elapsed = started.elapsed();
    done.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Timeout);
    assert!(elapsed < HANG_GUARD, "{elapsed:?}");
}

#[test]
fn truncated_response_is_a_protocol_error() {
    let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec();
    reply.extend_from_slice(b"short");
    let (url, server) = serve_reply(reply);
    let result = transport(config()).send(&post(&url));
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Protocol);
}

#[test]
fn oversized_body_keeps_the_status_for_classification() {
    for (status, verdict) in [
        (200, Verdict::Success),
        (503, Verdict::Retryable { after: None }),
        (400, Verdict::Permanent),
    ] {
        let mut reply =
            format!("HTTP/1.1 {status} Scripted\r\nContent-Length: 200\r\n\r\n").into_bytes();
        reply.extend_from_slice(&[b'x'; 200]);
        let (url, server) = serve_reply(reply);
        let result = transport(config().with_max_response_bytes(16)).send(&post(&url));
        server.join().unwrap();
        let response = result.unwrap();
        assert_eq!(response.status(), status);
        assert!(response.body().is_empty());
        assert_eq!(classify_status(response.status(), None), verdict);
    }
}

#[test]
fn connection_reset_is_an_io_error_and_retryable() {
    let (url, done, server) = serve(|stream, done| {
        // Wait until the request is in the receive buffer, then close without reading it: the
        // kernel answers unread data with a reset.
        let mut probe = [0u8; 1];
        let _ = stream.peek(&mut probe);
        drop(stream);
        let _ = done.recv();
    });
    let result = transport(config()).send(&post(&url).with_body(b"payload".to_vec()));
    done.send(()).unwrap();
    server.join().unwrap();
    let error = result.unwrap_err();
    assert_eq!(error, TransportError::Io);
    assert_eq!(classify_error(error), Verdict::Retryable { after: None });
}

#[test]
fn connection_refused_is_a_connect_error() {
    let result = transport(config()).send(&post(&closed_port_url()));
    let error = result.unwrap_err();
    // Linux answers a closed loopback port at once (`Connect`). Windows retries the SYN for about
    // two seconds before reporting the refusal, so the 50 ms connect timeout fires first
    // (`Timeout`). Both are the connect phase failing and both are retryable.
    assert!(
        matches!(error, TransportError::Connect | TransportError::Timeout),
        "{error:?}"
    );
    assert_eq!(classify_error(error), Verdict::Retryable { after: None });
}

#[test]
fn redirect_is_not_followed_and_is_permanent() {
    // The redirect target is a closed port: following it would surface a connect error.
    let target = closed_port_url();
    let reply = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}/elsewhere\r\nContent-Length: 0\r\n\r\n"
    );
    let (url, server) = serve_reply(reply.into_bytes());
    let response = transport(config()).send(&post(&url)).unwrap();
    server.join().unwrap();
    assert_eq!(response.status(), 307);
    assert_eq!(
        response.header("location"),
        Some(format!("{target}/elsewhere").as_str())
    );
    assert_eq!(classify_status(response.status(), None), Verdict::Permanent);
}

#[test]
fn oversized_response_head_is_rejected() {
    let mut reply = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
    reply.extend_from_slice(&vec![b'a'; 64 * 1024]);
    reply.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
    let (url, server) = serve_reply(reply);
    let result = transport(config()).send(&post(&url));
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::TooLarge);
}

#[test]
fn errors_never_contain_the_url_or_body() {
    const URL_SENTINEL: &str = "SENTINEL-URL-7f3a";
    const BODY_SENTINEL: &str = "SENTINEL-BODY-9c1d";
    const REPLY_SENTINEL: &str = "SENTINEL-REPLY-4e8b";

    let request = |base: &str| {
        TransportRequest::post(format!("{base}/{URL_SENTINEL}?token={URL_SENTINEL}"))
            .with_header("authorization", format!("Bearer {URL_SENTINEL}"))
            .with_body(BODY_SENTINEL.as_bytes().to_vec())
    };

    let mut errors = Vec::new();

    errors.push(transport(config()).send(&request(&closed_port_url())));

    let (url, done, server) = serve(|mut stream, done| {
        read_request(&mut stream);
        let _ = done.recv();
    });
    errors.push(transport(config()).send(&request(&url)));
    done.send(()).unwrap();
    server.join().unwrap();

    let mut truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n".to_vec();
    truncated.extend_from_slice(REPLY_SENTINEL.as_bytes());
    let (url, server) = serve_reply(truncated);
    errors.push(transport(config()).send(&request(&url)));
    server.join().unwrap();

    // An oversized body keeps its status (no error); an oversized head is the size error.
    let mut oversized = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
    oversized.extend_from_slice(REPLY_SENTINEL.as_bytes());
    oversized.extend_from_slice(&vec![b'a'; 64 * 1024]);
    oversized.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
    let (url, server) = serve_reply(oversized);
    errors.push(transport(config()).send(&request(&url)));
    server.join().unwrap();

    errors.push(transport(config()).send(&request("ftp://127.0.0.1")));

    assert_eq!(errors.len(), 5);
    for result in errors {
        let error = result.unwrap_err();
        for shown in [format!("{error:?}"), error.to_string()] {
            for sentinel in [URL_SENTINEL, BODY_SENTINEL, REPLY_SENTINEL, "127.0.0.1"] {
                assert!(!shown.contains(sentinel), "{shown}");
            }
        }
    }
}

#[test]
fn slow_loris_does_not_hang_beyond_the_per_operation_timeout() {
    // The server sends part of the status line and head, then stalls.
    let (url, done, server) = serve(|mut stream, done| {
        read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nX-Slow: ");
        let _ = stream.flush();
        let _ = done.recv();
    });
    let started = Instant::now();
    let result = transport(config()).send(&post(&url));
    let elapsed = started.elapsed();
    done.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Timeout);
    assert!(elapsed < HANG_GUARD, "{elapsed:?}");
}

#[test]
fn trickling_response_ends_at_the_total_timeout() {
    // One byte of the head every 20 ms: each read finishes inside the 50 ms read timeout, so only
    // the total timeout can end the call. The pause is a channel wait, not a sleep.
    let (url, done, server) = serve(|mut stream, done| {
        read_request(&mut stream);
        for byte in b"HTTP/1.1 200 OK\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" {
            if stream.write_all(&[*byte]).is_err() || stream.flush().is_err() {
                return;
            }
            if !matches!(
                done.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                return;
            }
        }
        let _ = done.recv();
    });
    let started = Instant::now();
    let result =
        transport(config().with_total_timeout(Duration::from_millis(200))).send(&post(&url));
    let elapsed = started.elapsed();
    done.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(result.unwrap_err(), TransportError::Timeout);
    // The trickle alone would last over a second; the 200 ms total ends it well before.
    assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");
}
