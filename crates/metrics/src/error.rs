//! Error type for fallible construction (`TelemetryError`).

/// Why building a telemetry object failed.
///
/// Every variant is a unit variant: no message carries a name, label value, attribute value,
/// endpoint or other caller text, so a rendered error can never leak a secret. Callers that need
/// the offending input already hold it.
///
/// # Examples
///
/// ```
/// use pawells_metrics::{Key, TelemetryError};
///
/// let err = Key::new("").unwrap_err();
/// assert_eq!(err, TelemetryError::InvalidLabel);
/// assert_eq!(err.to_string(), "invalid label or attribute key");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TelemetryError {
    /// An instrument, resource or service name is empty, too long or has forbidden characters.
    #[error("invalid name")]
    InvalidName,
    /// A label or attribute key is empty, too long or contains control characters.
    #[error("invalid label or attribute key")]
    InvalidLabel,
    /// Histogram bucket bounds are empty, unsorted, duplicated or not finite.
    #[error("invalid histogram buckets")]
    InvalidBuckets,
    /// A name was registered again with a different descriptor.
    #[error("conflicting instrument descriptor")]
    ConflictingDescriptor,
    /// A configured limit was exceeded.
    #[error("limit exceeded")]
    LimitExceeded,
    /// A telemetry builder has no clock.
    #[error("telemetry has no clock")]
    MissingClock,
    /// A telemetry builder has no exporter of any signal and no pull reader.
    #[error("telemetry has no exporter and no pull reader")]
    NoExporter,
    /// A span exporter was added without an id generator.
    #[error("span exporter without an id generator")]
    MissingIdGenerator,
    /// A sampler, span limits or remote-sampling trust was set without a span exporter.
    #[error("span options set without a span exporter")]
    SpanOptionsWithoutExporter,
    /// An exporter endpoint is malformed or not allowed.
    #[error("invalid endpoint")]
    InvalidEndpoint,
    /// A configuration value is invalid.
    #[error("invalid configuration")]
    Config,
    /// A global telemetry handle is already installed.
    #[error("telemetry is already installed")]
    AlreadyInstalled,
}
