//! A scripted loopback OTLP/HTTP server for the fake-server tests.
//!
//! One thread accepts one connection per scripted reply, reads the whole request, replies with
//! `Connection: close` and reports what it saw over a channel. Nothing sleeps: the test thread
//! waits on the channel with a bounded `recv_timeout`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// The hang guard of a wait for the server thread; a passing run never waits this long.
const WAIT: Duration = Duration::from_secs(5);

/// One scripted reply.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    /// A reply with `status`, no headers and no body.
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Adds a response header.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sets the response body.
    pub fn body(mut self, body: &str) -> Self {
        self.body = body.as_bytes().to_vec();
        self
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {} Scripted\r\n", self.status).into_bytes();
        for (name, value) in &self.headers {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                self.body.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&self.body);
        out
    }
}

/// A request as the server saw it.
#[derive(Clone, Debug)]
pub struct Captured {
    /// The request line, such as `POST /v1/traces HTTP/1.1`.
    pub request_line: String,
    /// Header names (lower-cased) and values, in wire order.
    pub headers: Vec<(String, String)>,
    /// The raw body.
    pub body: Vec<u8>,
}

impl Captured {
    /// The first header named `name` (compared in lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The running server; it stops after the last scripted reply.
pub struct FakeOtlp {
    base_url: String,
    captured: Receiver<Captured>,
    handle: JoinHandle<()>,
    expected: usize,
}

impl FakeOtlp {
    /// Starts a server that answers its connections with `replies`, in order.
    pub fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, captured) = mpsc::channel();
        let expected = replies.len();
        let handle = thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let request = read_request(&mut stream);
                // A write failure means the client gave up early; the test sees that itself.
                let _ = stream.write_all(&reply.bytes());
                let _ = stream.flush();
                if tx.send(request).is_err() {
                    return;
                }
            }
        });
        Self {
            base_url,
            captured,
            handle,
            expected,
        }
    }

    /// The base URL, such as `http://127.0.0.1:41234`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Waits for every scripted request, joins the server thread and returns what it saw.
    ///
    /// Fails the test when a scripted request never arrived within the wait bound.
    pub fn finish(self) -> Vec<Captured> {
        let seen = self.collect(self.expected);
        assert_eq!(seen.len(), self.expected, "scripted requests that arrived");
        self.handle.join().unwrap();
        seen
    }

    /// Waits for `count` requests; returns the ones that arrived in time.
    pub fn collect(&self, count: usize) -> Vec<Captured> {
        (0..count)
            .map_while(|_| self.captured.recv_timeout(WAIT).ok())
            .collect()
    }
}

/// Reads the request head and the declared body.
fn read_request(stream: &mut std::net::TcpStream) -> Captured {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let length = parse_head(&data[..end])
                .1
                .iter()
                .find(|(n, _)| n == "content-length")
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= end + 4 + length {
                break;
            }
        }
    }
    let end = data
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(data.len());
    let (request_line, headers) = parse_head(&data[..end]);
    let body = data.get(end + 4..).unwrap_or_default().to_vec();
    Captured {
        request_line,
        headers,
        body,
    }
}

fn parse_head(head: &[u8]) -> (String, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    (request_line, headers)
}
