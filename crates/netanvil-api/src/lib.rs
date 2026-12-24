//! HTTP control API for netanvil-rs load testing.
//!
//! [`control`] has what a running test answers to: changes of the rate, targets
//! and headers, signals, stop, and live metrics. A test on the command line
//! serves it with [`ControlServer`], an agent (`netanvil-agent`) for whatever
//! test it runs, next to routes of its own.

pub mod control;
mod prometheus;
pub mod server;
pub mod state;

pub use netanvil_proto::MetricsView;
pub use server::{route_list, ControlServer, TestSide};
pub use state::SharedState;
