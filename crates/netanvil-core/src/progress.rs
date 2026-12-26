//! Live progress of a test.

use std::time::Duration;

use netanvil_metrics::LatencyBuckets;
use netanvil_types::{
    ControllerMetric, Counts, FirstErrors, MetricsSummary, PacketCounterDeltas, SaturationInfo,
};

/// Snapshot of live progress during a test, emitted each tick.
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub elapsed: Duration,
    /// The part of `elapsed` that `counts` is about: without the warmup.
    pub measured: Duration,
    pub remaining: Duration,
    pub current_rps: f64,
    pub target_rps: f64,
    /// Totals since the end of the warmup.
    pub counts: Counts,
    pub window: MetricsSummary,
    /// Latencies since the end of the warmup.
    pub latencies: LatencyBuckets,
    /// Why requests have failed since the end of the warmup, and when that began
    /// in seconds since the start.
    pub first_errors: FirstErrors<f64>,
    /// Requests that the timer thread dropped since the end of the warmup,
    /// unlike `saturation`, which is about this tick.
    pub backpressure_drops: u64,
    /// Client/server saturation assessment for this tick.
    pub saturation: SaturationInfo,
    /// Protocol-level packet counters (cumulative).
    pub packets: PacketCounterDeltas,
    /// Metrics of the rate controller, with the names that Prometheus knows them by.
    pub controller_state: Vec<ControllerMetric>,
}

impl ProgressUpdate {
    /// Since the end of the warmup, in Mbit/s: sent and received.
    pub fn throughput_mbps(&self) -> (f64, f64) {
        let secs = self.measured.as_secs_f64().max(0.001);
        let mbps = |bytes: u64| bytes as f64 * 8.0 / secs / 1e6;
        (
            mbps(self.counts.bytes_sent),
            mbps(self.counts.bytes_received),
        )
    }
}
