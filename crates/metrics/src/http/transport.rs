//! `HttpTransport` over `pawells-core-native` (feature `http`).
//!
//! One request opens one connection on the calling thread, makes a single attempt and closes the
//! connection. Redirects are not followed and the status is not judged. No `rustls` type is public:
//! TLS roots are chosen through [`TlsConfig`]. Without one, the operating-system roots are loaded
//! once per transport, on its first `https` request, and shared by its clones.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use pawells_core::http::Limits;
use pawells_core_native::http_client::{HttpClient, HttpError, HttpRequest};
use pawells_core_native::tls;

use crate::error::TelemetryError;
use crate::export::{Transport, TransportError, TransportRequest, TransportResponse};

/// TLS trust roots for `https` endpoints.
///
/// Without a `TlsConfig` an `https` request trusts the operating-system roots. They are loaded once
/// per [`HttpTransport`], on its first `https` request (so a transport used only for `http` never
/// loads them), and shared by the transport's clones; a failed load is not stored and is retried on
/// the next `https` request. A `TlsConfig` is built once, shared by clones and exposes no `rustls`
/// type. `Debug` prints nothing about the roots.
///
/// # Examples
///
/// ```no_run
/// use pawells_metrics::{HttpTransport, HttpTransportConfig, TlsConfig};
///
/// let tls = TlsConfig::from_pem_file("/etc/ssl/collector-ca.pem")?;
/// let transport = HttpTransport::new(HttpTransportConfig::default().with_tls(tls))?;
/// # let _ = transport;
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone)]
pub struct TlsConfig {
    /// A client that carries the TLS configuration; timeouts and limits are applied on top of it.
    client: HttpClient,
}

impl TlsConfig {
    /// Trusts the operating-system root certificates.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the system store yields no usable root.
    pub fn native_roots() -> Result<Self, TelemetryError> {
        let config = tls::client_config().map_err(|_| TelemetryError::Config)?;
        Ok(Self {
            client: HttpClient::new().tls_config(Arc::new(config)),
        })
    }

    /// Trusts only the certificates in the PEM bundle `pem`.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the bundle holds no valid certificate.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TelemetryError> {
        let config = tls::client_config_with_pem(pem).map_err(|_| TelemetryError::Config)?;
        Ok(Self {
            client: HttpClient::new().tls_config(Arc::new(config)),
        })
    }

    /// Trusts only the certificates in the PEM bundle file at `path`.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when the file cannot be read or holds no valid certificate.
    pub fn from_pem_file(path: impl AsRef<Path>) -> Result<Self, TelemetryError> {
        let config = tls::client_config_with_pem_file(path).map_err(|_| TelemetryError::Config)?;
        Ok(Self {
            client: HttpClient::new().tls_config(Arc::new(config)),
        })
    }
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfig").finish_non_exhaustive()
    }
}

/// Timeouts and the response bound of an [`HttpTransport`].
///
/// Defaults: connect 3 s, read 10 s, write 10 s, a 30 s total and a 64 KiB response body bound.
/// The connect, read and write timeouts apply per operation (each connect attempt, each socket
/// read and each socket write); the total timeout bounds the whole send, from the first connect
/// attempt to the last response byte, so a peer that trickles bytes inside each read timeout
/// cannot keep a send alive. All four must be non-zero; [`HttpTransport::new`] rejects a zero
/// timeout.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use pawells_metrics::HttpTransportConfig;
///
/// let config = HttpTransportConfig::default();
/// assert_eq!(config.connect_timeout(), Duration::from_secs(3));
/// assert_eq!(config.read_timeout(), Duration::from_secs(10));
/// assert_eq!(config.write_timeout(), Duration::from_secs(10));
/// assert_eq!(config.total_timeout(), Duration::from_secs(30));
/// assert_eq!(config.max_response_bytes(), 64 * 1024);
///
/// let config = config.with_read_timeout(Duration::from_secs(2));
/// assert_eq!(config.read_timeout(), Duration::from_secs(2));
/// ```
#[derive(Clone, Debug)]
pub struct HttpTransportConfig {
    connect_timeout: Duration,
    read_timeout: Duration,
    write_timeout: Duration,
    total_timeout: Duration,
    max_response_bytes: u64,
    tls: Option<TlsConfig>,
}

impl HttpTransportConfig {
    /// The default response body bound in bytes (64 KiB). See
    /// [`with_max_response_bytes`](Self::with_max_response_bytes).
    pub const DEFAULT_MAX_RESPONSE_BYTES: u64 = 64 * 1024;

    /// Sets the timeout of each connect attempt.
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the timeout of each socket read.
    #[must_use]
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// Sets the timeout of each socket write.
    #[must_use]
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Sets the timeout of a whole send, from the first connect attempt to the last response
    /// byte. It caps each per-operation timeout by the time left. Host name resolution cannot be
    /// interrupted; the total is checked once it returns.
    #[must_use]
    pub fn with_total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = timeout;
        self
    }

    /// Sets the largest response body kept. A longer body does not fail the request: the transport
    /// stops reading at the bound and returns the status and headers with an empty body, so the
    /// caller still classifies the response by its status (a `2xx` stays a success). Only a
    /// response head over the codec's head limits fails, with [`TransportError::TooLarge`].
    #[must_use]
    pub fn with_max_response_bytes(mut self, bytes: u64) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// Sets the TLS roots used for `https` URLs.
    #[must_use]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The connect timeout.
    #[must_use]
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// The read timeout.
    #[must_use]
    pub const fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    /// The write timeout.
    #[must_use]
    pub const fn write_timeout(&self) -> Duration {
        self.write_timeout
    }

    /// The timeout of a whole send.
    #[must_use]
    pub const fn total_timeout(&self) -> Duration {
        self.total_timeout
    }

    /// The response body bound in bytes: a longer body is dropped and the response is returned
    /// with an empty body.
    #[must_use]
    pub const fn max_response_bytes(&self) -> u64 {
        self.max_response_bytes
    }
}

impl Default for HttpTransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            read_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(30),
            max_response_bytes: Self::DEFAULT_MAX_RESPONSE_BYTES,
            tls: None,
        }
    }
}

/// A blocking [`Transport`] over [`pawells_core_native::http_client::HttpClient`].
///
/// Each [`send`](Transport::send) makes one attempt on a fresh connection and returns the response
/// whatever its status; a `3xx` is returned, not followed. A body longer than
/// [`HttpTransportConfig::max_response_bytes`] is not read to the end and is returned empty. Failures map to a [`TransportError`]
/// (see `SPEC.md`). `Debug` prints the timeouts and the bound, never a URL, header or
/// body.
///
/// # Examples
///
/// ```no_run
/// use pawells_metrics::{HttpTransport, HttpTransportConfig, Transport, TransportRequest};
///
/// let transport = HttpTransport::new(HttpTransportConfig::default())?;
/// let request = TransportRequest::post("http://127.0.0.1:4318/v1/traces")
///     .with_header("content-type", "application/json")
///     .with_body(b"{}".to_vec());
/// let response = transport.send(&request)?;
/// assert_eq!(response.status(), 200);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct HttpTransport {
    client: HttpClient,
    /// Without a [`TlsConfig`]: `client` with the operating-system roots attached, built on the
    /// first `https` request and shared by every clone of this transport.
    native: Arc<OnceLock<HttpClient>>,
    config: HttpTransportConfig,
}

impl HttpTransport {
    /// Builds a transport from `config`.
    ///
    /// # Errors
    ///
    /// [`TelemetryError::Config`] when a timeout is zero.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    /// use pawells_metrics::{HttpTransport, HttpTransportConfig, TelemetryError};
    ///
    /// assert!(HttpTransport::new(HttpTransportConfig::default()).is_ok());
    /// let zero = HttpTransportConfig::default().with_connect_timeout(Duration::ZERO);
    /// assert_eq!(HttpTransport::new(zero).unwrap_err(), TelemetryError::Config);
    /// ```
    pub fn new(config: HttpTransportConfig) -> Result<Self, TelemetryError> {
        if config.connect_timeout.is_zero()
            || config.read_timeout.is_zero()
            || config.write_timeout.is_zero()
            || config.total_timeout.is_zero()
        {
            return Err(TelemetryError::Config);
        }
        let base = match &config.tls {
            Some(tls) => tls.client.clone(),
            None => HttpClient::new(),
        };
        let limits = Limits::new().with_max_body_bytes(config.max_response_bytes);
        // An oversized body keeps the status: the client cuts it instead of failing.
        let client = base
            .limits(limits)
            .truncate_body(true)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .write_timeout(config.write_timeout)
            .deadline(config.total_timeout);
        Ok(Self {
            client,
            native: Arc::new(OnceLock::new()),
            config,
        })
    }

    /// The client for `url`: `client` for `http` or with a [`TlsConfig`], else the shared
    /// native-roots client, built on first use.
    fn client_for(&self, url: &str) -> Result<&HttpClient, TransportError> {
        if self.config.tls.is_some() || !is_https(url) {
            return Ok(&self.client);
        }
        cached(&self.native, || {
            tls::client_config().map(|config| self.client.clone().tls_config(Arc::new(config)))
        })
        .map_err(|_| TransportError::Tls)
    }

    /// The configuration the transport was built from.
    #[must_use]
    pub fn config(&self) -> &HttpTransportConfig {
        &self.config
    }
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTransport")
            .field("connect_timeout", &self.config.connect_timeout)
            .field("read_timeout", &self.config.read_timeout)
            .field("write_timeout", &self.config.write_timeout)
            .field("total_timeout", &self.config.total_timeout)
            .field("max_response_bytes", &self.config.max_response_bytes)
            .field("tls", &self.config.tls.is_some())
            .finish()
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: &TransportRequest) -> Result<TransportResponse, TransportError> {
        let mut wire = HttpRequest::new(request.method().as_str(), request.url());
        for (name, value) in request.headers() {
            wire = wire.header(name, value);
        }
        wire = wire.body(request.body().to_vec());
        let response = self
            .client_for(request.url())?
            .send(&wire)
            .map_err(map_error)?;
        let mut out = TransportResponse::new(response.status());
        for (name, value) in response.headers().iter() {
            out = out.with_header(name, value);
        }
        // A body cut at `max_response_bytes` is dropped rather than passed on as a prefix that a
        // reader could mistake for the whole body.
        if response.is_truncated() {
            return Ok(out);
        }
        Ok(out.with_body(response.into_body()))
    }
}

/// Whether `url` has the `https` scheme (ASCII case-insensitive, as `pawells-core-native` parses it).
fn is_https(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// The value in `cell`, made by `build` on first use. A failed build is not stored, so the next
/// call builds again; a concurrent first call may build twice but only one value is kept.
fn cached<T, E>(cell: &OnceLock<T>, build: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    let built = build()?;
    Ok(cell.get_or_init(|| built))
}

/// Maps a client error to the value-free transport error.
fn map_error(error: HttpError) -> TransportError {
    match error {
        HttpError::Resolve | HttpError::Connect => TransportError::Connect,
        HttpError::ConnectTimeout
        | HttpError::ReadTimeout
        | HttpError::WriteTimeout
        | HttpError::DeadlineExceeded => TransportError::Timeout,
        HttpError::Tls | HttpError::TlsConfig => TransportError::Tls,
        HttpError::Read | HttpError::Write => TransportError::Io,
        HttpError::LimitExceeded => TransportError::TooLarge,
        HttpError::MalformedResponse | HttpError::Truncated | HttpError::UnexpectedUpgrade => {
            TransportError::Protocol
        }
        // `InvalidUrl`, `UnsupportedScheme`, `TlsUnavailable`, `InvalidRequest`, `InvalidConfig`
        // and any variant added later: the request or configuration is not usable.
        _ => TransportError::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping_table() {
        use HttpError as E;
        use TransportError as T;
        let table = [
            (E::InvalidUrl, T::Invalid),
            (E::UnsupportedScheme, T::Invalid),
            (E::TlsUnavailable, T::Invalid),
            (E::InvalidRequest, T::Invalid),
            (E::InvalidConfig, T::Invalid),
            (E::Resolve, T::Connect),
            (E::Connect, T::Connect),
            (E::ConnectTimeout, T::Timeout),
            (E::Tls, T::Tls),
            (E::TlsConfig, T::Tls),
            (E::DeadlineExceeded, T::Timeout),
            (E::Write, T::Io),
            (E::WriteTimeout, T::Timeout),
            (E::Read, T::Io),
            (E::ReadTimeout, T::Timeout),
            (E::LimitExceeded, T::TooLarge),
            (E::MalformedResponse, T::Protocol),
            (E::Truncated, T::Protocol),
            (E::UnexpectedUpgrade, T::Protocol),
        ];
        for (from, to) in table {
            assert_eq!(map_error(from), to, "{from:?}");
        }
        assert_eq!(table.len(), 19);
    }

    #[test]
    fn https_is_detected_by_scheme_only() {
        assert!(is_https("https://collector.example/v1/traces"));
        assert!(is_https("HTTPS://collector.example"));
        assert!(!is_https("http://127.0.0.1:4318/v1/traces"));
        assert!(!is_https("https:/x"));
        assert!(!is_https(""));
        assert!(!is_https("ftp://h"));
    }

    #[test]
    fn cached_builds_once_and_does_not_store_a_failure() {
        let cell = OnceLock::new();
        let mut builds = 0;
        let failed = cached(&cell, || {
            builds += 1;
            Err::<u32, ()>(())
        });
        assert_eq!(failed, Err(()));
        assert!(cell.get().is_none());
        for _ in 0..3 {
            let value = cached(&cell, || {
                builds += 1;
                Ok::<u32, ()>(7)
            });
            assert_eq!(value, Ok(&7));
        }
        assert_eq!(builds, 2);
    }

    #[test]
    fn clones_share_the_native_roots_client() {
        let transport = HttpTransport::new(HttpTransportConfig::default()).unwrap();
        let clone = transport.clone();
        assert!(Arc::ptr_eq(&transport.native, &clone.native));
        // Seed the shared cell as a first `https` send would, without loading OS roots.
        let first = cached(&transport.native, || Ok::<_, ()>(HttpClient::new())).unwrap();
        let mut rebuilt = false;
        let second = cached(&clone.native, || {
            rebuilt = true;
            Ok::<_, ()>(HttpClient::new())
        })
        .unwrap();
        assert!(!rebuilt);
        assert!(std::ptr::eq(first, second));
        // `https` through the clone uses the shared client; `http` uses the plain one.
        let https = clone.client_for("https://collector.example").unwrap();
        assert!(std::ptr::eq(https, second));
        let http = clone.client_for("http://127.0.0.1:4318").unwrap();
        assert!(std::ptr::eq(http, &clone.client));
    }

    #[test]
    fn plain_http_never_loads_the_native_roots() {
        let transport = HttpTransport::new(HttpTransportConfig::default()).unwrap();
        assert!(transport.client_for("http://127.0.0.1:4318").is_ok());
        assert!(transport.native.get().is_none());
    }
}
