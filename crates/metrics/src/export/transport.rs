//! The `Transport` trait and request, response and error models.
//!
//! A [`Transport`] sends one request and returns one response; it makes a single attempt and
//! never retries, follows redirects or classifies the status. The models are plain data owned by
//! this crate: no `pawells-core-native` type appears in them. Header values, URLs and bodies
//! can carry credentials, so no `Debug` impl prints them and [`TransportError`] carries no value.

use std::fmt;
use std::sync::Arc;

use thiserror::Error;

#[cfg(feature = "testing")]
use std::collections::VecDeque;
#[cfg(feature = "testing")]
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The HTTP method of a [`TransportRequest`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::HttpMethod;
///
/// assert_eq!(HttpMethod::Post.as_str(), "POST");
/// assert_eq!(HttpMethod::Put.as_str(), "PUT");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HttpMethod {
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
}

impl HttpMethod {
    /// The method name in upper case.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
        }
    }
}

/// One outgoing request.
///
/// Headers keep their insertion order; a name may repeat. Header values, the URL and the body are
/// stored as given and never printed: `Debug` shows the method, the header count and the body
/// length. The body is a shared `Arc<Vec<u8>>`, so cloning a request (a retry, a recording
/// transport) never copies the bytes, and a `Vec<u8>` handed to [`with_body`](Self::with_body)
/// is moved in without a copy.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{HttpMethod, TransportRequest};
///
/// let request = TransportRequest::post("https://collector.example/v1/traces")
///     .with_header("content-type", "application/json")
///     .with_body(b"{}".to_vec());
/// assert_eq!(request.method(), HttpMethod::Post);
/// assert_eq!(request.headers().len(), 1);
/// assert_eq!(request.body(), b"{}");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct TransportRequest {
    method: HttpMethod,
    url: String,
    headers: Vec<(String, String)>,
    body: Arc<Vec<u8>>,
}

impl TransportRequest {
    /// A request with `method` and `url`, no headers and an empty body.
    #[must_use]
    pub fn new(method: HttpMethod, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Arc::default(),
        }
    }

    /// A `POST` request to `url`.
    #[must_use]
    pub fn post(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Post, url)
    }

    /// A `PUT` request to `url`.
    #[must_use]
    pub fn put(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Put, url)
    }

    /// Appends a header; an existing header of the same name is kept.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Replaces the body.
    ///
    /// A `Vec<u8>` is moved into a new `Arc` without copying its bytes; an `Arc<Vec<u8>>` is
    /// shared as is, so a caller that retries keeps one `Arc` and builds each attempt from a
    /// clone of it.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<Arc<Vec<u8>>>) -> Self {
        self.body = body.into();
        self
    }

    /// The method.
    #[must_use]
    pub const fn method(&self) -> HttpMethod {
        self.method
    }

    /// The target URL, as given.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The headers as `(name, value)` pairs in insertion order.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The first value of the header `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// The body bytes.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The shared body: a clone of the `Arc`, never of the bytes.
    #[must_use]
    pub fn shared_body(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.body)
    }
}

impl fmt::Debug for TransportRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportRequest")
            .field("method", &self.method)
            .field("headers", &self.headers.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// One response from a [`Transport`].
///
/// `Debug` shows the status, the header count and the body length, never header values or body
/// bytes.
///
/// # Examples
///
/// ```
/// use pawells_metrics::TransportResponse;
///
/// let response = TransportResponse::new(429).with_header("Retry-After", "5");
/// assert_eq!(response.status(), 429);
/// assert_eq!(response.header("retry-after"), Some("5"));
/// assert_eq!(response.header("missing"), None);
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct TransportResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl TransportResponse {
    /// A response with `status`, no headers and an empty body.
    #[must_use]
    pub const fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Appends a header; an existing header of the same name is kept.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Replaces the body.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// The HTTP status code.
    #[must_use]
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// The headers as `(name, value)` pairs in the order received.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The first value of the header `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// The response body, already limited by the transport.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

impl fmt::Debug for TransportResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Why a [`Transport`] returned no response.
///
/// The enum is value-free: it carries no URL, header, body or system error text.
///
/// # Examples
///
/// ```
/// use pawells_metrics::TransportError;
///
/// let err = TransportError::Timeout;
/// assert_eq!(err.to_string(), "transport timed out");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The connection could not be established.
    #[error("transport could not connect")]
    Connect,
    /// A connect, write or read deadline passed.
    #[error("transport timed out")]
    Timeout,
    /// The TLS handshake or certificate check failed.
    #[error("transport TLS failure")]
    Tls,
    /// The connection failed while sending or receiving.
    #[error("transport I/O failure")]
    Io,
    /// The peer broke the HTTP protocol.
    #[error("transport protocol violation")]
    Protocol,
    /// The response exceeded the size limit.
    #[error("transport response too large")]
    TooLarge,
    /// The request was not valid (URL, header or method).
    #[error("transport request invalid")]
    Invalid,
}

/// Sends one request and returns one response.
///
/// An implementation makes a single attempt: it does not retry, follow redirects or judge the
/// status (a `500` is an `Ok` response). It is shared across threads and may block.
pub trait Transport: Send + Sync {
    /// Sends `request` and returns the response.
    ///
    /// # Errors
    ///
    /// Returns a [`TransportError`] when no response was received.
    fn send(&self, request: &TransportRequest) -> Result<TransportResponse, TransportError>;
}

#[cfg(feature = "testing")]
struct RecordingState {
    script: VecDeque<Result<TransportResponse, TransportError>>,
    history: VecDeque<TransportRequest>,
    sent: u64,
}

/// A scripted [`Transport`] for tests (feature `testing`).
///
/// Each [`send`](Transport::send) records the request and pops the next scripted result in the
/// order added by [`respond_with`](Self::respond_with) and [`fail_with`](Self::fail_with). With
/// an empty script it answers `200` with no headers and no body. The history keeps the most
/// recent requests (default [`Self::DEFAULT_HISTORY`], oldest dropped first); [`sent`](Self::sent)
/// counts every request. A poisoned lock is recovered. `Debug` prints counts only.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{RecordingTransport, Transport, TransportError, TransportRequest, TransportResponse};
///
/// let transport = RecordingTransport::new();
/// transport.respond_with(TransportResponse::new(503));
/// transport.fail_with(TransportError::Timeout);
///
/// let request = TransportRequest::post("https://collector.example/v1/traces");
/// assert_eq!(transport.send(&request).map(|r| r.status()), Ok(503));
/// assert_eq!(transport.send(&request).map(|r| r.status()), Err(TransportError::Timeout));
/// assert_eq!(transport.requests().len(), 2);
/// ```
#[cfg(feature = "testing")]
pub struct RecordingTransport {
    history_capacity: usize,
    state: Mutex<RecordingState>,
}

#[cfg(feature = "testing")]
impl RecordingTransport {
    /// The history size of [`RecordingTransport::new`].
    pub const DEFAULT_HISTORY: usize = 64;

    /// A transport with an empty script and the default history size.
    #[must_use]
    pub fn new() -> Self {
        Self::with_history(Self::DEFAULT_HISTORY)
    }

    /// A transport that keeps at most `capacity` requests; zero is treated as one.
    #[must_use]
    pub fn with_history(capacity: usize) -> Self {
        Self {
            history_capacity: capacity.max(1),
            state: Mutex::new(RecordingState {
                script: VecDeque::new(),
                history: VecDeque::new(),
                sent: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RecordingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `response` as the next scripted result.
    pub fn respond_with(&self, response: TransportResponse) {
        self.lock().script.push_back(Ok(response));
    }

    /// Queues `error` as the next scripted result.
    pub fn fail_with(&self, error: TransportError) {
        self.lock().script.push_back(Err(error));
    }

    /// Clones of the retained requests, oldest first.
    #[must_use]
    pub fn requests(&self) -> Vec<TransportRequest> {
        self.lock().history.iter().cloned().collect()
    }

    /// The number of requests sent, including those already dropped from the history.
    #[must_use]
    pub fn sent(&self) -> u64 {
        self.lock().sent
    }

    /// The number of scripted results not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.lock().script.len()
    }
}

#[cfg(feature = "testing")]
impl Default for RecordingTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "testing")]
impl Transport for RecordingTransport {
    fn send(&self, request: &TransportRequest) -> Result<TransportResponse, TransportError> {
        let mut state = self.lock();
        state.sent = state.sent.saturating_add(1);
        if state.history.len() >= self.history_capacity {
            state.history.pop_front();
        }
        state.history.push_back(request.clone());
        state
            .script
            .pop_front()
            .unwrap_or_else(|| Ok(TransportResponse::new(200)))
    }
}

#[cfg(feature = "testing")]
impl fmt::Debug for RecordingTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("RecordingTransport")
            .field("sent", &state.sent)
            .field("history", &state.history.len())
            .field("scripted", &state.script.len())
            .finish()
    }
}
