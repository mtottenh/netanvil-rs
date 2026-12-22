//! What the netanvil-rs leader and agents have to agree on.
//!
//! The JSON bodies of the control and agent HTTP APIs, and the rustls setup
//! for mutual TLS between nodes. The test configuration itself travels as
//! [`netanvil_types::TestConfig`]. This crate deliberately depends on nothing
//! that can execute a test, so a leader stays free of protocol executors and
//! plugin runtimes.

pub mod messages;
pub mod tls;

pub use messages::{
    AgentMetrics, ApiResponse, MetricsView, PushSignalRequest, TestStatus, UpdateMetadataRequest,
    UpdateRateRequest, UpdateTargetsRequest,
};
pub use tls::{build_client_config, build_server_config};
