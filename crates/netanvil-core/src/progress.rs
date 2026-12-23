//! Live progress of a test.

use std::time::Duration;

use netanvil_metrics::AggregateMetrics;
use netanvil_types::{Counts, MetricsSummary, SaturationInfo};

/// Snapshot of live progress during a test, emitted each tick.
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub elapsed: Duration,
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
    /// Client/server saturation assessment for this tick.
    pub saturation: SaturationInfo,
    /// Protocol-level packet counters (cumulative): (sent, received, lost).
    pub packets_sent: u64,
    pub packets_received: u64,
    pub packets_lost: u64,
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

pub(crate) fn latency_buckets(total: &AggregateMetrics) -> Vec<(f64, u64)> {
    let latencies = total.histogram();
    let mut buckets = Vec::with_capacity(BUCKET_BOUNDS_NS.len() + 1);
    for &bound in BUCKET_BOUNDS_NS {
        buckets.push((bound as f64, latencies.count_between(0, bound)));
    }
    buckets.push((f64::INFINITY, latencies.len()));
    buckets
}

/// Accurate to the resolution of the histogram, 0.1%.
pub(crate) fn latency_sum_ns(total: &AggregateMetrics) -> f64 {
    total.histogram().mean() * total.histogram().len() as f64
}
