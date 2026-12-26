//! Distributed load testing coordination for netanvil-rs.
//!
//! [`DistributedCoordinator`] runs one test on several agents, which it reaches
//! through a [`NodeClient`]. [`TestQueue`] runs submitted tests one after another
//! and stores their results.

pub mod agents;
pub mod allocation;
pub mod client;
pub mod coordinator;
pub mod leader_api;
pub mod leader_client;
pub mod leader_server;
pub mod live;
pub mod node_window;
mod pace;
pub mod result_store;
pub mod signal;
pub mod test_info;
pub mod test_queue;

pub use agents::{AgentStatus, Memory, NoMemory, PastUse, LOOK_AGAIN};
pub use client::{AgentCertificate, HttpNodeClient, NodeClient, NodeError};
pub use coordinator::{
    DistributedCoordinator, DistributedProgressUpdate, DistributedTestResult, LeaderCommand,
    NodeOutcome, NodeProgress, NodeStatus,
};
pub use leader_api::LeaderApiState;
pub use leader_client::{LeaderClient, LeaderError};
pub use leader_server::{LeaderMetricsState, LeaderServer};
pub use live::{Answer, Live, News, Question};
pub use result_store::ResultStore;
pub use signal::HttpSignalPoller;
pub use test_info::{TestId, TestInfo, TestStatus};
pub use test_queue::{CancelResult, EnqueueError, NotSent, QueueConfig, TestQueue};
