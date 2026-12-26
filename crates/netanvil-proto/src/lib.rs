//! What the netanvil-rs leader and agents have to agree on.
//!
//! The messages between a leader and its agents ([`cluster`]), and the JSON bodies
//! of the HTTP APIs ([`messages`]). Also the form in which programs get what was
//! measured: at the end ([`result`]), and meanwhile as JSON ([`live`]) and for
//! Prometheus ([`prometheus`]). The test configuration itself travels as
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
pub mod history;
pub mod live;
pub mod log;
pub mod messages;
pub mod possible;
pub mod prometheus;
pub mod result;
pub mod watch;

pub use live::LiveView;
pub use messages::{
    HoldResponse, PushSignalRequest, ReleaseResponse, TestStatus, UpdateControllerRequest,
    UpdateMetadataRequest, UpdateRateRequest, UpdateTargetsRequest,
};
pub use possible::Possible;
pub use result::ResultDocument;
