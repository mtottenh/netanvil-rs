//! What the netanvil-rs leader and agents have to agree on.
//!
//! The messages between a leader and its agents ([`cluster`]), the JSON bodies
//! of the HTTP APIs ([`messages`]), and the rustls setup
//! for mutual TLS between nodes. The test configuration itself travels as
//! [`netanvil_types::TestConfig`]. This crate deliberately depends on nothing
//! that can execute a test, so a leader stays free of protocol executors and
//! plugin runtimes.

use std::time::Duration;

/// How long an agent lets a test take to start before it gives up on it.
pub const AGENT_START_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the leader waits for its agents to get ready. Longer than
/// [`AGENT_START_TIMEOUT`], so that an agent gives up first and can say why.
pub const LEADER_START_TIMEOUT: Duration = Duration::from_secs(40);

pub mod cluster;
pub mod messages;
pub mod tls;

pub use messages::{
    HoldResponse, MetricsView, PushSignalRequest, ReleaseResponse, TestStatus,
    UpdateControllerRequest, UpdateMetadataRequest, UpdateRateRequest, UpdateTargetsRequest,
};
pub use tls::{build_client_config, build_server_config};
