//! Helpers for driving an I/O worker without the engine.

use std::time::Duration;

use netanvil_core::io_worker::IoWorkerConfig;
use netanvil_types::{MetricsSnapshot, ScheduledRequest};

/// Config for a worker that is controlled only through its fire channel:
/// dropping the sender stops it.
pub fn worker_config(
    fire_rx: flume::Receiver<ScheduledRequest>,
    metrics_tx: flume::Sender<MetricsSnapshot>,
    core_id: usize,
    metrics_interval: Duration,
) -> IoWorkerConfig {
    IoWorkerConfig {
        fire_rx,
        control_rx: flume::unbounded().1,
        metrics_tx,
        recycle_rx: flume::unbounded().1,
        core_id,
        metrics_interval,
        drain_timeout: Duration::from_secs(5),
    }
}
