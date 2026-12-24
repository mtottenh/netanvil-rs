use std::collections::HashMap;
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use netanvil_types::counts::merge_header_counts;
use netanvil_types::{
    ConnectionWaits, Counts, HeaderCounts, MetricsSnapshot, MetricsSummary, PacketCounterDeltas,
    SignalValues,
};

use crate::histogram::{merge_saturating, new_size_histogram, LatencyHistograms};
use crate::summary::{aggregate_signals, summarize};

/// Aggregated metrics from multiple sources (cores or nodes).
///
/// Merge is associative and commutative for counters. The histogram
/// merge is also commutative. This property is what makes the coordinator
/// pattern work at both local and distributed levels.
pub struct AggregateMetrics {
    histograms: LatencyHistograms,
    latency_overflow_count: u64,
    size_histogram: Histogram<u64>,
    counts: Counts,
    window_start: Option<Instant>,
    window_end: Option<Instant>,
    source_count: usize,
    // Decomposed scheduling delay aggregates (composable: sum/max)
    handout_lead_sum_ns: u64,
    spin_ns: u64,
    worker_ns: u64,
    timer_delay_sum_ns: u64,
    timer_delay_max_ns: u64,
    worker_delay_sum_ns: u64,
    worker_delay_max_ns: u64,
    task_delay_sum_ns: u64,
    task_delay_max_ns: u64,
    total_delay_sum_ns: u64,
    total_delay_max_ns: u64,
    total_delay_count_over_1ms: u64,
    connection_waits: ConnectionWaits,
    last_start: Option<Instant>,
    header_counts: HeaderCounts,
    response_signals: HashMap<String, SignalValues<Instant>>,
    // Signal aggregation configs (set once, used in to_summary)
    signal_configs: Vec<netanvil_types::config::ResponseSignalConfig>,
    // CPU affinity tracking (composable: sum)
    cpu_affinity_hits: u64,
    cpu_affinity_misses: u64,
    cpu_affinity_unknown: u64,
    // TCP health tracking (composable: sum/max)
    tcp_rtt_sum_us: u64,
    tcp_rtt_count: u64,
    tcp_rtt_max_us: u64,
    tcp_segments_sent: u64,
    tcp_retransmits: u64,
    // Protocol-level packet tracking (composable: sum)
    packets: PacketCounterDeltas,
    // Requests without an outcome (composable: sum)
    abandoned_requests: u64,
}

impl AggregateMetrics {
    pub fn new() -> Self {
        Self {
            histograms: LatencyHistograms::default(),
            latency_overflow_count: 0,
            size_histogram: new_size_histogram(),
            counts: Counts::default(),
            window_start: None,
            window_end: None,
            source_count: 0,
            handout_lead_sum_ns: 0,
            spin_ns: 0,
            worker_ns: 0,
            timer_delay_sum_ns: 0,
            timer_delay_max_ns: 0,
            worker_delay_sum_ns: 0,
            worker_delay_max_ns: 0,
            task_delay_sum_ns: 0,
            task_delay_max_ns: 0,
            total_delay_sum_ns: 0,
            total_delay_max_ns: 0,
            total_delay_count_over_1ms: 0,
            connection_waits: ConnectionWaits::default(),
            last_start: None,
            header_counts: HeaderCounts::new(),
            response_signals: HashMap::new(),
            signal_configs: Vec::new(),
            cpu_affinity_hits: 0,
            cpu_affinity_misses: 0,
            cpu_affinity_unknown: 0,
            tcp_rtt_sum_us: 0,
            tcp_rtt_count: 0,
            tcp_rtt_max_us: 0,
            tcp_segments_sent: 0,
            tcp_retransmits: 0,
            packets: PacketCounterDeltas::default(),
            abandoned_requests: 0,
        }
    }

    /// Set response signal aggregation configs (called once at setup).
    pub fn set_signal_configs(
        &mut self,
        configs: Vec<netanvil_types::config::ResponseSignalConfig>,
    ) {
        self.signal_configs = configs;
    }
}

impl Default for AggregateMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl AggregateMetrics {
    /// Merge a per-core snapshot into this aggregate.
    pub fn merge(&mut self, snapshot: &MetricsSnapshot) {
        self.latency_overflow_count += snapshot.latency_overflow_count
            + merge_saturating(
                &mut self.histograms.response_time,
                &snapshot.latency_histogram,
            );
        merge_saturating(
            &mut self.histograms.service_time,
            &snapshot.service_time_histogram,
        );

        self.counts += snapshot.counts;

        self.window_start = Some(match self.window_start {
            Some(existing) => existing.min(snapshot.window_start),
            None => snapshot.window_start,
        });
        self.window_end = Some(match self.window_end {
            Some(existing) => existing.max(snapshot.window_end),
            None => snapshot.window_end,
        });

        self.source_count += 1;

        // Decomposed scheduling delay: sum sums, max maxes
        self.handout_lead_sum_ns += snapshot.handout_lead_sum_ns;
        self.spin_ns += snapshot.spin_ns;
        self.worker_ns += snapshot.worker_ns;
        self.timer_delay_sum_ns += snapshot.timer_delay_sum_ns;
        self.timer_delay_max_ns = self.timer_delay_max_ns.max(snapshot.timer_delay_max_ns);
        self.worker_delay_sum_ns += snapshot.worker_delay_sum_ns;
        self.worker_delay_max_ns = self.worker_delay_max_ns.max(snapshot.worker_delay_max_ns);
        self.task_delay_sum_ns += snapshot.task_delay_sum_ns;
        self.task_delay_max_ns = self.task_delay_max_ns.max(snapshot.task_delay_max_ns);
        self.total_delay_sum_ns += snapshot.total_delay_sum_ns;
        self.total_delay_max_ns = self.total_delay_max_ns.max(snapshot.total_delay_max_ns);
        self.total_delay_count_over_1ms += snapshot.total_delay_count_over_1ms;
        self.connection_waits.merge(&snapshot.connection_waits);
        self.last_start = self.last_start.max(snapshot.last_start);

        // Merge response size histogram
        merge_saturating(&mut self.size_histogram, &snapshot.response_size_histogram);

        merge_header_counts(&mut self.header_counts, &snapshot.header_counts);
        for (name, values) in &snapshot.response_signals {
            match self.response_signals.get_mut(name) {
                Some(known) => known.merge(values),
                None => {
                    self.response_signals.insert(name.clone(), *values);
                }
            }
        }

        // Merge CPU affinity counters
        self.cpu_affinity_hits += snapshot.cpu_affinity_hits;
        self.cpu_affinity_misses += snapshot.cpu_affinity_misses;
        self.cpu_affinity_unknown += snapshot.cpu_affinity_unknown;

        // Merge TCP health counters
        self.tcp_rtt_sum_us += snapshot.tcp_rtt_sum_us;
        self.tcp_rtt_count += snapshot.tcp_rtt_count;
        self.tcp_rtt_max_us = self.tcp_rtt_max_us.max(snapshot.tcp_rtt_max_us);
        self.tcp_segments_sent += snapshot.tcp_segments_sent;
        self.tcp_retransmits += snapshot.tcp_retransmits;

        // Merge protocol-level packet counters
        self.packets += PacketCounterDeltas {
            sent: snapshot.packets_sent,
            received: snapshot.packets_received,
            lost: snapshot.packets_lost,
            given_up: snapshot.packets_given_up,
            surplus: snapshot.packets_surplus,
        };

        self.abandoned_requests += snapshot.abandoned_requests;
    }

    /// Reset for the next aggregation window.
    pub fn reset(&mut self) {
        self.histograms.reset();
        self.latency_overflow_count = 0;
        self.size_histogram.reset();
        self.counts = Counts::default();
        self.window_start = None;
        self.window_end = None;
        self.source_count = 0;
        self.handout_lead_sum_ns = 0;
        self.spin_ns = 0;
        self.worker_ns = 0;
        self.timer_delay_sum_ns = 0;
        self.timer_delay_max_ns = 0;
        self.worker_delay_sum_ns = 0;
        self.worker_delay_max_ns = 0;
        self.task_delay_sum_ns = 0;
        self.task_delay_max_ns = 0;
        self.total_delay_sum_ns = 0;
        self.total_delay_max_ns = 0;
        self.total_delay_count_over_1ms = 0;
        self.connection_waits = ConnectionWaits::default();
        self.last_start = None;
        self.header_counts.clear();
        self.response_signals.clear();
        self.cpu_affinity_hits = 0;
        self.cpu_affinity_misses = 0;
        self.cpu_affinity_unknown = 0;
        self.tcp_rtt_sum_us = 0;
        self.tcp_rtt_count = 0;
        self.tcp_rtt_max_us = 0;
        self.tcp_segments_sent = 0;
        self.tcp_retransmits = 0;
        self.packets = PacketCounterDeltas::default();
        self.abandoned_requests = 0;
    }

    /// Protocol-level packet counters.
    pub fn packet_counters(&self) -> PacketCounterDeltas {
        self.packets
    }

    /// Compute derived metrics for the RateController.
    pub fn to_summary(&self) -> MetricsSummary {
        let window_duration = match (self.window_start, self.window_end) {
            (Some(start), Some(end)) => end.saturating_duration_since(start),
            _ => Duration::from_secs(1),
        };

        MetricsSummary {
            external_signals: aggregate_signals(&self.signal_configs, |name| {
                self.response_signals.get(name)
            }),
            ..summarize(&self.counts, &self.histograms, window_duration)
        }
    }

    /// What became of the requests.
    pub fn counts(&self) -> Counts {
        self.counts
    }

    pub fn histograms(&self) -> &LatencyHistograms {
        &self.histograms
    }

    /// When the latest snapshot ended.
    pub fn window_end(&self) -> Option<Instant> {
        self.window_end
    }

    /// Accessors for final reporting.
    pub fn total_requests(&self) -> u64 {
        self.counts.requests
    }

    pub fn total_errors(&self) -> u64 {
        self.counts.errors
    }

    /// Response times: intended send time to completion.
    pub fn histogram(&self) -> &Histogram<u64> {
        &self.histograms.response_time
    }

    /// Service times: start of execution to completion, without the wait for a
    /// connection.
    pub fn service_time_histogram(&self) -> &Histogram<u64> {
        &self.histograms.service_time
    }

    /// Samples recorded as the largest trackable latency because they exceed it.
    pub fn latency_overflow_count(&self) -> u64 {
        self.latency_overflow_count
    }

    /// When a worker last started a request.
    pub fn last_start(&self) -> Option<Instant> {
        self.last_start
    }

    /// Dispatched requests that had no outcome when their worker exited.
    pub fn abandoned_requests(&self) -> u64 {
        self.abandoned_requests
    }

    /// Requests that have no outcome, although no worker says so.
    pub fn add_abandoned(&mut self, requests: u64) {
        self.abandoned_requests += requests;
    }

    pub fn source_count(&self) -> usize {
        self.source_count
    }

    pub fn handout_lead_sum_ns(&self) -> u64 {
        self.handout_lead_sum_ns
    }

    /// Part of the workers' time that they spent polling for a due time.
    pub fn spin_ratio(&self) -> f64 {
        match self.worker_ns {
            0 => 0.0,
            total => (self.spin_ns as f64 / total as f64).min(1.0),
        }
    }

    pub fn timer_delay_sum_ns(&self) -> u64 {
        self.timer_delay_sum_ns
    }

    pub fn timer_delay_max_ns(&self) -> u64 {
        self.timer_delay_max_ns
    }

    pub fn worker_delay_sum_ns(&self) -> u64 {
        self.worker_delay_sum_ns
    }

    pub fn worker_delay_max_ns(&self) -> u64 {
        self.worker_delay_max_ns
    }

    pub fn task_delay_sum_ns(&self) -> u64 {
        self.task_delay_sum_ns
    }

    pub fn task_delay_max_ns(&self) -> u64 {
        self.task_delay_max_ns
    }

    pub fn total_delay_sum_ns(&self) -> u64 {
        self.total_delay_sum_ns
    }

    pub fn total_delay_max_ns(&self) -> u64 {
        self.total_delay_max_ns
    }

    pub fn total_delay_count_over_1ms(&self) -> u64 {
        self.total_delay_count_over_1ms
    }

    pub fn connection_waits(&self) -> ConnectionWaits {
        self.connection_waits
    }

    pub fn size_histogram(&self) -> &Histogram<u64> {
        &self.size_histogram
    }

    pub fn header_counts(&self) -> &HeaderCounts {
        &self.header_counts
    }

    pub fn response_signals(&self) -> &HashMap<String, SignalValues<Instant>> {
        &self.response_signals
    }

    pub fn cpu_affinity_hits(&self) -> u64 {
        self.cpu_affinity_hits
    }

    pub fn cpu_affinity_misses(&self) -> u64 {
        self.cpu_affinity_misses
    }

    pub fn cpu_affinity_unknown(&self) -> u64 {
        self.cpu_affinity_unknown
    }

    pub fn cpu_affinity_ratio(&self) -> f64 {
        let total = self.cpu_affinity_hits + self.cpu_affinity_misses;
        if total > 0 {
            self.cpu_affinity_hits as f64 / total as f64
        } else {
            0.0
        }
    }

    pub fn tcp_rtt_mean_us(&self) -> f64 {
        if self.tcp_rtt_count > 0 {
            self.tcp_rtt_sum_us as f64 / self.tcp_rtt_count as f64
        } else {
            0.0
        }
    }

    pub fn tcp_rtt_max_us(&self) -> u64 {
        self.tcp_rtt_max_us
    }

    pub fn tcp_retransmit_ratio(&self) -> f64 {
        if self.tcp_segments_sent > 0 {
            self.tcp_retransmits as f64 / self.tcp_segments_sent as f64
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::histogram::new_latency_histogram;

    fn make_snapshot(latencies_ms: &[u64], errors: u64) -> MetricsSnapshot {
        let mut hist = new_latency_histogram();
        for &lat_ms in latencies_ms {
            hist.record(lat_ms * 1_000_000).unwrap();
        }

        let now = Instant::now();
        MetricsSnapshot {
            service_time_histogram: hist.clone(),
            latency_histogram: hist,
            latency_overflow_count: 0,
            counts: Counts {
                requests: latencies_ms.len() as u64,
                errors,
                bytes_received: latencies_ms.len() as u64 * 1024,
                ..Default::default()
            },
            window_start: now,
            window_end: now + Duration::from_secs(1),
            handout_lead_sum_ns: 0,
            spin_ns: 0,
            worker_ns: 0,
            timer_delay_sum_ns: 0,
            timer_delay_max_ns: 0,
            worker_delay_sum_ns: 0,
            worker_delay_max_ns: 0,
            task_delay_sum_ns: 0,
            task_delay_max_ns: 0,
            total_delay_sum_ns: 0,
            total_delay_max_ns: 0,
            total_delay_count_over_1ms: 0,
            connection_waits: ConnectionWaits::default(),
            last_start: None,
            header_counts: HeaderCounts::new(),
            response_size_histogram: new_size_histogram(),
            response_signals: std::collections::HashMap::new(),
            cpu_affinity_hits: 0,
            cpu_affinity_misses: 0,
            cpu_affinity_unknown: 0,
            tcp_rtt_sum_us: 0,
            tcp_rtt_count: 0,
            tcp_rtt_max_us: 0,
            tcp_segments_sent: 0,
            tcp_retransmits: 0,
            packets_sent: 0,
            packets_received: 0,
            packets_lost: 0,
            packets_given_up: 0,
            packets_surplus: 0,
            in_flight_count: 0,
            in_flight_capacity: 0,
            abandoned_requests: 0,
            warmup: false,
        }
    }

    #[test]
    fn merge_two_snapshots() {
        let mut agg = AggregateMetrics::new();

        // Core 0: 50 requests, 10ms each
        let snap0 = make_snapshot(&vec![10; 50], 0);
        // Core 1: 50 requests, 20ms each, 2 errors
        let snap1 = make_snapshot(&vec![20; 50], 2);

        agg.merge(&snap0);
        agg.merge(&snap1);

        assert_eq!(agg.total_requests(), 100);
        assert_eq!(agg.total_errors(), 2);
        assert_eq!(agg.source_count(), 2);
        assert_eq!(agg.histogram().len(), 100);
    }

    #[test]
    fn what_was_not_measured_is_none_and_not_zero() {
        let mut agg = AggregateMetrics::new();
        assert_eq!(agg.to_summary().latency_p99_ns, None);
        assert_eq!(agg.to_summary().error_rate, None);

        // No request completed, though some may be in flight.
        for in_flight in [0, 7] {
            agg.reset();
            let mut idle = make_snapshot(&[], 0);
            idle.in_flight_count = in_flight;
            agg.merge(&idle);
            let summary = agg.to_summary();
            // Known to the coordinator, which adds it.
            assert_eq!(summary.in_flight, None);
            assert_eq!(summary.latency_p50_ns, None);
            assert_eq!(summary.latency_p90_ns, None);
            assert_eq!(summary.latency_p99_ns, None);
        }
    }

    #[test]
    fn to_summary_computes_percentiles() {
        let mut agg = AggregateMetrics::new();

        // Create a spread of latencies
        let mut latencies: Vec<u64> = Vec::new();
        for i in 1..=100 {
            latencies.push(i); // 1ms to 100ms
        }
        let snap = make_snapshot(&latencies, 5);
        agg.merge(&snap);

        let summary = agg.to_summary();
        assert_eq!(summary.total_requests, 100);
        assert_eq!(summary.total_errors, 5);
        assert_eq!(summary.error_rate, Some(0.05));
        // p50 should be around 50ms = 50_000_000 ns
        assert!((40_000_001..60_000_000).contains(&summary.latency_p50_ns.unwrap()));
        // p99 should be around 99ms
        assert!(summary.latency_p99_ns.unwrap() > 90_000_000);
    }

    #[test]
    fn merge_is_commutative_for_counters() {
        let snap_a = make_snapshot(&[10, 20, 30], 1);
        let snap_b = make_snapshot(&[40, 50], 0);

        // Order A, B
        let mut agg1 = AggregateMetrics::new();
        agg1.merge(&snap_a);
        agg1.merge(&snap_b);

        // Order B, A
        let mut agg2 = AggregateMetrics::new();
        agg2.merge(&snap_b);
        agg2.merge(&snap_a);

        assert_eq!(agg1.total_requests(), agg2.total_requests());
        assert_eq!(agg1.total_errors(), agg2.total_errors());
        assert_eq!(agg1.histogram().len(), agg2.histogram().len());
    }

    #[test]
    fn reset_clears_everything() {
        let mut agg = AggregateMetrics::new();
        agg.merge(&make_snapshot(&[10, 20], 1));
        assert_eq!(agg.total_requests(), 2);

        agg.reset();
        assert_eq!(agg.total_requests(), 0);
        assert_eq!(agg.total_errors(), 0);
        assert_eq!(agg.histogram().len(), 0);
        assert_eq!(agg.source_count(), 0);
    }
}
