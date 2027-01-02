//! Wire-format encoders.

#[cfg(feature = "otlp")]
pub(crate) mod otlp;
#[cfg(feature = "prometheus")]
pub mod prometheus;
#[cfg(feature = "prometheus")]
mod scrape;

#[cfg(feature = "otlp")]
pub use otlp::*;
