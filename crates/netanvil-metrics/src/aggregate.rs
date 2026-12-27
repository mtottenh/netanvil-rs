use std::collections::HashMap;
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use netanvil_types::counts::merge_header_counts;
use netanvil_types::{
    ConnectionWaits, Counts, FirstErrors, HeaderCounts, MetricsSnapshot, MetricsSummary,
    PacketCounterDeltas, SignalValues,
};

use crate::histogram::{merge_saturating, new_size_histogram, reset, LatencyHistograms};
use crate::summary::{aggregate_signals, summarize};

/// Aggregated metrics from multiple sources (cores or nodes).
///
/// Merging is associative and commutative: snapshots can be merged one by one,
/// or in groups whose aggregates are merged. This property is what makes the
/// coordinator pattern work at both local and distributed levels.
pub struct AggregateMetrics {
    histograms: LatencyHistograms,
    size_histogram: Histogram<u64>,
    header_counts: HeaderCounts,
    first_errors: FirstErrors<Instant>,
    response_signals: HashMap<String, SignalValues<Instant>>,
    sums: Sums,
    // Signal aggregation configs (set once, used in to_summary)
    signal_configs: Vec<netanvil_types::config::ResponseSignalConfig>,
}

/// What takes no more than an addition or a comparison to merge.
#[derive(Debug, Clone, Default, PartialEq)]
struct Sums {
    latency_overflow_count: u64,
    counts: Counts,
    window_start: Option<Instant>,
    window_end: Option<Instant>,
    source_count: usize,
    // Decomposed scheduling delay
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
    // CPU affinity tracking
    cpu_affinity_hits: u64,
    cpu_affinity_misses: u64,
    cpu_affinity_unknown: u64,
    // TCP health tracking
    tcp_rtt_sum_us: u64,
    tcp_rtt_count: u64,
    tcp_rtt_max_us: u64,
    tcp_segments_sent: u64,
    tcp_retransmits: u64,
    // Protocol-level packet tracking
    packets: PacketCounterDeltas,
    // Requests without an outcome
    abandoned_requests: u64,
}

impl Sums {
    fn of(snapshot: &MetricsSnapshot) -> Self {
        Self {
            latency_overflow_count: snapshot.latency_overflow_count,
            counts: snapshot.counts,
            window_start: Some(snapshot.window_start),
            window_end: Some(snapshot.window_end),
            source_count: 1,
            handout_lead_sum_ns: snapshot.handout_lead_sum_ns,
            spin_ns: snapshot.spin_ns,
            worker_ns: snapshot.worker_ns,
            timer_delay_sum_ns: snapshot.timer_delay_sum_ns,
            timer_delay_max_ns: snapshot.timer_delay_max_ns,
            worker_delay_sum_ns: snapshot.worker_delay_sum_ns,
            worker_delay_max_ns: snapshot.worker_delay_max_ns,
            task_delay_sum_ns: snapshot.task_delay_sum_ns,
            task_delay_max_ns: snapshot.task_delay_max_ns,
            total_delay_sum_ns: snapshot.total_delay_sum_ns,
            total_delay_max_ns: snapshot.total_delay_max_ns,
            total_delay_count_over_1ms: snapshot.total_delay_count_over_1ms,
            connection_waits: snapshot.connection_waits,
            last_start: snapshot.last_start,
            cpu_affinity_hits: snapshot.cpu_affinity_hits,
            cpu_affinity_misses: snapshot.cpu_affinity_misses,
            cpu_affinity_unknown: snapshot.cpu_affinity_unknown,
            tcp_rtt_sum_us: snapshot.tcp_rtt_sum_us,
            tcp_rtt_count: snapshot.tcp_rtt_count,
            tcp_rtt_max_us: snapshot.tcp_rtt_max_us,
            tcp_segments_sent: snapshot.tcp_segments_sent,
            tcp_retransmits: snapshot.tcp_retransmits,
            packets: PacketCounterDeltas {
                sent: snapshot.packets_sent,
                received: snapshot.packets_received,
                lost: snapshot.packets_lost,
                given_up: snapshot.packets_given_up,
                surplus: snapshot.packets_surplus,
            },
            abandoned_requests: snapshot.abandoned_requests,
        }
    }

    fn add(&mut self, other: &Self) {
        self.latency_overflow_count += other.latency_overflow_count;
        self.counts += other.counts;
        self.window_start = match (self.window_start, other.window_start) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // `None` is less than any time.
        self.window_end = self.window_end.max(other.window_end);
        self.source_count += other.source_count;
        self.handout_lead_sum_ns += other.handout_lead_sum_ns;
        self.spin_ns += other.spin_ns;
        self.worker_ns += other.worker_ns;
        self.timer_delay_sum_ns += other.timer_delay_sum_ns;
        self.timer_delay_max_ns = self.timer_delay_max_ns.max(other.timer_delay_max_ns);
        self.worker_delay_sum_ns += other.worker_delay_sum_ns;
        self.worker_delay_max_ns = self.worker_delay_max_ns.max(other.worker_delay_max_ns);
        self.task_delay_sum_ns += other.task_delay_sum_ns;
        self.task_delay_max_ns = self.task_delay_max_ns.max(other.task_delay_max_ns);
        self.total_delay_sum_ns += other.total_delay_sum_ns;
        self.total_delay_max_ns = self.total_delay_max_ns.max(other.total_delay_max_ns);
        self.total_delay_count_over_1ms += other.total_delay_count_over_1ms;
        self.connection_waits.merge(&other.connection_waits);
        self.last_start = self.last_start.max(other.last_start);
        self.cpu_affinity_hits += other.cpu_affinity_hits;
        self.cpu_affinity_misses += other.cpu_affinity_misses;
        self.cpu_affinity_unknown += other.cpu_affinity_unknown;
        self.tcp_rtt_sum_us += other.tcp_rtt_sum_us;
        self.tcp_rtt_count += other.tcp_rtt_count;
        self.tcp_rtt_max_us = self.tcp_rtt_max_us.max(other.tcp_rtt_max_us);
        self.tcp_segments_sent += other.tcp_segments_sent;
        self.tcp_retransmits += other.tcp_retransmits;
        self.packets += other.packets;
        self.abandoned_requests += other.abandoned_requests;
    }
}

impl AggregateMetrics {
    pub fn new() -> Self {
        Self {
            histograms: LatencyHistograms::default(),
            size_histogram: new_size_histogram(),
            header_counts: HeaderCounts::new(),
            first_errors: FirstErrors::default(),
            response_signals: HashMap::new(),
            sums: Sums::default(),
            signal_configs: Vec::new(),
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
        self.sums.add(&Sums::of(snapshot));
        self.first_errors.merge(&snapshot.first_errors);
        self.merge_distributions(
            &snapshot.latency_histogram,
            &snapshot.service_time_histogram,
            &snapshot.response_size_histogram,
            &snapshot.header_counts,
            &snapshot.response_signals,
        );
    }

    /// Merge everything that was merged into `other`. The result is the same as
    /// if all of it had been merged here, but takes only as long as one snapshot.
    pub fn merge_aggregate(&mut self, other: &Self) {
        self.sums.add(&other.sums);
        self.first_errors.merge(&other.first_errors);
        self.merge_distributions(
            &other.histograms.response_time,
            &other.histograms.service_time,
            &other.size_histogram,
            &other.header_counts,
            &other.response_signals,
        );
    }

    fn merge_distributions(
        &mut self,
        response_time: &Histogram<u64>,
        service_time: &Histogram<u64>,
        size: &Histogram<u64>,
        header_counts: &HeaderCounts,
        signals: &HashMap<String, SignalValues<Instant>>,
    ) {
        self.sums.latency_overflow_count +=
            merge_saturating(&mut self.histograms.response_time, response_time);
        merge_saturating(&mut self.histograms.service_time, service_time);
        merge_saturating(&mut self.size_histogram, size);
        merge_header_counts(&mut self.header_counts, header_counts);
        for (name, values) in signals {
            match self.response_signals.get_mut(name) {
                Some(known) => known.merge(values),
                None => {
                    self.response_signals.insert(name.clone(), *values);
                }
            }
        }
    }

    /// Reset for the next aggregation window.
    pub fn reset(&mut self) {
        self.histograms.reset();
        reset(&mut self.size_histogram);
        self.header_counts.clear();
        self.first_errors = FirstErrors::default();
        self.response_signals.clear();
        self.sums = Sums::default();
    }

    /// Protocol-level packet counters.
    pub fn packet_counters(&self) -> PacketCounterDeltas {
        self.sums.packets
    }

    /// Compute derived metrics for the RateController.
    pub fn to_summary(&self) -> MetricsSummary {
        let window_duration = match (self.sums.window_start, self.sums.window_end) {
            (Some(start), Some(end)) => end.saturating_duration_since(start),
            _ => Duration::from_secs(1),
        };

        MetricsSummary {
            external_signals: aggregate_signals(&self.signal_configs, |name| {
                self.response_signals.get(name)
            }),
            ..summarize(&self.sums.counts, &self.histograms, window_duration)
        }
    }

    /// What became of the requests.
    pub fn counts(&self) -> Counts {
        self.sums.counts
    }

    pub fn histograms(&self) -> &LatencyHistograms {
        &self.histograms
    }

    /// When the latest snapshot ended.
    pub fn window_end(&self) -> Option<Instant> {
        self.sums.window_end
    }

    /// Accessors for final reporting.
    pub fn total_requests(&self) -> u64 {
        self.sums.counts.requests
    }

    pub fn total_errors(&self) -> u64 {
        self.sums.counts.errors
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
        self.sums.latency_overflow_count
    }

    /// When a worker last started a request.
    pub fn last_start(&self) -> Option<Instant> {
        self.sums.last_start
    }

    /// Dispatched requests that had no outcome when their worker exited.
    pub fn abandoned_requests(&self) -> u64 {
        self.sums.abandoned_requests
    }

    /// Requests that have no outcome, although no worker says so.
    pub fn add_abandoned(&mut self, requests: u64) {
        self.sums.abandoned_requests += requests;
    }

    pub fn source_count(&self) -> usize {
        self.sums.source_count
    }

    pub fn handout_lead_sum_ns(&self) -> u64 {
        self.sums.handout_lead_sum_ns
    }

    /// Part of the workers' time that they spent polling for a due time.
    pub fn spin_ratio(&self) -> f64 {
        match self.sums.worker_ns {
            0 => 0.0,
            total => (self.sums.spin_ns as f64 / total as f64).min(1.0),
        }
    }

    pub fn timer_delay_sum_ns(&self) -> u64 {
        self.sums.timer_delay_sum_ns
    }

    pub fn timer_delay_max_ns(&self) -> u64 {
        self.sums.timer_delay_max_ns
    }

    pub fn worker_delay_sum_ns(&self) -> u64 {
        self.sums.worker_delay_sum_ns
    }

    pub fn worker_delay_max_ns(&self) -> u64 {
        self.sums.worker_delay_max_ns
    }

    pub fn task_delay_sum_ns(&self) -> u64 {
        self.sums.task_delay_sum_ns
    }

    pub fn task_delay_max_ns(&self) -> u64 {
        self.sums.task_delay_max_ns
    }

    pub fn total_delay_sum_ns(&self) -> u64 {
        self.sums.total_delay_sum_ns
    }

    pub fn total_delay_max_ns(&self) -> u64 {
        self.sums.total_delay_max_ns
    }

    pub fn total_delay_count_over_1ms(&self) -> u64 {
        self.sums.total_delay_count_over_1ms
    }

    pub fn connection_waits(&self) -> ConnectionWaits {
        self.sums.connection_waits
    }

    pub fn size_histogram(&self) -> &Histogram<u64> {
        &self.size_histogram
    }

    pub fn header_counts(&self) -> &HeaderCounts {
        &self.header_counts
    }

    /// Why requests failed.
    pub fn first_errors(&self) -> &FirstErrors<Instant> {
        &self.first_errors
    }

    pub fn response_signals(&self) -> &HashMap<String, SignalValues<Instant>> {
        &self.response_signals
    }

    pub fn cpu_affinity_hits(&self) -> u64 {
        self.sums.cpu_affinity_hits
    }

    pub fn cpu_affinity_misses(&self) -> u64 {
        self.sums.cpu_affinity_misses
    }

    pub fn cpu_affinity_unknown(&self) -> u64 {
        self.sums.cpu_affinity_unknown
    }

    /// `None` if nothing was sampled, as with the next three.
    pub fn cpu_affinity_ratio(&self) -> Option<f64> {
        let total = self.sums.cpu_affinity_hits + self.sums.cpu_affinity_misses;
        ratio(self.sums.cpu_affinity_hits, total)
    }

    pub fn tcp_rtt_mean_us(&self) -> Option<f64> {
        ratio(self.sums.tcp_rtt_sum_us, self.sums.tcp_rtt_count)
    }

    pub fn tcp_rtt_max_us(&self) -> Option<u64> {
        (self.sums.tcp_rtt_count > 0).then_some(self.sums.tcp_rtt_max_us)
    }

    pub fn tcp_retransmit_ratio(&self) -> Option<f64> {
        ratio(self.sums.tcp_retransmits, self.sums.tcp_segments_sent)
    }
}

fn ratio(part: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| part as f64 / total as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::histogram::{new_latency_histogram, MAX_LATENCY_NS};
    use netanvil_types::{FailureKind, HeaderValues};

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
            first_errors: FirstErrors::default(),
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
            connections: None,
            in_flight_capacity: 0,
            abandoned_requests: 0,
            warmup: false,
        }
    }

    #[test]
    fn first_errors_of_windows_add_up_and_a_new_window_has_none() {
        let mut snapshot = make_snapshot(&[1], 1);
        let start = snapshot.window_start;
        snapshot
            .first_errors
            .add(FailureKind::Broken, start, "reset");
        let (mut window, mut all) = (AggregateMetrics::new(), AggregateMetrics::new());
        window.merge(&snapshot);
        all.merge_aggregate(&window);
        assert_eq!(all.first_errors(), &snapshot.first_errors);
        window.reset();
        assert!(window.first_errors().is_empty());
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

    /// Snapshots with values all over the range and beyond it, some of them empty.
    fn random_snapshots(n: usize) -> Vec<MetricsSnapshot> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let start = Instant::now();
        let snapshot = |i: usize| {
            let mut new = make_snapshot(&[], random() % 100);
            for _ in 0..(i % 3) * 200 {
                // Every order of magnitude is as likely as the others.
                let mut value = || random() >> (random() % 64);
                let latency = value();
                new.latency_overflow_count += u64::from(latency > MAX_LATENCY_NS);
                new.latency_histogram.saturating_record(latency);
                new.service_time_histogram.saturating_record(value());
                new.response_size_histogram.saturating_record(value());
            }
            let mut value = || random() >> 20;
            new.counts.requests = value();
            new.window_start = start + Duration::from_nanos(value());
            new.window_end = new.window_start + Duration::from_nanos(value());
            new.last_start = i.is_multiple_of(2).then_some(new.window_end);
            for sum in [
                &mut new.handout_lead_sum_ns,
                &mut new.spin_ns,
                &mut new.worker_ns,
                &mut new.timer_delay_sum_ns,
                &mut new.timer_delay_max_ns,
                &mut new.worker_delay_sum_ns,
                &mut new.worker_delay_max_ns,
                &mut new.task_delay_sum_ns,
                &mut new.task_delay_max_ns,
                &mut new.total_delay_sum_ns,
                &mut new.total_delay_max_ns,
                &mut new.total_delay_count_over_1ms,
                &mut new.counts.connection_wait_ns,
                &mut new.connection_waits.max_ns,
                &mut new.connection_waits.longer_than_service,
                &mut new.connection_waits.service_sum_ns,
                &mut new.cpu_affinity_hits,
                &mut new.cpu_affinity_misses,
                &mut new.cpu_affinity_unknown,
                &mut new.tcp_rtt_sum_us,
                &mut new.tcp_rtt_count,
                &mut new.tcp_rtt_max_us,
                &mut new.tcp_segments_sent,
                &mut new.tcp_retransmits,
                &mut new.packets_sent,
                &mut new.packets_received,
                &mut new.packets_lost,
                &mut new.packets_given_up,
                &mut new.packets_surplus,
                &mut new.abandoned_requests,
            ] {
                *sum = value();
            }
            let mut seen = HeaderValues::default();
            seen.values.insert((value() % 5).to_string(), value());
            seen.other = value();
            new.header_counts.insert("x-cache".into(), seen);
            let signal = SignalValues::new((value() % 1000) as f64, new.window_end);
            new.response_signals
                .insert((value() % 3).to_string(), signal);
            new
        };
        (0..n).map(snapshot).collect()
    }

    fn assert_same(a: &AggregateMetrics, b: &AggregateMetrics) {
        assert_eq!(a.sums, b.sums);
        assert_eq!(a.histograms, b.histograms);
        assert_eq!(a.size_histogram, b.size_histogram);
        assert_eq!(a.header_counts, b.header_counts);
        assert_eq!(a.response_signals, b.response_signals);
        for quantile in [0.0, 0.5, 0.99, 1.0] {
            let of = |m: &AggregateMetrics| m.histogram().value_at_quantile(quantile);
            assert_eq!(of(a), of(b));
        }
    }

    /// Neither the order nor how they are grouped, and it does not matter whether
    /// an aggregate was used before.
    #[test]
    fn it_does_not_matter_how_snapshots_are_merged() {
        let snapshots = random_snapshots(24);
        let mut one_by_one = AggregateMetrics::new();
        snapshots.iter().for_each(|s| one_by_one.merge(s));
        assert!(one_by_one.latency_overflow_count() > 0);
        assert_eq!(one_by_one.source_count(), 24);

        let mut reused = AggregateMetrics::new();
        for group_size in [1, 5, 24] {
            let mut forwards = AggregateMetrics::new();
            let mut backwards = AggregateMetrics::new();
            for group in snapshots.chunks(group_size) {
                reused.reset();
                group.iter().for_each(|s| reused.merge(s));
                forwards.merge_aggregate(&reused);
            }
            for group in snapshots.chunks(group_size).rev() {
                reused.reset();
                group.iter().rev().for_each(|s| reused.merge(s));
                backwards.merge_aggregate(&reused);
            }
            assert_same(&forwards, &one_by_one);
            assert_same(&backwards, &one_by_one);
        }

        let nothing = AggregateMetrics::new();
        reused.reset();
        assert_same(&reused, &nothing);
        one_by_one.merge_aggregate(&nothing);
        reused.merge_aggregate(&one_by_one);
        assert_same(&reused, &one_by_one);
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
