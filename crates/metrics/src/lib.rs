//! Metrics and traces aggregated in process, sent as OTLP/HTTP JSON or rendered as Prometheus
//! text.
//!
//! Build a [`Telemetry`] with a clock and at least one exporter (or the metrics pull reader),
//! take a [`Meter`] or a [`Tracer`] from it, and call [`Telemetry::shutdown`] before the process
//! ends. Record calls never block, panic or return errors.
//!
//! No feature is on by default: `redaction`, `prometheus`, `otlp`, `http` (native only) and
//! `testing`. The contract is in `SPEC.md`.
//!
//! ```
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use pawells_core::clock::ManualClock;
//! use pawells_metrics::{Attributes, NullExporter, Resource, Telemetry};
//!
//! let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
//!     .clock(Arc::new(ManualClock::new(0)))
//!     .exporter(Arc::new(NullExporter))
//!     .build()?;
//! let jobs = telemetry.meter("my.crate").counter::<u64>("jobs.done").build()?;
//! jobs.add(1, &Attributes::new());
//! let _report = telemetry.shutdown(Duration::from_secs(1));
//! # Ok::<(), pawells_metrics::TelemetryError>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(
    not(test),
    deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)
)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

mod attributes;
mod context;
mod diagnostics;
#[cfg(any(feature = "prometheus", feature = "otlp"))]
mod encode;
#[cfg(feature = "otlp")]
mod endpoint;
mod error;
mod export;
#[cfg(feature = "http")]
mod http;
mod ids;
mod lifecycle;
mod metrics;
mod propagation;
mod resource;
mod sampling;
mod telemetry;
mod trace;

#[cfg(feature = "redaction")]
pub mod redaction;
#[cfg(feature = "testing")]
pub mod testing;

pub use attributes::*;
pub use context::*;
pub use diagnostics::*;
#[cfg(feature = "prometheus")]
pub use encode::prometheus;
#[cfg(feature = "otlp")]
pub use encode::{
    MetricsPartialSuccess, OtlpOptions, PartialSuccess, encode_metrics, encode_traces,
    parse_export_response, parse_metrics_export_response,
};
#[cfg(feature = "otlp")]
pub use endpoint::*;
pub use error::*;
pub use export::*;
#[cfg(feature = "http")]
pub use http::*;
pub use ids::*;
pub use lifecycle::*;
pub use metrics::*;
pub use propagation::*;
pub use resource::*;
pub use sampling::*;
pub use telemetry::*;
pub use trace::*;
