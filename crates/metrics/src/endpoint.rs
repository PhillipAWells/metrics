//! OTLP endpoint policy (feature `otlp`).
//!
//! [`Endpoint::parse`] validates a base endpoint through `pawells_core::uri::secure_http_uri`
//! and the rules in `SPEC.md`; [`Endpoint::signal_url`] builds the per-signal URL.
//! A name is never resolved, and no error or `Debug` output carries any part of the input.

use std::fmt;

use pawells_core::uri::{HostClass, HttpOptions, classify_host, secure_http_uri};

use crate::diagnostics::Signal;
use crate::error::TelemetryError;

/// The request header that carries the tenant id (`Tempo.TenantId`) to a multi-tenant backend.
pub const TENANT_HEADER: &str = "X-Scope-OrgID";

/// The address of the documented local Tempo dev stack: `http://localhost:4318`.
///
/// It is plain `http`, so [`Endpoint::tempo_default`] accepts it only with
/// [`EndpointOptions::allow_insecure_dev`].
const TEMPO_DEFAULT_URL: &str = "http://localhost:4318";

/// Opt-in relaxations of the endpoint policy. Both default to `false`.
///
/// The type is `#[non_exhaustive]`: build it with [`EndpointOptions::default`] and the `with_*`
/// builders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct EndpointOptions {
    /// Accept `http` instead of requiring `https`, and accept loopback hosts (`localhost`, a name
    /// under it, `127.0.0.0/8`, `::1`). For a local development stack only.
    ///
    /// Plain `http` is accepted only to a loopback host, or to a host in another private or
    /// reserved range when [`allow_private_hosts`](Self::allow_private_hosts) is also set. A DNS
    /// name (other than the `localhost` names) or a public address over `http` is always
    /// refused, so credentials and tenant headers never travel in cleartext to a remote host.
    /// `https` endpoints are not affected by this restriction.
    pub allow_insecure_dev: bool,
    /// Accept hosts that are address literals in a private, loopback, link-local, unique-local,
    /// unspecified or reserved range. With `http` this still needs
    /// [`allow_insecure_dev`](Self::allow_insecure_dev).
    ///
    /// When `false` only the host text is checked: IP literals and the `localhost` names are
    /// refused, but a DNS name is never resolved, so a name that points at a private address
    /// passes. This is not an SSRF control; a deployment that needs one resolves and checks the
    /// address itself (resolving here would break wasm32 builds and determinism).
    pub allow_private_hosts: bool,
}

impl EndpointOptions {
    /// Sets [`allow_insecure_dev`](Self::allow_insecure_dev).
    #[must_use]
    pub const fn with_allow_insecure_dev(mut self, allow: bool) -> Self {
        self.allow_insecure_dev = allow;
        self
    }

    /// Sets [`allow_private_hosts`](Self::allow_private_hosts).
    #[must_use]
    pub const fn with_allow_private_hosts(mut self, allow: bool) -> Self {
        self.allow_private_hosts = allow;
        self
    }
}

/// A validated OTLP/HTTP endpoint.
///
/// A base endpoint (from [`Endpoint::parse`]) gets the signal path appended by
/// [`Endpoint::signal_url`]; a per-signal override (from [`Endpoint::parse_override`]) is
/// used as given. `Debug` prints no part of the URL.
///
/// ```
/// use pawells_metrics::{Endpoint, EndpointOptions, Signal};
///
/// let endpoint = Endpoint::parse("https://otel.example.com/", &EndpointOptions::default())?;
/// assert_eq!(
///     endpoint.signal_url(Signal::Traces),
///     "https://otel.example.com/v1/traces"
/// );
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    /// The normalised URL. A base has no trailing `/`; an override is kept as parsed.
    url: String,
    is_override: bool,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("is_override", &self.is_override)
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    /// Validates a base endpoint.
    ///
    /// The scheme must be `https`, or `http` with
    /// [`allow_insecure_dev`](EndpointOptions::allow_insecure_dev). User info, a query and a
    /// fragment are rejected. A host that is an address literal in a non-public range, or a
    /// loopback name, is rejected unless the options allow it (see [`EndpointOptions`]). DNS
    /// names are not resolved. Trailing slashes are dropped; any other path is kept as a prefix.
    ///
    /// ```
    /// use pawells_metrics::{Endpoint, EndpointOptions};
    ///
    /// let options = EndpointOptions::default();
    /// assert!(Endpoint::parse("https://otel.example.com:4318", &options).is_ok());
    /// assert!(Endpoint::parse("http://otel.example.com", &options).is_err());
    /// assert!(Endpoint::parse("https://user:pw@otel.example.com", &options).is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// [`TelemetryError::InvalidEndpoint`], which carries no part of the input.
    pub fn parse(input: &str, options: &EndpointOptions) -> Result<Self, TelemetryError> {
        let url = validate(input, options, false)?;
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            is_override: false,
        })
    }

    /// Validates a per-signal override, which [`Endpoint::signal_url`] returns as given for every
    /// signal.
    ///
    /// The rules are those of [`Endpoint::parse`], except that a path is kept whole and a query
    /// is accepted. User info and a fragment are still rejected.
    ///
    /// ```
    /// use pawells_metrics::{Endpoint, EndpointOptions, Signal};
    ///
    /// let endpoint =
    ///     Endpoint::parse_override("https://otel.example.com/custom", &EndpointOptions::default())?;
    /// assert_eq!(endpoint.signal_url(Signal::Metrics), "https://otel.example.com/custom");
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`TelemetryError::InvalidEndpoint`], which carries no part of the input.
    pub fn parse_override(input: &str, options: &EndpointOptions) -> Result<Self, TelemetryError> {
        let url = validate(input, options, true)?;
        Ok(Self {
            url,
            is_override: true,
        })
    }

    /// The development preset: `http://localhost:4318`, the documented address of the local
    /// Tempo stack.
    ///
    /// It is validated like any other base, so it needs
    /// [`allow_insecure_dev`](EndpointOptions::allow_insecure_dev).
    ///
    /// ```
    /// use pawells_metrics::{Endpoint, EndpointOptions};
    ///
    /// assert!(Endpoint::tempo_default(&EndpointOptions::default()).is_err());
    /// let dev = EndpointOptions::default().with_allow_insecure_dev(true);
    /// assert!(Endpoint::tempo_default(&dev).is_ok());
    /// ```
    ///
    /// # Errors
    ///
    /// [`TelemetryError::InvalidEndpoint`] when `options` does not allow plain `http`.
    pub fn tempo_default(options: &EndpointOptions) -> Result<Self, TelemetryError> {
        Self::parse(TEMPO_DEFAULT_URL, options)
    }

    /// Whether this endpoint came from [`Endpoint::parse_override`].
    #[must_use]
    pub const fn is_override(&self) -> bool {
        self.is_override
    }

    /// The URL to send `signal` to: the base joined with `/v1/traces`, `/v1/metrics`
    /// (never a double slash), or the override as given.
    #[must_use]
    pub fn signal_url(&self, signal: Signal) -> String {
        if self.is_override {
            return self.url.clone();
        }
        let path = match signal {
            Signal::Metrics => "/v1/metrics",
            Signal::Traces => "/v1/traces",
        };
        format!("{}{path}", self.url)
    }
}

/// Runs the whole policy and returns the normalised URL text.
fn validate(
    input: &str,
    options: &EndpointOptions,
    allow_query: bool,
) -> Result<String, TelemetryError> {
    // The URL parser reads `https:///x` as host `x`; an empty authority is rejected here.
    if input
        .trim()
        .split_once("://")
        .is_none_or(|(_, rest)| rest.starts_with('/'))
    {
        return Err(TelemetryError::InvalidEndpoint);
    }
    let http = HttpOptions::default().with_allow_insecure_http(options.allow_insecure_dev);
    let url = secure_http_uri(input, &http).map_err(|_| TelemetryError::InvalidEndpoint)?;
    let plaintext = url.scheme() != "https";
    // Plain `http` never goes to a DNS name or a public address, whatever the options: the
    // exporters send credentials and tenant headers, which must not cross a network in clear.
    let host_ok = url.host().is_some_and(|host| match classify_host(&host) {
        None => !plaintext,
        Some(HostClass::Loopback) => options.allow_insecure_dev || options.allow_private_hosts,
        Some(_) => options.allow_private_hosts,
    });
    let rejected = (plaintext && !options.allow_insecure_dev)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || (!allow_query && url.query().is_some())
        || !host_ok;
    if rejected {
        return Err(TelemetryError::InvalidEndpoint);
    }
    Ok(url.as_str().to_owned())
}
