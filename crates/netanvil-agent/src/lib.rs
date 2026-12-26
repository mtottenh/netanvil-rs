//! Agent: a long-lived HTTP server that runs load tests on request.
//!
//! The leader sends a complete `TestConfig`; [`netanvil_runner`] turns it into
//! a test exactly as the CLI does. This crate owns the lifecycle of the test
//! and the authentication of clients, nothing protocol-specific.

mod capacity;
mod cluster;
mod details;
mod lifecycle;
mod progress;
pub mod server;

pub use capacity::{MAX_PLUGIN_CALL_TIMEOUT, MAX_PLUGIN_LOAD_TIMEOUT};
pub use server::{route_list, AgentServer};
