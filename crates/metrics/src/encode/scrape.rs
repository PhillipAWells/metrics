//! Pull-side `scrape` entry point: encoding of a `Telemetry` collection as text 0.0.4.

use std::fmt;

use super::prometheus::{TEXT_CONTENT_TYPE, TextOptions, encode_text};
use crate::Telemetry;

/// Options of [`scrape_with`].
///
/// # Examples
///
/// ```
/// use pawells_metrics::prometheus::ScrapeOptions;
///
/// assert!(!ScrapeOptions::new().includes_target_info());
/// assert!(ScrapeOptions::new().target_info(true).includes_target_info());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ScrapeOptions {
    text: TextOptions,
}

impl ScrapeOptions {
    /// Default options: no `target_info` series.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the body carries the `target_info` series built from the resource.
    #[must_use]
    pub fn target_info(mut self, enabled: bool) -> Self {
        self.text = self.text.target_info(enabled);
        self
    }

    /// True iff the body carries the `target_info` series.
    #[must_use]
    pub fn includes_target_info(&self) -> bool {
        self.text.includes_target_info()
    }
}

/// The response of a scrape: the `Content-Type` header value and the body.
///
/// `Debug` prints the content type and the body length, never the body.
///
/// # Examples
///
/// ```
/// use pawells_metrics::prometheus::{Scrape, TEXT_CONTENT_TYPE};
///
/// fn serve(scrape: Scrape) -> (&'static str, String) {
///     (scrape.content_type(), scrape.into_body())
/// }
/// # let _ = (serve, TEXT_CONTENT_TYPE);
/// ```
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Scrape {
    content_type: &'static str,
    body: String,
}

impl Scrape {
    /// The `Content-Type` header value: [`TEXT_CONTENT_TYPE`].
    #[must_use]
    pub fn content_type(&self) -> &'static str {
        self.content_type
    }

    /// The exposition body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Consumes the response and returns the body.
    #[must_use]
    pub fn into_body(self) -> String {
        self.body
    }
}

impl fmt::Debug for Scrape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scrape")
            .field("content_type", &self.content_type)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Collects the telemetry and encodes it for a scrape, with default [`ScrapeOptions`].
///
/// See [`scrape_with`].
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
///
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::prometheus::{TEXT_CONTENT_TYPE, scrape};
/// use pawells_metrics::{Resource, Telemetry};
///
/// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
///     .clock(Arc::new(ManualClock::new(0)))
///     .metrics_pull(true)
///     .build()?;
/// assert_eq!(scrape(&telemetry, None).content_type(), TEXT_CONTENT_TYPE);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[must_use]
pub fn scrape(telemetry: &Telemetry, accept: Option<&str>) -> Scrape {
    scrape_with(telemetry, accept, &ScrapeOptions::new())
}

/// Collects the telemetry and encodes it as Prometheus text 0.0.4.
///
/// The function is pure over [`Telemetry::collect`]: it does no I/O, never fails and never panics,
/// and two calls without recording in between return equal responses.
///
/// `_accept` is the request's `Accept` header value. Text 0.0.4 is the only format, so it does not
/// change the response; a server passes it through.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
///
/// use pawells_core::clock::ManualClock;
/// use pawells_metrics::prometheus::{ScrapeOptions, TEXT_CONTENT_TYPE, scrape_with};
/// use pawells_metrics::{Resource, Telemetry};
///
/// let telemetry = Telemetry::builder(Resource::builder("svc").build()?)
///     .clock(Arc::new(ManualClock::new(0)))
///     .metrics_pull(true)
///     .build()?;
/// let options = ScrapeOptions::new().target_info(true);
/// let response = scrape_with(&telemetry, Some("text/plain"), &options);
/// assert_eq!(response.content_type(), TEXT_CONTENT_TYPE);
/// assert!(response.body().contains("target_info"));
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[must_use]
pub fn scrape_with(
    telemetry: &Telemetry,
    _accept: Option<&str>,
    options: &ScrapeOptions,
) -> Scrape {
    Scrape {
        content_type: TEXT_CONTENT_TYPE,
        body: encode_text(&telemetry.collect(), &options.text),
    }
}
