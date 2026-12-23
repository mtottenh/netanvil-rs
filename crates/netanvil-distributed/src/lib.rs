//! Distributed load testing coordination for netanvil-rs.
//!
//! [`DistributedCoordinator`] runs one test on several agents, which it reaches
//! through a [`NodeClient`]. [`TestQueue`] runs submitted tests one after another
//! and stores their results.

pub mod allocation;
pub mod client;
pub mod coordinator;
pub mod leader_api;
pub mod leader_server;
pub mod node_window;
pub mod result_store;
pub mod secrets;
pub mod signal;
pub mod test_queue;
pub mod test_spec;

pub use client::{HttpNodeClient, NodeClient, NodeError};
pub use coordinator::{
    AgentStatus, DistributedCoordinator, DistributedProgressUpdate, DistributedTestResult,
    LeaderCommand, NodeOutcome, NodeProgress, NodeStatus,
};
pub use leader_api::LeaderApiState;
pub use leader_server::{LeaderMetricsState, LeaderServer};
pub use result_store::ResultStore;
pub use secrets::check_secrets;
pub use signal::HttpSignalPoller;
pub use test_queue::{EnqueueError, QueueConfig, TestQueue};
pub use test_spec::{TestId, TestInfo, TestSpec, TestStatus};
