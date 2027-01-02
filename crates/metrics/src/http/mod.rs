//! Native HTTP transport and sender threads (feature `http`).

mod lane;
mod reader;
mod transport;
mod worker;

pub use transport::*;

pub(crate) use lane::SenderLane;
pub(crate) use reader::MetricReader;
pub(crate) use worker::CondvarParker;
#[cfg(feature = "testing")]
pub(crate) use worker::live;
