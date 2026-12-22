//! Messages exchanged between the control API, the coordinator, the timer
//! thread and the I/O workers.

use netanvil_types::target::Targets;
use netanvil_types::{ControllerView, HoldCommand};

/// Commands sent from the control API to the coordinator via channel.
#[derive(Debug, Clone)]
pub enum WorkerCommand {
    /// Update this worker's target request rate.
    UpdateRate(f64),
    /// Replace the target URL list mid-test.
    UpdateTargets(Targets),
    /// Replace the header list mid-test.
    UpdateMetadata(Vec<(String, String)>),
    /// Gracefully stop the worker.
    Stop,
    /// Hold or release the rate (coordinator-level override).
    Hold(HoldCommand),
    /// Update controller parameters. Response sent on the oneshot.
    ControllerUpdate {
        action: String,
        params: serde_json::Value,
        response_tx: flume::Sender<Result<serde_json::Value, String>>,
    },
    /// Request controller introspection info. Response sent on the oneshot.
    ControllerInfo {
        response_tx: flume::Sender<ControllerView>,
    },
}

/// Commands sent from coordinator to the timer thread.
///
/// The timer thread acts as a command multiplexer: rate commands are
/// processed locally (distributed to per-worker schedulers), while
/// target/header/stop commands are forwarded to I/O workers via fire channels.
#[derive(Debug, Clone)]
pub enum TimerCommand {
    /// Update the aggregate target rate. Timer thread distributes to its schedulers.
    UpdateRate(f64),
    /// Forward target URL updates to I/O workers.
    UpdateTargets(Targets),
    /// Forward header updates to I/O workers.
    UpdateMetadata(Vec<(String, String)>),
    /// Gracefully stop all I/O workers and the timer thread.
    Stop,
}

/// Messages sent from the timer thread to I/O workers via bounded fire channels.
///
/// The `Fire` variant is the hot-path message (one per request). Other variants
/// are control messages forwarded from the coordinator through the timer thread.
#[derive(Debug, Clone)]
pub enum ScheduledRequest {
    /// Fire a request at the given intended send time.
    Fire {
        intended_time: std::time::Instant,
        sent_time: std::time::Instant,
    },
    /// Replace the target URL list.
    UpdateTargets(Targets),
    /// Replace the header list.
    UpdateMetadata(Vec<(String, String)>),
    /// Gracefully stop this worker.
    Stop,
}
