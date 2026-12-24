//! Live progress of a test.

use std::time::Duration;

use hdrhistogram::Histogram;
use netanvil_types::{Counts, MetricsSummary, PacketCounterDeltas, SaturationInfo};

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
    /// Latencies since the end of the warmup, suitable for Prometheus. Each
    /// entry is (upper bound in nanoseconds, cumulative count).
    pub latency_buckets: Vec<(f64, u64)>,
    /// Sum of the same latencies in nanoseconds.
    pub latency_sum_ns: f64,
    /// Requests that the timer thread dropped since the end of the warmup,
    /// unlike `saturation`, which is about this tick.
    pub backpressure_drops: u64,
    /// Client/server saturation assessment for this tick.
    pub saturation: SaturationInfo,
    /// Protocol-level packet counters (cumulative).
    pub packets: PacketCounterDeltas,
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

/// Standard Prometheus latency bucket boundaries in nanoseconds.
const BUCKET_BOUNDS_NS: &[u64] = &[
    1_000_000,      // 1ms
    5_000_000,      // 5ms
    10_000_000,     // 10ms
    25_000_000,     // 25ms
    50_000_000,     // 50ms
    100_000_000,    // 100ms
    250_000_000,    // 250ms
    500_000_000,    // 500ms
    1_000_000_000,  // 1s
    2_500_000_000,  // 2.5s
    5_000_000_000,  // 5s
    10_000_000_000, // 10s
];

/// See [`ProgressUpdate::latency_buckets`].
pub fn latency_buckets(latencies: &Histogram<u64>) -> Vec<(f64, u64)> {
    let mut buckets = Vec::with_capacity(BUCKET_BOUNDS_NS.len() + 1);
    for &bound in BUCKET_BOUNDS_NS {
        buckets.push((bound as f64, latencies.count_between(0, bound)));
    }
    buckets.push((f64::INFINITY, latencies.len()));
    buckets
}

/// Accurate to the resolution of the histogram, 0.1%.
pub fn latency_sum_ns(latencies: &Histogram<u64>) -> f64 {
    latencies.mean() * latencies.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latency_sum_adds_up_all_latencies() {
        let mut latencies = Histogram::new(3).unwrap();
        latencies.record_n(1_000_000, 9).unwrap();
        latencies.record_n(1_000_000_000, 1).unwrap();
        let sum = latency_sum_ns(&latencies);
        assert!((sum / 1.009e9 - 1.0).abs() < 0.001, "{sum}");
    }
}
