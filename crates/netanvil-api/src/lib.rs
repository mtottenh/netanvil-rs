//! HTTP control API for netanvil-rs load testing.
//!
//! Provides axum-based HTTP servers for mid-test control (rate changes,
//! target updates, stop) and live metrics queries.
//!
//! The agent (`netanvil-agent`) serves the same endpoints around the
//! lifecycle of remotely started tests and reuses this crate's state.

pub mod handlers;
pub mod server;
pub mod state;

pub use netanvil_proto::MetricsView;
pub use server::{route_list, ControlServer};
pub use state::SharedState;
